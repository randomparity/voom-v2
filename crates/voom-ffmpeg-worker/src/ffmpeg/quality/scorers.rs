//! The built-in scorers for finished files (ADR 0189).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use voom_core::QualityMetric;
use voom_worker_protocol::{
    Better, Hundredths, MeasureDescription, PictureChanges, ScoreQualityRequest,
    ScoreQualityResult, ScorerDescription, ScorerFailure, ScorerResult, WeakScene,
};

use super::super::args::{deinterlace_filter, same_as_first};
use super::super::probe::probe_input;
use super::super::{FfmpegConfig, FfmpegError, InputProbe};
use super::file_error;
use super::score::{
    SCENE_MS, check_frames, check_picture, check_rotation, compare, failed, libvmaf_columns,
    read_log, vmaf_model, xpsnr_filter, xpsnr_gain, xpsnr_scores,
};

/// libvmaf compares every third frame. Over 43 episodes that changed an average by 0.19 at most, and
/// it takes half the time.
const EVERY: usize = 3;
const LISTED_SCENES: usize = 10;
const LONGEST_REASON: usize = 1000;
/// CAMBI has no higher values.
const MOST_BANDING: f64 = 24.0;

const LIBVMAF_LOG: &str = "libvmaf.csv";
const XPSNR_LOG: &str = "xpsnr.log";
/// With 8 bits, CAMBI finds more banding in a 10-bit file than it has.
const COMPARED_AS: &str = "yuv420p10le";

/// A graph that compares a test picture of at least 320x180 with itself.
pub(crate) const BANDING_TEST_GRAPH: &str =
    r"[0:v][1:v]libvmaf=feature='name=cambi\:full_ref=true'";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BuiltInScorer {
    Vmaf,
    Banding,
    Xpsnr,
}

impl BuiltInScorer {
    /// The scorers that an `FFmpeg` with these proven abilities has.
    #[must_use]
    pub fn available(metrics: &[QualityMetric], banding: bool) -> Vec<Self> {
        [
            (Self::Vmaf, metrics.contains(&QualityMetric::Vmaf)),
            (Self::Banding, banding),
            (Self::Xpsnr, metrics.contains(&QualityMetric::Xpsnr)),
        ]
        .into_iter()
        .filter_map(|(scorer, is_there)| is_there.then_some(scorer))
        .collect()
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Vmaf => "vmaf",
            Self::Banding => "banding",
            Self::Xpsnr => "xpsnr",
        }
    }

    /// Changes when the same files can get other values.
    const fn version(self) -> &'static str {
        match self {
            Self::Vmaf => "0.6.1",
            Self::Banding | Self::Xpsnr => "1",
        }
    }

    #[must_use]
    pub fn description(self) -> ScorerDescription {
        let measure = |name: &str, better, min, max, meaning: &str| MeasureDescription {
            name: name.to_owned(),
            better,
            min,
            max,
            meaning: meaning.to_owned(),
        };
        let measures = match self {
            Self::Vmaf => vec![
                measure(
                    "average",
                    Better::Higher,
                    0,
                    100,
                    "how alike both videos look, over the whole video; 100 is no visible difference",
                ),
                measure(
                    "worst_scenes",
                    Better::Higher,
                    0,
                    100,
                    "95 of 100 scenes of 4 seconds score at least this much",
                ),
            ],
            Self::Banding => vec![
                measure(
                    "new",
                    Better::Lower,
                    0,
                    24,
                    "visible steps in smooth areas of the converted file; about 5 is slightly \
                     annoying",
                ),
                measure(
                    "original",
                    Better::Lower,
                    0,
                    24,
                    "visible steps in smooth areas of the original",
                ),
                measure(
                    "added",
                    Better::Lower,
                    -24,
                    24,
                    "banding of the converted file less that of the original",
                ),
            ],
            Self::Xpsnr => vec![
                measure(
                    "average",
                    Better::Higher,
                    0,
                    60,
                    "how small the differences between the pixels are, in decibels, over the whole \
                     video",
                ),
                measure(
                    "worst_scenes",
                    Better::Higher,
                    0,
                    60,
                    "95 of 100 scenes of 4 seconds have at least this many decibels",
                ),
            ],
        };
        ScorerDescription {
            name: self.name().to_owned(),
            version: self.version().to_owned(),
            measures,
        }
    }
}

/// Two videos that can be compared picture by picture.
struct Pair {
    new_path: PathBuf,
    old_path: PathBuf,
    /// Does to the original what the conversion did on purpose.
    original_filters: String,
    size: (u32, u32),
    duration_ms: Option<u64>,
}

/// # Errors
/// Returns an error when the files cannot be compared picture by picture, and when no scorer could
/// score them.
pub(crate) async fn score_files(
    config: &FfmpegConfig,
    request: &ScoreQualityRequest,
) -> Result<ScoreQualityResult, FfmpegError> {
    let wanted = wanted(config, &request.scorers)?;
    let absolute = |path: &str| std::path::absolute(path).map_err(file_error);
    let new_path = absolute(&request.converted_path)?;
    let old_path = absolute(&request.original_path)?;
    let (new, old) = tokio::try_join!(
        probe_input(config, &new_path),
        probe_input(config, &old_path)
    )?;
    let pair = Pair {
        original_filters: original_filters(config, &old, &new, &request.changes)?,
        new_path,
        old_path,
        size: (new.width, new.height),
        duration_ms: new.duration_ms.or(old.duration_ms),
    };
    let config = &config.for_length(pair.duration_ms);
    let error = match score_together(config, &pair, &wanted).await {
        Ok(scores) => {
            return Ok(ScoreQualityResult {
                scores,
                not_scored: Vec::new(),
            });
        }
        Err(error) => error,
    };
    // The files are not the reason, so it can be one scorer. The others are not lost with it.
    let one_can_be_the_reason = matches!(
        error,
        FfmpegError::FfmpegFailed(_) | FfmpegError::Crashed(_)
    );
    if wanted.len() < 2 || !one_can_be_the_reason {
        return Err(error);
    }
    let mut scores = Vec::new();
    let mut not_scored = Vec::new();
    for scorer in wanted {
        match score_together(config, &pair, &[scorer].into()).await {
            Ok(score) => scores.extend(score),
            Err(error) => not_scored.push(ScorerFailure {
                scorer: scorer.name().to_owned(),
                reason: error.to_string().chars().take(LONGEST_REASON).collect(),
            }),
        }
    }
    if scores.is_empty() {
        return Err(error);
    }
    Ok(ScoreQualityResult { scores, not_scored })
}

/// All scorers share one pass over the files.
async fn score_together(
    config: &FfmpegConfig,
    pair: &Pair,
    wanted: &BTreeSet<BuiltInScorer>,
) -> Result<Vec<ScorerResult>, FfmpegError> {
    let folder = tempfile::tempdir().map_err(file_error)?;
    let (graph, outputs) = graph(
        wanted,
        &pair.original_filters,
        pair.size,
        config.scoring_threads,
    );
    let maps: Vec<_> = outputs.iter().flat_map(|name| ["-map", name]).collect();
    let (output, ()) = tokio::try_join!(
        compare(
            config,
            folder.path(),
            (&pair.new_path, &pair.old_path),
            &[],
            &graph,
            &maps
        ),
        check_rotation(config, &pair.old_path),
    )?;
    let frames = read_frames(folder, wanted, pair.size.0).await?;
    check_picture(&output)?;
    let mut total = 0;
    for (scores, every) in frames.lists() {
        total = check_frames(&output, scores.len(), every, true)?;
    }
    let video = Video {
        frames: total,
        duration_ms: pair.duration_ms.unwrap_or(0),
    };
    let scores = wanted.iter().map(|scorer| frames.result(*scorer, video));
    Ok(scores.collect())
}

fn wanted(config: &FfmpegConfig, names: &[String]) -> Result<BTreeSet<BuiltInScorer>, FfmpegError> {
    let find = |name: &String| {
        let mut scorers = config.scorers.iter().copied();
        scorers.find(|scorer| scorer.name() == name).ok_or_else(|| {
            FfmpegError::RequestRejected(format!("this worker has no scorer `{name}`"))
        })
    };
    let wanted = names.iter().map(find).collect::<Result<BTreeSet<_>, _>>()?;
    if wanted.is_empty() {
        let message = "no scorer was named".to_owned();
        return Err(FfmpegError::RequestRejected(message));
    }
    Ok(wanted)
}

/// Does to the original what the conversion did on purpose.
fn original_filters(
    config: &FfmpegConfig,
    old: &InputProbe,
    new: &InputProbe,
    changes: &PictureChanges,
) -> Result<String, FfmpegError> {
    let refused = |message: String| Err(FfmpegError::UnsupportedInput(message));
    if old.is_hdr || new.is_hdr {
        return refused("the scorers cannot judge HDR video".to_owned());
    }
    let mut filters = vec![same_as_first(old.into())];
    if changes.deinterlaced {
        if !config.has_deinterlace_filter() {
            return refused(
                "the video was deinterlaced, and this ffmpeg build has no `bwdif` filter to do the \
                 same to the original"
                    .to_owned(),
            );
        }
        filters.push(deinterlace_filter(old.into()));
    }
    if let Some(size) = changes.new_size {
        filters.push(format!("scale={}:{}", size.width, size.height));
    }
    let expected = changes
        .new_size
        .map_or((old.width, old.height), |size| (size.width, size.height));
    if (new.width, new.height) != expected {
        return refused(format!(
            "the converted video has {}x{} pixels, but {}x{} were expected",
            new.width, new.height, expected.0, expected.1
        ));
    }
    Ok(filters.join(","))
}

/// The filters, and the names of their outputs.
fn graph(
    wanted: &BTreeSet<BuiltInScorer>,
    original_filters: &str,
    (width, height): (u32, u32),
    threads: usize,
) -> (String, Vec<&'static str>) {
    let same = format!("settb=1/25,setpts=N,format={COMPARED_AS}");
    let mut features = Vec::new();
    if wanted.contains(&BuiltInScorer::Vmaf) {
        let model = vmaf_model(width, height);
        features.push(format!("model='version={model}'"));
    }
    if wanted.contains(&BuiltInScorer::Banding) {
        features.push(r"feature='name=cambi\:full_ref=true'".to_owned());
    }
    let mut compared = Vec::new();
    if !features.is_empty() {
        let features = features.join(":");
        compared.push((
            "[new1]",
            "[old1]",
            format!(
                "[new1][old1]libvmaf={features}:n_threads={threads}:n_subsample={EVERY}:\
                 log_fmt=csv:log_path={LIBVMAF_LOG}[out1]"
            ),
            "[out1]",
        ));
    }
    if wanted.contains(&BuiltInScorer::Xpsnr) {
        // This filter also looks at the change from the frame before, so it needs every frame.
        let filter = xpsnr_filter("[old2]", "[new2]", COMPARED_AS, XPSNR_LOG);
        compared.push(("[new2]", "[old2]", format!("{filter}[out2]"), "[out2]"));
    }
    let count = compared.len();
    let new_pads: String = compared.iter().map(|(new, ..)| *new).collect();
    let old_pads: String = compared.iter().map(|(_, old, ..)| *old).collect();
    let filters: Vec<_> = compared.iter().map(|(_, _, filter, _)| &**filter).collect();
    let graph = format!(
        "[0:v:0]{same},split={count}{new_pads};\
         [1:V:0]{original_filters},{same},split={count}{old_pads};{}",
        filters.join(";")
    );
    (graph, compared.iter().map(|(.., output)| *output).collect())
}

/// The scores of the compared frames. A list is empty when nobody wanted it.
#[derive(Debug, Default)]
struct Frames {
    vmaf: Vec<f64>,
    new_banding: Vec<f64>,
    old_banding: Vec<f64>,
    xpsnr: Vec<f64>,
}

async fn read_frames(
    folder: tempfile::TempDir,
    wanted: &BTreeSet<BuiltInScorer>,
    width: u32,
) -> Result<Frames, FfmpegError> {
    let wanted = wanted.clone();
    let read = move || read_logs(folder.path(), &wanted, width);
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|error| failed(&error))?
        .map_err(|error| failed(&error))
}

fn read_logs(
    folder: &Path,
    wanted: &BTreeSet<BuiltInScorer>,
    width: u32,
) -> Result<Frames, String> {
    let mut frames = Frames::default();
    let mut columns: Vec<(&str, &mut Vec<f64>)> = Vec::new();
    if wanted.contains(&BuiltInScorer::Vmaf) {
        columns.push(("vmaf", &mut frames.vmaf));
    }
    if wanted.contains(&BuiltInScorer::Banding) {
        columns.push(("cambi", &mut frames.new_banding));
        columns.push(("cambi_source", &mut frames.old_banding));
    }
    if !columns.is_empty() {
        libvmaf_columns(read_log(&folder.join(LIBVMAF_LOG))?, &mut columns)?;
    }
    if wanted.contains(&BuiltInScorer::Xpsnr) {
        let gain = xpsnr_gain(width, COMPARED_AS);
        frames.xpsnr = xpsnr_scores(read_log(&folder.join(XPSNR_LOG))?, gain)?;
    }
    for score in frames.new_banding.iter_mut().chain(&mut frames.old_banding) {
        *score = score.min(MOST_BANDING);
    }
    Ok(frames)
}

#[derive(Debug, Clone, Copy)]
struct Video {
    frames: usize,
    duration_ms: u64,
}

impl Frames {
    /// Each list with the distance between its frames.
    fn lists(&self) -> impl Iterator<Item = (&[f64], usize)> {
        [
            (&*self.vmaf, EVERY),
            (&*self.new_banding, EVERY),
            (&*self.old_banding, EVERY),
            (&*self.xpsnr, 1),
        ]
        .into_iter()
        .filter(|(scores, _)| !scores.is_empty())
    }

    fn result(&self, scorer: BuiltInScorer, video: Video) -> ScorerResult {
        let (values, weakest_scenes) = match scorer {
            BuiltInScorer::Vmaf => likeness(&self.vmaf, EVERY, video),
            BuiltInScorer::Xpsnr => likeness(&self.xpsnr, 1, video),
            BuiltInScorer::Banding => banding(&self.new_banding, &self.old_banding, video),
        };
        let values = values.map(|(name, value)| (name.to_owned(), value));
        ScorerResult {
            scorer: scorer.name().to_owned(),
            version: scorer.version().to_owned(),
            values: values.collect::<BTreeMap<_, _>>(),
            weakest_scenes,
        }
    }
}

type Values = std::vec::IntoIter<(&'static str, Hundredths)>;

fn likeness(scores: &[f64], every: usize, video: Video) -> (Values, Vec<WeakScene>) {
    let mut scenes = scenes(scores, every, video);
    scenes.sort_by_key(|scene| scene.value);
    let worst = scenes
        .get(scenes.len() / 20)
        .map_or(Hundredths(0), |scene| scene.value);
    let values = vec![("average", mean(scores)), ("worst_scenes", worst)];
    (values.into_iter(), listed("worst_scenes", scenes))
}

fn banding(new: &[f64], old: &[f64], video: Video) -> (Values, Vec<WeakScene>) {
    let added: Vec<f64> = new.iter().zip(old).map(|(new, old)| new - old).collect();
    let mut scenes = scenes(&added, EVERY, video);
    scenes.sort_by_key(|scene| std::cmp::Reverse(scene.value));
    let (new, old) = (mean(new), mean(old));
    let values = vec![
        ("new", new),
        ("original", old),
        // From the rounded values, so that the three numbers agree.
        ("added", Hundredths(new.0 - old.0)),
    ];
    (values.into_iter(), listed("added", scenes))
}

struct Scene {
    start_ms: u64,
    length_ms: u64,
    value: Hundredths,
}

/// Scenes of the same length, as in [`super::score::summary`]: a shorter one at the end is left out.
fn scenes(scores: &[f64], every: usize, video: Video) -> Vec<Scene> {
    let total = u64::try_from(video.frames.max(1)).unwrap_or(u64::MAX);
    let every = u64::try_from(every).unwrap_or(1);
    let per_scene = total
        .saturating_mul(SCENE_MS)
        .checked_div(video.duration_ms.saturating_mul(every))
        .and_then(|frames| usize::try_from(frames).ok())
        .unwrap_or(scores.len())
        .clamp(1, scores.len().max(1));
    let time = |scored: usize| {
        let frame = u64::try_from(scored)
            .unwrap_or(u64::MAX)
            .saturating_mul(every);
        frame.min(total).saturating_mul(video.duration_ms) / total
    };
    let scenes = scores.chunks_exact(per_scene).enumerate();
    scenes
        .map(|(index, scores)| {
            let start_ms = time(index * per_scene);
            Scene {
                start_ms,
                length_ms: (time((index + 1) * per_scene) - start_ms).max(1),
                value: mean(scores),
            }
        })
        .collect()
}

fn listed(measure: &str, sorted: Vec<Scene>) -> Vec<WeakScene> {
    let weakest = sorted.into_iter().take(LISTED_SCENES);
    weakest
        .map(|scene| WeakScene {
            measure: measure.to_owned(),
            start_ms: scene.start_ms,
            length_ms: scene.length_ms,
            value: scene.value,
        })
        .collect()
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "scores are between -24 and 100, and a video has far fewer than 2^52 frames"
)]
fn mean(scores: &[f64]) -> Hundredths {
    let mean = scores.iter().sum::<f64>() / scores.len().max(1) as f64;
    Hundredths((mean * 100.0).round() as i64)
}

#[cfg(test)]
#[path = "scorers_test.rs"]
mod tests;
