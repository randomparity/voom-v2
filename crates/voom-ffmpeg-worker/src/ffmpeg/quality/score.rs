//! Compares an encode with its source, frame by frame.

use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Output;

use serde_json::Value;
use tokio::process::Command;
use voom_core::QualityMetric;
use voom_worker_protocol::{MediaTool, QualityScores, Score, ToolRunPurpose};

use super::super::args::KEEP_FILTERS;
use super::super::film;
use super::super::probe::probe_input;
use super::super::process::{classify_process_failure, recorded_output, run_ffmpeg_command};
use super::super::{FfmpegConfig, FfmpegError};

/// XPSNR has no value for a frame without any difference, and grows without limit near it.
const HIGHEST_XPSNR: f64 = 60.0;
/// With more than 8 bits, the `xpsnr` filter reads wrong pixels when the rows of a picture have
/// unused bytes at their end, and good videos get about 0. After this they have none: the new
/// memory of `copy` is needed because `pad` can work in the old one, whose rows a decoder laid out.
const PADDED_ROWS: &str = "pad=ceil(iw/64)*64:ih,copy";
const CROPPED_ROWS: &str = "crop=floor(iw/64)*64:ih:0:0,copy";
const ROW_PIXELS: u32 = 64;
/// In a picture with more pixels, the `xpsnr` filter measures the detail in another way, which
/// changes a score by more than 2 dB.
const MOST_HD_PIXELS: u64 = 2048 * 1152;
pub(super) const SCENE_MS: u64 = 4000;

/// How the frames of one job are compared.
#[derive(Debug, Clone)]
pub(super) struct Scoring {
    pub(super) metric: QualityMetric,
    /// What the job does to the picture before it encodes it.
    pub(super) source_filters: Option<String>,
    /// Whether these filters rebuild film.
    pub(super) film: bool,
    pub(super) pixel_format: String,
    pub(super) threads: usize,
    pub(super) model: &'static str,
}

/// The VMAF model for a picture of this size.
pub(super) const fn vmaf_model(width: u32, height: u32) -> &'static str {
    if width > 1920 || height > 1080 {
        "vmaf_4k_v0.6.1"
    } else {
        "vmaf_v0.6.1"
    }
}

fn has_more_than_8_bits(pixel_format: &str) -> bool {
    pixel_format.ends_with("le") || pixel_format.starts_with("p010")
}

/// It weighs the errors by its first video, which must be the source.
pub(super) fn xpsnr_filter(
    old: &str,
    new: &str,
    pixel_format: &str,
    size: (u32, u32),
    log_name: &str,
) -> String {
    if !has_more_than_8_bits(pixel_format) {
        return format!("{old}{new}xpsnr=stats_file={log_name}");
    }
    let rows = if must_crop(size) {
        CROPPED_ROWS
    } else {
        PADDED_ROWS
    };
    format!(
        "{old}{rows}[whole_old];{new}{rows}[whole_new];\
         [whole_old][whole_new]xpsnr=stats_file={log_name}"
    )
}

/// Whether added pixels would make a picture count as a large one. Without its last pixels, fewer
/// than 64 in each row, it scores within 0.03 of the whole picture.
fn must_crop((width, height): (u32, u32)) -> bool {
    let pixels = |width: u32| u64::from(width) * u64::from(height);
    pixels(width) <= MOST_HD_PIXELS && pixels(width.next_multiple_of(ROW_PIXELS)) > MOST_HD_PIXELS
}

/// How much the pixels that [`xpsnr_filter`] adds raise a score. They have no errors, and in a
/// larger picture the filter gives errors less weight. Within 0.05 of what was measured from 350
/// pixels on.
pub(super) fn xpsnr_gain(size: (u32, u32), pixel_format: &str) -> f64 {
    let width = size.0;
    if !has_more_than_8_bits(pixel_format) || width == 0 || must_crop(size) {
        return 0.0;
    }
    let whole = f64::from(width.div_ceil(ROW_PIXELS)) * f64::from(ROW_PIXELS);
    12.5 * (whole / f64::from(width)).log10()
}

impl Scoring {
    /// Scores each frame of `encoded` against `source`, or against `sample` of it. The scores go
    /// through a file next to `encoded`.
    pub(super) async fn run(
        &self,
        config: &FfmpegConfig,
        encoded: &Path,
        source: &Path,
        sample: &[OsString],
    ) -> Result<Vec<f64>, FfmpegError> {
        let unusable = || FfmpegError::RequestRejected("the encode has no usable path".to_owned());
        let folder = encoded.parent().ok_or_else(unusable)?;
        let stem = encoded.file_stem().ok_or_else(unusable)?;
        let log_name = format!("{}.scores", stem.to_string_lossy());
        let log = folder.join(&log_name);
        // A rotated source has another width in its file than on the screen, and the encode has the
        // latter.
        let size = if self.metric == QualityMetric::Xpsnr {
            let encode = probe_input(config, encoded).await?;
            (encode.width, encode.height)
        } else {
            (0, 0)
        };
        let graph = self.graph(size, &log_name);
        let output = compare(config, folder, (encoded, source), sample, &graph, &[]).await?;
        let metric = self.metric;
        let gain = xpsnr_gain(size, &self.pixel_format);
        let scores = tokio::task::spawn_blocking(move || {
            let scores = read_scores(metric, &log, gain);
            let removed = std::fs::remove_file(&log);
            scores.and_then(|scores| removed.map(|()| scores).map_err(|err| err.to_string()))
        })
        .await
        .map_err(|err| failed(&err))?
        .map_err(|err| failed(&err))?;
        check_picture(&output)?;
        check_frames(&output, scores.len(), 1, self.film, false)?;
        Ok(scores)
    }

    /// Frames are paired by their position: the times of an encode can differ slightly from those
    /// of its source.
    fn graph(&self, size: (u32, u32), log_name: &str) -> String {
        let same = format!("settb=1/25,setpts=N,format={}", self.pixel_format);
        let filters = self
            .source_filters
            .as_ref()
            .map(|filters| format!("{filters},"))
            .unwrap_or_default();
        let compare = match self.metric {
            QualityMetric::Vmaf => format!(
                "[new][old]libvmaf=log_fmt=csv:log_path={log_name}:model=version={}:n_threads={}",
                self.model, self.threads
            ),
            QualityMetric::Xpsnr => {
                xpsnr_filter("[old]", "[new]", &self.pixel_format, size, log_name)
            }
        };
        format!("[0:v:0]{same}[new];[1:V:0]{filters}{same}[old];{compare}")
    }

    /// The model behind the score, for the record.
    pub(super) fn model_name(&self) -> Option<String> {
        (self.metric == QualityMetric::Vmaf).then(|| self.model.to_owned())
    }
}

/// Reads a new video and its source, or a sample of the source, through one filter graph.
pub(super) async fn compare(
    config: &FfmpegConfig,
    folder: &Path,
    (new, source): (&Path, &Path),
    sample: &[OsString],
    graph: &str,
    maps: &[&str],
) -> Result<Output, FfmpegError> {
    let measure = || {
        let mut command = Command::new(&config.ffmpeg_path);
        // The number of decoded frames is written only at this log level.
        command
            .current_dir(folder)
            .args(["-hide_banner", "-nostdin", "-nostats", "-v", "verbose"])
            .arg("-i")
            .arg(new)
            .args(KEEP_FILTERS)
            .args(sample)
            .arg("-i")
            .arg(source)
            .args(["-filter_complex", graph])
            .args(maps)
            .args(["-fps_mode", "passthrough", "-f", "null", "-"])
            .kill_on_drop(true);
        run_ffmpeg_command(config, command, ToolRunPurpose::Score)
    };
    match measure().await {
        // libvmaf before 3.1.0 has a race that rarely crashes FFmpeg (Netflix/vmaf#1298).
        Err(FfmpegError::Crashed(_)) => measure().await,
        other => other,
    }
}

pub(super) fn failed(error: &impl ToString) -> FfmpegError {
    FfmpegError::FfmpegFailed(format!(
        "the quality could not be measured: {}",
        error.to_string()
    ))
}

fn read_scores(metric: QualityMetric, log: &Path, gain: f64) -> Result<Vec<f64>, String> {
    let lines = read_log(log)?;
    match metric {
        QualityMetric::Vmaf => vmaf_scores(lines),
        QualityMetric::Xpsnr => xpsnr_scores(lines, gain),
    }
}

pub(super) fn read_log(
    log: &Path,
) -> Result<impl Iterator<Item = Result<String, String>> + use<>, String> {
    let file = std::fs::File::open(log).map_err(|err| err.to_string())?;
    Ok(BufReader::new(file)
        .lines()
        .map(|line| line.map_err(|err| err.to_string())))
}

fn vmaf_scores(lines: impl Iterator<Item = Result<String, String>>) -> Result<Vec<f64>, String> {
    let mut scores = Vec::new();
    libvmaf_columns(lines, &mut [("vmaf", &mut scores)])?;
    Ok(scores)
}

/// Adds the values of each named column to its list.
pub(super) fn libvmaf_columns(
    mut lines: impl Iterator<Item = Result<String, String>>,
    wanted: &mut [(&str, &mut Vec<f64>)],
) -> Result<(), String> {
    let header = lines.next().ok_or("the score file is empty")??;
    let position = |(wanted, _): &(&str, _)| {
        let mut names = header.split(',');
        names
            .position(|name| name == *wanted)
            .ok_or_else(|| format!("the score file has no column `{wanted}`"))
    };
    let columns = wanted.iter().map(position).collect::<Result<Vec<_>, _>>()?;
    for line in lines {
        let line = line?;
        for (column, (_, scores)) in columns.iter().zip(&mut *wanted) {
            let value = line.split(',').nth(*column).and_then(score);
            scores.push(value.ok_or_else(|| format!("no score in the line `{line}`"))?);
        }
    }
    Ok(())
}

/// Takes the score of the brightness, less `gain`. The file ends with a summary.
pub(super) fn xpsnr_scores(
    lines: impl Iterator<Item = Result<String, String>>,
    gain: f64,
) -> Result<Vec<f64>, String> {
    lines
        .filter(|line| line.as_ref().map_or(true, |line| line.starts_with("n:")))
        .map(|line| {
            let line = line?;
            line.split_once("XPSNR y:")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|text| match text {
                    "inf" => Some(HIGHEST_XPSNR),
                    // It is negative when a picture has nothing in common with its original.
                    _ => finite(text).map(|score| (score - gain).clamp(0.0, HIGHEST_XPSNR)),
                })
                .ok_or_else(|| format!("no score in the line `{line}`"))
        })
        .collect()
}

fn score(text: &str) -> Option<f64> {
    finite(text).filter(|score| *score >= 0.0)
}

fn finite(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|score| score.is_finite())
}

/// Refuses a video whose pictures change partway, which `FFmpeg` reports. All pictures are encoded in
/// the size, format and colours of the first one, and what a part loses by that shows in no score,
/// because the source goes through the same filters. Only colours that are unstated at the start may
/// be stated later: they are not converted.
pub(super) fn check_picture(output: &Output) -> Result<(), FfmpegError> {
    let log = String::from_utf8_lossy(&output.stderr);
    let changes = log
        .lines()
        .filter_map(|line| line.split_once(", incoming frame - "));
    let mut stated = None;
    for (first, later) in changes {
        let value = |text: &str, name: &str| {
            let mut words = text.split_whitespace();
            words.find(|word| *word == name)?;
            words.next().map(str::to_owned)
        };
        let size = |text| Some(format!("{}x{}", value(text, "w:")?, value(text, "h:")?));
        let colours = |text| value(text, "csp:").filter(|name| name != "unknown");
        let is_wide = |text| colours(text).is_some_and(|name| name.starts_with("bt2020"));
        let is_full = |text| value(text, "range:").as_deref() == Some("pc");
        stated = stated.or_else(|| colours(first).or_else(|| colours(later)));
        let change = if size(first) != size(later) {
            let shown = |text| size(text).unwrap_or_else(|| "unknown".to_owned());
            format!(
                "its size changes partway from {} to {}",
                shown(first),
                shown(later)
            )
        } else if value(first, "fmt:") != value(later, "fmt:") {
            "its pixel format changes partway".to_owned()
        } else if is_wide(first) != is_wide(later) {
            "it changes partway between standard and wide colours".to_owned()
        } else if is_full(first) != is_full(later) {
            "it changes partway between limited and full range".to_owned()
        } else if colours(later) != stated {
            "its stated colour standard changes partway".to_owned()
        } else {
            continue;
        };
        return Err(changing(&change));
    }
    Ok(())
}

fn changing(change: &str) -> FfmpegError {
    FfmpegError::UnsupportedInput(format!(
        "to measure its quality, a video needs the same kind of picture from start to end, but \
         {change}"
    ))
}

/// Refuses a video whose pictures are turned or mirrored in another way partway. The filters turn
/// all of them like the first one, and `FFmpeg` does not report it. A new value starts at a key
/// frame.
pub(super) async fn check_rotation(
    config: &FfmpegConfig,
    source: &Path,
) -> Result<(), FfmpegError> {
    let mut command = Command::new(&config.ffprobe_path);
    command
        .args(["-v", "error", "-select_streams", "V:0"])
        .args(["-skip_frame", "nokey"])
        .args(["-show_entries", "frame_side_data=displaymatrix"])
        .args(["-of", "json=c=1"])
        .arg(source)
        .kill_on_drop(true);
    let output = recorded_output(
        config,
        &mut command,
        ToolRunPurpose::Probe,
        MediaTool::Ffprobe,
        FfmpegError::FfprobeFailed,
    )
    .await?;
    if !output.status.success() {
        return Err(classify_process_failure(
            MediaTool::Ffprobe,
            &output,
            FfmpegError::FfprobeFailed,
        ));
    }
    if rotation_changes(&output.stdout)? {
        return Err(changing("its rotation changes partway"));
    }
    Ok(())
}

fn rotation_changes(frames: &[u8]) -> Result<bool, FfmpegError> {
    let unreadable = |err: &dyn std::fmt::Display| {
        FfmpegError::FfprobeFailed(format!("ffprobe listed no key frames: {err}"))
    };
    let list: Value = serde_json::from_slice(frames).map_err(|err| unreadable(&err))?;
    let frames = list["frames"]
        .as_array()
        .ok_or_else(|| unreadable(&"the list is missing"))?;
    // Pictures that are not turned have none.
    let matrix = |frame: &Value| {
        let mut side_data = frame["side_data_list"].as_array().into_iter().flatten();
        side_data.find_map(|data| data["displaymatrix"].as_str().map(str::to_owned))
    };
    let mut matrices = frames.iter().map(matrix);
    let first = matrices.next().flatten();
    Ok(matrices.any(|matrix| matrix != first))
}

/// The filters repeat the last frame of the shorter video without a word. `scored` frames were
/// compared, each `every` frames apart. Returns the number of frames of the new video.
///
/// With `film`, the frames of the original are those that its filters made (ADR 0191).
///
/// With `same_length`, both videos must have the same number: when a conversion left out or doubled
/// frames, those after them have other positions.
pub(super) fn check_frames(
    output: &Output,
    scored: usize,
    every: usize,
    film: bool,
    same_length: bool,
) -> Result<usize, FfmpegError> {
    let log = String::from_utf8_lossy(&output.stderr);
    let decoded = |input: &str| {
        log.lines()
            .filter(|line| line.contains(input) && line.contains("(video)"))
            .filter_map(|line| {
                let (before, _) = line.split_once(" frames decoded")?;
                before.rsplit(' ').next()?.parse::<usize>().ok()
            })
            .max()
    };
    let old = if film {
        film::pictures_made(&log)
    } else {
        decoded("Input stream #1:")
    };
    let (Some(new), Some(old)) = (decoded("Input stream #0:"), old) else {
        return Err(failed(&"FFmpeg did not report how many frames it decoded"));
    };
    // `old` also counts frames ahead of the start of a sample.
    if same_length && new != old {
        return Err(FfmpegError::UnsupportedInput(format!(
            "frames are compared by their position, but the converted video has {new} and the \
             original {old}"
        )));
    }
    if scored == 0 || scored != new.div_ceil(every) || old < new {
        return Err(FfmpegError::OutputFactsMismatch(format!(
            "the new video has {new} frames, but {scored} were compared and its source has {old}"
        )));
    }
    Ok(new)
}

/// Average and worst scenes of a whole video that lasts `duration_ms`.
pub(super) fn summary(scores: &[f64], duration_ms: u64) -> QualityScores {
    let frames = u64::try_from(scores.len()).unwrap_or(u64::MAX);
    let per_scene = frames
        .saturating_mul(SCENE_MS)
        .checked_div(duration_ms)
        .and_then(|frames| usize::try_from(frames).ok())
        .unwrap_or(scores.len())
        .clamp(1, scores.len().max(1));
    // The last scene is left out when it is shorter than the others.
    let mut scenes: Vec<Score> = scores.chunks_exact(per_scene).map(average).collect();
    scenes.sort_unstable();
    QualityScores {
        average: average(scores),
        worst_scenes: scenes.get(scenes.len() / 20).copied().unwrap_or(Score(0)),
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "scores are between 0 and 100, and a video has far fewer than 2^52 frames"
)]
pub(super) fn average(scores: &[f64]) -> Score {
    let mean = scores.iter().sum::<f64>() / scores.len().max(1) as f64;
    Score((mean * 100.0).round() as u32)
}

/// The filter of a metric, and graphs that compare a test picture with itself.
pub(crate) const fn quality_test_graphs(
    metric: QualityMetric,
) -> (&'static str, &'static [&'static str]) {
    match metric {
        QualityMetric::Vmaf => (
            "libvmaf",
            &[
                "[0:v][1:v]libvmaf=model=version=vmaf_v0.6.1",
                "[0:v][1:v]libvmaf=model=version=vmaf_4k_v0.6.1",
            ],
        ),
        QualityMetric::Xpsnr => (
            "xpsnr",
            &["[0:v]pad=ceil(iw/64)*64:ih,copy[whole];[whole][1:v]xpsnr"],
        ),
    }
}

#[cfg(test)]
#[path = "score_test.rs"]
mod tests;
