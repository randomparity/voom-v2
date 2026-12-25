//! Reads a finished file and its original to their ends and compares them (ADR 0183).

use std::collections::BTreeMap;
use std::path::Path;

use tokio::process::Command;
use voom_worker_protocol::{FileContent, MediaTool, StreamContent, StreamKind, ToolRunPurpose};

use super::process::{classify_process_failure, recorded_lines, recorded_output};
use super::{FfmpegConfig, FfmpegError};

/// 44 finished files differed by at most 0.06 seconds from their originals.
const TOLERANCE_MS: i64 = 500;

/// Times are rounded to milliseconds, and some audio frames last longer than their packets say.
const PAUSE_MS: i64 = 50;

/// `FFmpeg` marks packets with this that an edit list hides.
const HIDDEN_PACKET: u32 = 4;

/// What a file has, and when each picture of its first videos is shown.
pub(crate) struct ReadContent {
    pub(crate) content: FileContent,
    /// For each video stream, sorted, in milliseconds.
    pub(crate) pictures: Vec<Vec<i64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// Lists the stored packets.
    Packets,
    /// Decodes each video and audio stream.
    Decode,
}

/// Lists all packets of the original and the end that its header states.
pub(crate) async fn original_content(
    config: &FfmpegConfig,
    path: &Path,
) -> Result<ReadContent, FfmpegError> {
    let stated_ms = stated_end(config, path).await?;
    let mut read = read_to_end(config, path, Reading::Packets).await?;
    read.content.stated_ms = stated_ms;
    Ok(read)
}

/// Decodes the finished file.
pub(crate) async fn finished_content(
    config: &FfmpegConfig,
    path: &Path,
) -> Result<ReadContent, FfmpegError> {
    read_to_end(config, path, Reading::Decode).await
}

async fn stated_end(config: &FfmpegConfig, path: &Path) -> Result<Option<i64>, FfmpegError> {
    let mut command = Command::new(&config.ffprobe_path);
    command
        .args(["-v", "error", "-show_entries"])
        .args(["format=format_name,start_time,duration"])
        .args(["-of", "default=noprint_wrappers=1"])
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
    Ok(end_in_header(&String::from_utf8_lossy(&output.stdout)))
}

/// Matroska states its length from the time zero, other formats from the start of the content.
fn end_in_header(probe: &str) -> Option<i64> {
    let value = |name: &str| {
        let mut lines = probe.lines().filter_map(|line| line.split_once('='));
        lines.find(|(key, _)| *key == name).map(|(_, value)| value)
    };
    let length = milliseconds(value("duration")?).filter(|length| *length > 0)?;
    if value("format_name")?.starts_with("matroska") {
        return Some(length);
    }
    let start = value("start_time").and_then(milliseconds).unwrap_or(0);
    length.checked_add(start)
}

/// Whole milliseconds of a number of seconds, such as `1291.250000`.
fn milliseconds(seconds: &str) -> Option<i64> {
    if let Some(positive) = seconds.strip_prefix('-') {
        return milliseconds(positive).map(|value| -value);
    }
    let (whole, fraction) = seconds.trim().split_once('.')?;
    let whole: i64 = whole.parse().ok()?;
    let fraction: i64 = fraction.get(..3)?.parse().ok()?;
    whole.checked_mul(1000)?.checked_add(fraction)
}

async fn read_to_end(
    config: &FfmpegConfig,
    path: &Path,
    reading: Reading,
) -> Result<ReadContent, FfmpegError> {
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
    let first_error = errors.next().map(without_address);
    let errors = errors.count() as u64 + u64::from(first_error.is_some());
    let (streams, pictures) = listing.finish();
    Ok(ReadContent {
        content: FileContent {
            stated_ms: None,
            errors,
            first_error,
            streams,
        },
        pictures,
    })
}

/// `[h264 @ 0x55d0c8]` becomes `[h264]`: the address is another one in every run.
fn without_address(message: &str) -> String {
    let Some((before, after)) = message.split_once(" @ 0x") else {
        return message.to_owned();
    };
    let after = after.trim_start_matches(|digit: char| digit.is_ascii_hexdigit());
    format!("{before}{after}")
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
    /// The pauses of an audio track.
    pauses_ms: i64,
    /// When the pictures of a video are shown.
    pictures: Vec<i64>,
}

impl Track {
    fn milliseconds(&self, time: i64) -> Option<i64> {
        let (numerator, denominator) = self.unit;
        let time = (i128::from(time) * 1000 * i128::from(numerator))
            .checked_div(i128::from(denominator))?;
        i64::try_from(time).ok()
    }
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
        let flags = fields.find_map(|field| field.strip_prefix("F=0x"));
        let flags = flags.and_then(|flags| u32::from_str_radix(flags, 16).ok());
        if flags.is_some_and(|flags| flags & HIDDEN_PACKET != 0) {
            return;
        }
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
        match (track.kind, track.end) {
            (Some(StreamKind::Video), _) => track.pictures.extend(track.milliseconds(time)),
            (Some(StreamKind::Audio), Some(last)) => {
                let pause = track.milliseconds(time.saturating_sub(last));
                track.pauses_ms += pause.filter(|pause| *pause > PAUSE_MS).unwrap_or(0);
            }
            _ => {}
        }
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

    fn finish(self) -> (Vec<StreamContent>, Vec<Vec<i64>>) {
        let mut streams = Vec::new();
        let mut pictures = Vec::new();
        for mut track in self.0.into_values() {
            let time = |value: Option<i64>| track.milliseconds(value.unwrap_or(0));
            let (Some(kind), Some(start_ms), Some(end_ms)) =
                (track.kind, time(track.start), time(track.end))
            else {
                continue;
            };
            streams.push(StreamContent {
                kind,
                frames: track.frames,
                start_ms,
                end_ms,
                pauses_ms: track.pauses_ms,
            });
            if kind == StreamKind::Video {
                track.pictures.sort_unstable();
                pictures.push(track.pictures);
            }
        }
        (streams, pictures)
    }
}

/// What makes an original unfit to be compared with, or to be replaced.
pub(crate) fn original_problems(original: &FileContent) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(error) = &original.first_error {
        problems.push(format!(
            "the original is damaged: reading it gave errors ({}), the first is: {error}",
            original.errors
        ));
    }
    let end = original.streams.iter().map(|stream| stream.end_ms).max();
    match (original.stated_ms, end) {
        (None, _) => problems.push("the original does not state its length".to_owned()),
        (_, None) => problems.push("the original has no video, audio or subtitles".to_owned()),
        (Some(stated), Some(end)) if stated > end + TOLERANCE_MS => problems.push(format!(
            "the original is cut: it states that it ends at {}, but its content ends at {}",
            seconds(stated),
            seconds(end)
        )),
        _ => {}
    }
    problems
}

/// How the finished file falls short of its original.
pub(crate) fn finished_problems(finished: &ReadContent, original: &ReadContent) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(error) = &finished.content.first_error {
        problems.push(format!(
            "decoding the finished file gave errors ({}), the first is: {error}",
            finished.content.errors
        ));
    }
    // A file can begin at any time, so times count from its first picture.
    let bases = (base(&finished.content), base(&original.content));
    problems.extend(video_problems(finished, original, bases));
    problems.extend(audio_problems(&finished.content, &original.content, bases));
    problems
}

fn video_problems(
    finished: &ReadContent,
    original: &ReadContent,
    bases: (i64, i64),
) -> Vec<String> {
    let mut problems = Vec::new();
    let new = of_kind(&finished.content, StreamKind::Video, bases.0);
    let old = of_kind(&original.content, StreamKind::Video, bases.1);
    if new.len() != old.len() {
        problems.push(format!(
            "the finished file has {} video streams, the original {}",
            new.len(),
            old.len()
        ));
    }
    let pictures = finished.pictures.iter().zip(&original.pictures);
    for ((new, old), pictures) in new.iter().zip(&old).zip(pictures) {
        if (new.end_ms - old.end_ms).abs() > TOLERANCE_MS {
            problems.push(format!(
                "the video ends at {}, in the original at {}",
                seconds(new.end_ms),
                seconds(old.end_ms)
            ));
        }
        // In video of two fields, a packet can be half a picture. Its time tells.
        let missing = old
            .frames
            .saturating_sub(new.frames)
            .min(not_shown(pictures, bases));
        if missing > frames_in_tolerance(old) {
            problems.push(format!(
                "{missing} of the original's {} video frames are missing",
                old.frames
            ));
        }
    }
    problems
}

/// How many times of the original's pictures have no picture near them in the finished file.
fn not_shown((new, old): (&Vec<i64>, &Vec<i64>), bases: (i64, i64)) -> u64 {
    let length = new
        .last()
        .zip(new.first())
        .map_or(0, |(end, start)| end - start);
    let spacing = length / i64::try_from(new.len()).unwrap_or(i64::MAX).max(1);
    let near = spacing * 3 / 4;
    let missing = old.iter().filter(|time| {
        let time = *time - bases.1 + bases.0;
        let next = new.partition_point(|shown| *shown < time - near);
        new.get(next).is_none_or(|shown| *shown > time + near)
    });
    missing.count() as u64
}

fn audio_problems(
    finished: &FileContent,
    original: &FileContent,
    bases: (i64, i64),
) -> Vec<String> {
    let new = of_kind(finished, StreamKind::Audio, bases.0);
    let old = of_kind(original, StreamKind::Audio, bases.1);
    if new.is_empty() && !old.is_empty() {
        return vec!["the finished file has no audio, the original has".to_owned()];
    }
    let mut problems = Vec::new();
    for (position, new) in new.iter().enumerate() {
        let complete = old.iter().any(|old| {
            (new.end_ms - old.end_ms).abs() <= TOLERANCE_MS
                && new.start_ms <= old.start_ms + TOLERANCE_MS
                && new.pauses_ms <= old.pauses_ms + TOLERANCE_MS
        });
        if !complete {
            let old: Vec<String> = old.iter().map(times).collect();
            problems.push(format!(
                "audio track {} has sound {}, those of the original {}",
                position + 1,
                times(new),
                old.join(", ")
            ));
        }
    }
    problems
}

/// `from 0.000 s to 60.020 s with pauses of 2.000 s`
fn times(track: &StreamContent) -> String {
    let pauses = match track.pauses_ms {
        0 => String::new(),
        pauses => format!(" with pauses of {}", seconds(pauses)),
    };
    let (start, end) = (seconds(track.start_ms), seconds(track.end_ms));
    format!("from {start} to {end}{pauses}")
}

/// The streams of one kind, with times counted from `base`.
fn of_kind(content: &FileContent, kind: StreamKind, base: i64) -> Vec<StreamContent> {
    let same = content.streams.iter().filter(|stream| stream.kind == kind);
    same.map(|stream| StreamContent {
        start_ms: stream.start_ms - base,
        end_ms: stream.end_ms - base,
        ..stream.clone()
    })
    .collect()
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
