//! Reads a finished file and its original to their ends and compares them (ADR 0183).

use std::collections::BTreeMap;
use std::path::Path;

use tokio::process::Command;
use voom_worker_protocol::{FileContent, MediaTool, StreamContent, StreamKind, ToolRunPurpose};

use super::process::{classify_process_failure, recorded_lines, recorded_output};
use super::{FfmpegConfig, FfmpegError};

/// 44 finished files differed by at most 0.06 seconds from their originals.
const TOLERANCE_MS: i64 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// Lists the stored packets.
    Packets,
    /// Decodes each video and audio stream.
    Decode,
}

/// Lists all packets of the original and the length that its header states.
pub(crate) async fn original_content(
    config: &FfmpegConfig,
    path: &Path,
) -> Result<FileContent, FfmpegError> {
    let stated_ms = stated_length(config, path).await?;
    let mut content = read_to_end(config, path, Reading::Packets).await?;
    content.stated_ms = stated_ms;
    Ok(content)
}

/// Decodes the finished file.
pub(crate) async fn finished_content(
    config: &FfmpegConfig,
    path: &Path,
) -> Result<FileContent, FfmpegError> {
    read_to_end(config, path, Reading::Decode).await
}

async fn stated_length(config: &FfmpegConfig, path: &Path) -> Result<Option<i64>, FfmpegError> {
    let mut command = Command::new(&config.ffprobe_path);
    command
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(path)
        .kill_on_drop(true);
    let failed = FfmpegError::FfprobeFailed;
    let output = recorded_output(
        config,
        &mut command,
        ToolRunPurpose::Probe,
        MediaTool::Ffprobe,
        failed,
    )
    .await?;
    if !output.status.success() {
        return Err(classify_process_failure(
            MediaTool::Ffprobe,
            &output,
            failed,
        ));
    }
    Ok(milliseconds(&String::from_utf8_lossy(&output.stdout)))
}

/// Whole milliseconds of a positive number of seconds, such as `1291.250000`.
fn milliseconds(seconds: &str) -> Option<i64> {
    let (whole, fraction) = seconds.trim().split_once('.')?;
    let whole: i64 = whole.parse().ok()?;
    let fraction: i64 = fraction.get(..3)?.parse().ok()?;
    let total = whole.checked_mul(1000)?.checked_add(fraction)?;
    (total > 0).then_some(total)
}

async fn read_to_end(
    config: &FfmpegConfig,
    path: &Path,
    reading: Reading,
) -> Result<FileContent, FfmpegError> {
    let mut command = Command::new(&config.ffmpeg_path);
    command
        .args(["-hide_banner", "-nostdin", "-nostats", "-v", "error"])
        .args(["-copyts", "-i"])
        .arg(path)
        .args(["-map", "0:V?", "-map", "0:a?"]);
    match reading {
        Reading::Packets => command.args(["-map", "0:s?", "-c", "copy"]),
        Reading::Decode => command.args([
            "-c:v",
            "wrapped_avframe",
            "-c:a",
            "pcm_s16le",
            "-fps_mode",
            "passthrough",
        ]),
    };
    command.args(["-f", "framecrc", "-"]).kill_on_drop(true);
    let mut listing = Listing::default();
    let output = recorded_lines(config, command, ToolRunPurpose::Check, |line| {
        listing.add(line);
    })
    .await?;
    if !output.status.success() {
        return Err(classify_process_failure(
            MediaTool::Ffmpeg,
            &output,
            FfmpegError::FfmpegFailed,
        ));
    }
    let messages = String::from_utf8_lossy(&output.stderr);
    let mut errors = messages.lines().filter(|line| !line.trim().is_empty());
    let first_error = errors.next().map(str::to_owned);
    Ok(FileContent {
        stated_ms: None,
        errors: errors.count() as u64 + u64::from(first_error.is_some()),
        first_error,
        streams: listing.streams(),
    })
}

/// The `framecrc` output of `FFmpeg`: a header, then one line per packet or frame.
#[derive(Debug, Default)]
struct Listing(BTreeMap<usize, Track>);

#[derive(Debug, Default)]
struct Track {
    kind: Option<StreamKind>,
    /// Length of one unit of time, as a fraction of a second.
    unit: (i64, i64),
    frames: u64,
    start: Option<i64>,
    end: Option<i64>,
}

impl Listing {
    fn add(&mut self, line: &str) {
        if let Some(header) = line.strip_prefix('#') {
            self.add_header(header);
            return;
        }
        let mut fields = line.split(',').map(str::trim);
        let mut number = || fields.next().and_then(|field| field.parse::<i64>().ok());
        let (stream, dts, pts, duration) = (number(), number(), number(), number());
        let Some(track) = stream
            .and_then(|stream| usize::try_from(stream).ok())
            .and_then(|stream| self.0.get_mut(&stream))
        else {
            return;
        };
        track.frames += 1;
        // Some streams have packets without the time at which they are shown.
        let known = |time: Option<i64>| time.filter(|time| *time != i64::MIN);
        let Some(time) = known(pts).or_else(|| known(dts)) else {
            return;
        };
        let end = time.saturating_add(duration.unwrap_or(0));
        track.start = Some(track.start.map_or(time, |start| start.min(time)));
        track.end = Some(track.end.map_or(end, |last| last.max(end)));
    }

    /// `#tb 0: 1/1000` and `#media_type 0: video`.
    fn add_header(&mut self, header: &str) {
        let Some((name, value)) = header.split_once(':') else {
            return;
        };
        let Some((name, stream)) = name.split_once(' ') else {
            return;
        };
        let Ok(stream) = stream.trim().parse() else {
            return;
        };
        let value = value.trim();
        match name {
            "tb" => {
                if let Some((numerator, denominator)) = value.split_once('/')
                    && let (Ok(numerator), Ok(denominator)) =
                        (numerator.parse(), denominator.parse())
                {
                    self.0.entry(stream).or_default().unit = (numerator, denominator);
                }
            }
            "media_type" => {
                self.0.entry(stream).or_default().kind = match value {
                    "video" => Some(StreamKind::Video),
                    "audio" => Some(StreamKind::Audio),
                    "subtitle" => Some(StreamKind::Subtitle),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    fn streams(self) -> Vec<StreamContent> {
        self.0
            .into_values()
            .filter_map(|track| {
                let (numerator, denominator) = track.unit;
                let time = |value: Option<i64>| {
                    let value = i128::from(value.unwrap_or(0));
                    let time = (value * 1000 * i128::from(numerator))
                        .checked_div(i128::from(denominator))?;
                    i64::try_from(time).ok()
                };
                Some(StreamContent {
                    kind: track.kind?,
                    frames: track.frames,
                    start_ms: time(track.start)?,
                    end_ms: time(track.end)?,
                })
            })
            .collect()
    }
}

/// What makes an original unfit to be compared with, or to be replaced.
pub(crate) fn original_problems(original: &FileContent) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(error) = &original.first_error {
        problems.push(format!(
            "the original is damaged: reading it gave {} errors, the first is: {error}",
            original.errors
        ));
    }
    let end = original.streams.iter().map(|stream| stream.end_ms).max();
    match (original.stated_ms, end) {
        (None, _) => problems.push("the original does not state its length".to_owned()),
        (_, None) => problems.push("the original has no video, audio or subtitles".to_owned()),
        (Some(stated), Some(end)) if stated > end + TOLERANCE_MS => problems.push(format!(
            "the original is cut: it states a length of {}, but its content ends at {}",
            seconds(stated),
            seconds(end)
        )),
        _ => {}
    }
    problems
}

/// How the finished file falls short of its original.
pub(crate) fn finished_problems(finished: &FileContent, original: &FileContent) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(error) = &finished.first_error {
        problems.push(format!(
            "decoding the finished file gave {} errors, the first is: {error}",
            finished.errors
        ));
    }
    let of = |content: &FileContent, kind| -> Vec<StreamContent> {
        let same = content.streams.iter().filter(|stream| stream.kind == kind);
        same.cloned().collect()
    };
    let videos = (
        of(finished, StreamKind::Video),
        of(original, StreamKind::Video),
    );
    let audios = (
        of(finished, StreamKind::Audio),
        of(original, StreamKind::Audio),
    );
    // A file can begin at any time, so lengths count from its first picture.
    let bases = (base(finished), base(original));
    if videos.0.len() != videos.1.len() {
        problems.push(format!(
            "the finished file has {} video streams, the original {}",
            videos.0.len(),
            videos.1.len()
        ));
    }
    for (new, old) in videos.0.iter().zip(&videos.1) {
        let (new_end, old_end) = (new.end_ms - bases.0, old.end_ms - bases.1);
        if (new_end - old_end).abs() > TOLERANCE_MS {
            problems.push(format!(
                "the video ends at {}, in the original at {}",
                seconds(new_end),
                seconds(old_end)
            ));
        }
        let missing = old.frames.saturating_sub(new.frames);
        if missing > frames_in_tolerance(old) {
            problems.push(format!(
                "{missing} of the original's {} video frames are missing",
                old.frames
            ));
        }
    }
    if audios.0.is_empty() && !audios.1.is_empty() {
        problems.push("the finished file has no audio, the original has".to_owned());
    }
    for (position, new) in audios.0.iter().enumerate() {
        let end = new.end_ms - bases.0;
        let old_ends = || audios.1.iter().map(|old| old.end_ms - bases.1);
        if !old_ends().any(|old| (end - old).abs() <= TOLERANCE_MS) {
            let ends: Vec<String> = old_ends().map(seconds).collect();
            problems.push(format!(
                "audio track {} ends at {}, those of the original at {}",
                position + 1,
                seconds(end),
                ends.join(", ")
            ));
        }
    }
    problems
}

fn base(content: &FileContent) -> i64 {
    let video = content.streams.iter().find(|s| s.kind == StreamKind::Video);
    video.map_or_else(
        || {
            let starts = content.streams.iter().map(|stream| stream.start_ms);
            starts.min().unwrap_or(0)
        },
        |video| video.start_ms,
    )
}

/// How many frames of `video` are shown in the tolerated time.
fn frames_in_tolerance(video: &StreamContent) -> u64 {
    let length = u64::try_from(video.end_ms - video.start_ms).unwrap_or(0);
    let frames = video.frames.saturating_mul(TOLERANCE_MS.unsigned_abs());
    frames.checked_div(length).unwrap_or(0).max(1)
}

fn seconds(milliseconds: i64) -> String {
    let sign = if milliseconds < 0 { "-" } else { "" };
    let milliseconds = milliseconds.unsigned_abs();
    format!("{sign}{}.{:03} s", milliseconds / 1000, milliseconds % 1000)
}

#[cfg(test)]
#[path = "content_test.rs"]
mod tests;
