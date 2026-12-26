//! Compares an encode with its source, frame by frame.

use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Output;

use serde_json::Value;
use tokio::process::Command;
use tokio::time::Duration;
use voom_core::QualityMetric;
use voom_worker_protocol::{
    MediaTool, QualityScores, Score, ToolRunPurpose, TranscodeVideoProfile,
};

use super::super::args::{KEEP_FILTERS, cpu_filters};
use super::super::process::{classify_process_failure, recorded_output, run_ffmpeg_command};
use super::super::{FfmpegConfig, FfmpegError, VideoTranscodeInput};

/// XPSNR has no value for a frame without any difference, and grows without limit near it.
const HIGHEST_XPSNR: f64 = 60.0;
const SCENE_MS: u64 = 4000;

/// How the frames of one job are compared.
#[derive(Debug, Clone)]
pub(super) struct Scoring {
    pub(super) metric: QualityMetric,
    /// What the job does to the picture before it encodes it.
    pub(super) source_filters: Option<String>,
    /// Whether the encode gets its pictures from an NVIDIA decoder.
    pub(super) nvidia_decode: bool,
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

impl Scoring {
    pub(super) fn new(
        profile: &TranscodeVideoProfile,
        metric: QualityMetric,
        input: VideoTranscodeInput<'_>,
        threads: usize,
    ) -> Result<Self, FfmpegError> {
        let (width, height) = voom_core::capped_video_size(
            (input.width, input.height),
            profile.max_width,
            profile.max_height,
        );
        let pixel_format = voom_core::expected_output_pixel_format(profile)
            .map_err(FfmpegError::OutputFactsMismatch)?
            .unwrap_or(input.pixel_format)
            .to_owned();
        Ok(Self {
            metric,
            source_filters: cpu_filters(profile, input),
            nvidia_decode: profile.decode.is_nvidia(),
            pixel_format,
            threads,
            model: vmaf_model(width, height),
        })
    }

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
        let mut command = Command::new(&config.ffmpeg_path);
        // The number of decoded frames is written only at this log level.
        command
            .current_dir(folder)
            .args(["-hide_banner", "-nostdin", "-nostats", "-v", "verbose"])
            .arg("-i")
            .arg(encoded)
            .args(KEEP_FILTERS)
            .args(sample)
            .arg("-i")
            .arg(source)
            .arg("-filter_complex")
            .arg(self.graph(&log_name))
            .args(["-fps_mode", "passthrough", "-f", "null", "-"])
            .kill_on_drop(true);
        let output = run_ffmpeg_command(config, command, ToolRunPurpose::Score).await?;
        let metric = self.metric;
        let scores = tokio::task::spawn_blocking(move || {
            let scores = read_scores(metric, &log);
            let removed = std::fs::remove_file(&log);
            scores.and_then(|scores| removed.map(|()| scores).map_err(|err| err.to_string()))
        })
        .await
        .map_err(|err| failed(&err))?
        .map_err(|err| failed(&err))?;
        check_picture(&output, self.nvidia_decode)?;
        check_frames(&output, scores.len())?;
        Ok(scores)
    }

    /// Frames are paired by their position: the times of an encode can differ slightly from those
    /// of its source.
    fn graph(&self, log_name: &str) -> String {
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
            // This filter weighs the errors by its first video, which must be the source.
            QualityMetric::Xpsnr => format!("[old][new]xpsnr=stats_file={log_name}"),
        };
        format!("[0:v:0]{same}[new];[1:V:0]{filters}{same}[old];{compare}")
    }

    /// The model behind the score, for the record.
    pub(super) fn model_name(&self) -> Option<String> {
        (self.metric == QualityMetric::Vmaf).then(|| self.model.to_owned())
    }
}

fn failed(error: &impl ToString) -> FfmpegError {
    FfmpegError::FfmpegFailed(format!(
        "the quality could not be measured: {}",
        error.to_string()
    ))
}

fn read_scores(metric: QualityMetric, log: &Path) -> Result<Vec<f64>, String> {
    let file = std::fs::File::open(log).map_err(|err| err.to_string())?;
    let lines = BufReader::new(file)
        .lines()
        .map(|line| line.map_err(|err| err.to_string()));
    match metric {
        QualityMetric::Vmaf => vmaf_scores(lines),
        QualityMetric::Xpsnr => xpsnr_scores(lines),
    }
}

fn vmaf_scores(
    mut lines: impl Iterator<Item = Result<String, String>>,
) -> Result<Vec<f64>, String> {
    let header = lines.next().ok_or("the score file is empty")??;
    let column = header
        .split(',')
        .position(|name| name == "vmaf")
        .ok_or("the score file has no column `vmaf`")?;
    lines
        .map(|line| {
            let line = line?;
            line.split(',')
                .nth(column)
                .and_then(score)
                .ok_or_else(|| format!("no score in the line `{line}`"))
        })
        .collect()
}

/// Takes the score of the brightness. The file ends with a summary.
fn xpsnr_scores(lines: impl Iterator<Item = Result<String, String>>) -> Result<Vec<f64>, String> {
    lines
        .filter(|line| line.as_ref().map_or(true, |line| line.starts_with("n:")))
        .map(|line| {
            let line = line?;
            line.split_once("XPSNR y:")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|text| match text {
                    "inf" => Some(HIGHEST_XPSNR),
                    _ => score(text).map(|score| score.min(HIGHEST_XPSNR)),
                })
                .ok_or_else(|| format!("no score in the line `{line}`"))
        })
        .collect()
}

fn score(text: &str) -> Option<f64> {
    text.parse::<f64>()
        .ok()
        .filter(|score| score.is_finite() && *score >= 0.0)
}

/// `FFmpeg` reports the pictures that differ from the first one. The encoder gets all of them in the
/// first one's size and format. What a larger or an HDR part loses by that shows in no score, because
/// the source goes through the same filters.
///
/// An NVIDIA decoder gives the last pictures of a part the colour tags of the next one, so they would
/// be converted wrongly. Only colours that are unstated at the start are not converted at all.
fn check_picture(output: &Output, nvidia_decode: bool) -> Result<(), FfmpegError> {
    let log = String::from_utf8_lossy(&output.stderr);
    let changes = log
        .lines()
        .filter_map(|line| line.split_once(", incoming frame - "));
    for (first, later) in changes {
        let value = |text: &str, name: &str| {
            let mut words = text.split_whitespace();
            words.find(|word| *word == name)?;
            words.next().map(str::to_owned)
        };
        let size = |text| Some(format!("{}x{}", value(text, "w:")?, value(text, "h:")?));
        let matrix = |text| value(text, "csp:").filter(|name| name != "unknown");
        let is_wide = |text| matrix(text).is_some_and(|name| name.starts_with("bt2020"));
        let is_full = |text| value(text, "range:").as_deref() == Some("pc");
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
        } else if nvidia_decode
            && (is_full(first) != is_full(later)
                || matrix(first).is_some_and(|name| Some(name) != matrix(later)))
        {
            "its colours change partway, which needs `decode: software`".to_owned()
        } else {
            continue;
        };
        return Err(changing(&change));
    }
    Ok(())
}

fn changing(change: &str) -> FfmpegError {
    FfmpegError::UnsupportedInput(format!(
        "a video with a quality target needs the same kind of picture from start to end, but \
         {change}"
    ))
}

/// Refuses a video whose pictures are turned or mirrored in another way partway. The filters turn
/// all of them like the first one, and `FFmpeg` does not report it. Only H.264 and HEVC state this for
/// their pictures, and a new value starts at a key frame.
pub(super) async fn check_rotation(
    config: &FfmpegConfig,
    source: &Path,
    codec: &str,
) -> Result<(), FfmpegError> {
    if !matches!(codec, "h264" | "hevc") {
        return Ok(());
    }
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

/// The filters repeat the last frame of the shorter video without a word.
fn check_frames(output: &Output, scored: usize) -> Result<(), FfmpegError> {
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
    let (Some(new), Some(old)) = (decoded("Input stream #0:"), decoded("Input stream #1:")) else {
        return Err(failed(&"FFmpeg did not report how many frames it decoded"));
    };
    // `old` also counts frames ahead of the start of a sample.
    if scored == 0 || scored != new || old < new {
        return Err(FfmpegError::OutputFactsMismatch(format!(
            "the new video has {new} frames, but {scored} were compared and its source has {old}"
        )));
    }
    Ok(())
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
        QualityMetric::Xpsnr => ("xpsnr", &["[0:v][1:v]xpsnr"]),
    }
}

/// The time a score may take. Reading both videos takes a fixed share of their length.
pub(super) fn time_limit(config: &FfmpegConfig, duration_ms: u64) -> Duration {
    config
        .process_timeout
        .max(Duration::from_millis(duration_ms.saturating_mul(6)))
}

#[cfg(test)]
#[path = "score_test.rs"]
mod tests;
