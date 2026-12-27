//! Reads a finished file and its original to their ends and compares them (ADR 0183).

use std::collections::BTreeMap;
use std::path::Path;

use tokio::process::Command;
use voom_worker_protocol::{FileContent, MediaTool, StreamContent, StreamKind, ToolRunPurpose};

use super::process::{classify_process_failure, error_lines, recorded_lines, recorded_output};
use super::{FfmpegConfig, FfmpegError};

/// 44 finished files differed by at most 0.06 seconds from their originals.
const TOLERANCE_MS: i64 = 500;

/// Times are rounded to milliseconds, and some audio frames last longer than their packets say.
const PAUSE_MS: i64 = 50;

/// A pause of the original that is longer than this is still a pause after a conversion, which can
/// make it a packet shorter.
const LASTING_PAUSE_MS: i64 = 100;

/// `FFmpeg` marks packets with this that an edit list hides.
const HIDDEN_PACKET: u32 = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Reading {
    /// Lists the stored packets.
    #[default]
    Packets,
    /// Decodes each video and audio stream, and lists the stored subtitles.
    Decode,
}

/// Lists all packets of the original and the end that its header states.
pub(crate) async fn original_content(
    config: &FfmpegConfig,
    path: &Path,
) -> Result<FileContent, FfmpegError> {
    let stated_ms = stated_end(config, path).await?;
    let config = &config.for_length(stated_ms.and_then(|ms| ms.try_into().ok()));
    let mut original = read_to_end(config, path, Reading::Packets).await?;
    original.stated_ms = stated_ms;
    Ok(original)
}

/// Decodes the original too, when the finished file seems to lack pictures or has pauses in its
/// sound. A packet can be a part of a picture, such as one of its two fields, and packets do not
/// show every pause, so packets alone do not prove a loss.
pub(crate) async fn decode_original(
    config: &FfmpegConfig,
    path: &Path,
    original: &mut FileContent,
) -> Result<(), FfmpegError> {
    let decoded = read_to_end(config, path, Reading::Decode).await?;
    original.errors = decoded.errors;
    original.first_error = decoded.first_error;
    for kind in [StreamKind::Video, StreamKind::Audio] {
        let stored = original.streams.iter_mut().filter(|s| s.kind == kind);
        let decoded = decoded.streams.iter().filter(|s| s.kind == kind);
        for (stored, decoded) in stored.zip(decoded) {
            if kind == StreamKind::Video {
                stored.frames = decoded.frames;
            }
            stored.pauses_ms = decoded.pauses_ms;
            stored.pauses.clone_from(&decoded.pauses);
        }
    }
    Ok(())
}

/// Decodes the finished file.
pub(crate) async fn finished_content(
    config: &FfmpegConfig,
    path: &Path,
) -> Result<FileContent, FfmpegError> {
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
) -> Result<FileContent, FfmpegError> {
    let mut command = Command::new(&config.ffmpeg_path);
    command
        .args(["-hide_banner", "-nostdin", "-nostats", "-v", "error"])
        .args(["-copyts", "-i"])
        .arg(path)
        .args(["-map", "0:V?", "-map", "0:a?", "-map", "0:s?"]);
    match reading {
        Reading::Packets => command.args(["-c", "copy"]),
        Reading::Decode => command.args([
            "-c:v",
            "wrapped_avframe",
            "-c:a",
            "pcm_s16le",
            "-c:s",
            "copy",
            // Otherwise FFmpeg holds decoded pictures in memory for ten seconds while it waits for
            // the next subtitle.
            "-max_interleave_delta",
            "1",
            "-fps_mode",
            "passthrough",
            // FFmpeg counts in ticks of the frame rate it guessed from the start of the file. When
            // the rate rises later, several pictures would get the same tick.
            "-enc_time_base:v",
            "1:10000000",
        ]),
    };
    command.args(["-f", "framecrc", "-"]).kill_on_drop(true);
    let mut listing = Listing::new(reading);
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
    let mut errors = error_lines(config, &messages, Some(&config.provider_version), path)
        .await
        .into_iter();
    let first_error = errors.next().map(without_address);
    let errors = errors.count() as u64 + u64::from(first_error.is_some());
    Ok(FileContent {
        stated_ms: None,
        errors,
        first_error,
        streams: listing.finish(),
    })
}

/// `[h264 @ 0x55d0c8]` becomes `[h264]`: the addresses are others in every run.
fn without_address(message: &str) -> String {
    let mut parts = message.split(" @ 0x");
    let mut text = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        text.push_str(part.trim_start_matches(|digit: char| digit.is_ascii_hexdigit()));
    }
    text
}

/// The `framecrc` output of `FFmpeg`: a header, then one line per packet or frame.
#[derive(Debug, Default)]
struct Listing {
    reading: Reading,
    tracks: BTreeMap<usize, Track>,
}

#[derive(Debug, Default)]
struct Track {
    kind: Option<StreamKind>,
    /// Length of one unit of time, as a fraction of a second.
    unit: (i64, i64),
    frames: u64,
    start: Option<i64>,
    end: Option<i64>,
    /// The time of the line before.
    last: Option<i64>,
    /// The start and end of each pause of a decoded audio track.
    pauses: Vec<(i64, i64)>,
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
    fn new(reading: Reading) -> Self {
        Self {
            reading,
            tracks: BTreeMap::new(),
        }
    }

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
            .and_then(|stream| self.tracks.get_mut(&stream))
        else {
            return;
        };
        // Some streams have packets without the time at which they are shown.
        let known = |time: Option<i64>| time.filter(|time| *time != i64::MIN);
        let Some(time) = known(pts).or_else(|| known(dts)) else {
            track.frames += 1;
            return;
        };
        let duration = duration.unwrap_or(0);
        let last = track.last.replace(time);
        let end = time.saturating_add(duration);
        match (track.kind, last) {
            // Of two pictures for the same time, one is shown.
            (Some(StreamKind::Video), Some(last))
                if self.reading == Reading::Decode && last == time =>
            {
                return;
            }
            // Packets do not show pauses reliably: MP4 stores one as a longer packet before it.
            (Some(StreamKind::Audio), Some(_)) if self.reading == Reading::Decode => {
                let from = track.milliseconds(track.end.unwrap_or(time));
                if let (Some(from), Some(to)) = (from, track.milliseconds(time))
                    && to - from > PAUSE_MS
                {
                    track.pauses.push((from, to));
                }
            }
            _ => {}
        }
        track.frames += 1;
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
                    self.tracks.entry(stream).or_default().unit = (numerator, denominator);
                }
            }
            "media_type" => {
                self.tracks.entry(stream).or_default().kind = match value {
                    "video" => Some(StreamKind::Video),
                    "audio" => Some(StreamKind::Audio),
                    "subtitle" => Some(StreamKind::Subtitle),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    fn finish(self) -> Vec<StreamContent> {
        let content = |track: Track| {
            Some(StreamContent {
                kind: track.kind?,
                frames: track.frames,
                start_ms: track.milliseconds(track.start.unwrap_or(0))?,
                end_ms: track.milliseconds(track.end.unwrap_or(0))?,
                pauses_ms: track.pauses.iter().map(|(from, to)| to - from).sum(),
                pauses: track.pauses,
            })
        };
        self.tracks.into_values().filter_map(content).collect()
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
pub(crate) fn finished_problems(finished: &FileContent, original: &FileContent) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(error) = &finished.first_error {
        problems.push(format!(
            "decoding the finished file gave errors ({}), the first is: {error}",
            finished.errors
        ));
    }
    // A file can begin at any time, so times count from its first picture.
    let bases = (base(finished), base(original));
    problems.extend(video_problems(finished, original, bases));
    problems.extend(audio_problems(finished, original, bases));
    problems
}

fn video_problems(
    finished: &FileContent,
    original: &FileContent,
    bases: (i64, i64),
) -> Vec<String> {
    let mut problems = Vec::new();
    let new = of_kind(finished, StreamKind::Video, bases.0);
    let old = of_kind(original, StreamKind::Video, bases.1);
    if new.len() != old.len() {
        problems.push(format!(
            "the finished file has {} video streams, the original {}",
            new.len(),
            old.len()
        ));
    }
    for (new, old) in new.iter().zip(&old) {
        if (new.end_ms - old.end_ms).abs() > TOLERANCE_MS {
            problems.push(format!(
                "the video ends at {}, in the original at {}",
                seconds(new.end_ms),
                seconds(old.end_ms)
            ));
        }
        if let Some(missing) = missing_pictures(new, old) {
            problems.push(format!(
                "{missing} of the original's {} video frames are missing",
                old.frames
            ));
        }
    }
    problems
}

/// More than are shown in the tolerated time.
fn missing_pictures(new: &StreamContent, old: &StreamContent) -> Option<u64> {
    let missing = old.frames.saturating_sub(new.frames);
    (missing > frames_in_tolerance(old)).then_some(missing)
}

/// Whether the packets of the original are not enough to compare the finished file with it.
pub(crate) fn needs_decoded_original(finished: &FileContent, original: &FileContent) -> bool {
    let videos = |content| of_kind(content, StreamKind::Video, 0);
    let (new, old) = (videos(finished), videos(original));
    new.iter()
        .zip(&old)
        .any(|(new, old)| missing_pictures(new, old).is_some())
        || finished.streams.iter().any(|s| s.pauses_ms > TOLERANCE_MS)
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
        // A track made from one with pauses has them too, unless they were filled. Without them it
        // was made from another track, and its own pauses are a loss.
        let origin_is_clear = old.len() == 1 || new.pauses_ms <= TOLERANCE_MS;
        let complete = old.iter().any(|old| {
            (new.end_ms - old.end_ms).abs() <= TOLERANCE_MS
                && new.start_ms <= old.start_ms + TOLERANCE_MS
                && new.pauses_ms <= old.pauses_ms + TOLERANCE_MS
                && outside(&new.pauses, &old.pauses) <= TOLERANCE_MS
                && longer_pause(&new.pauses, &old.pauses).is_none()
                && (origin_is_clear || outside(&lasting(&old.pauses), &new.pauses) <= TOLERANCE_MS)
        });
        if !complete {
            let compared = |old| times(old) + &different_pause(new, old);
            let old: Vec<String> = old.iter().map(compared).collect();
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

fn lasting(pauses: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let long = |(start, end): &(i64, i64)| end - start > LASTING_PAUSE_MS;
    pauses.iter().copied().filter(long).collect()
}

/// How many milliseconds of `pauses` lie outside `others`. An edge may be off by the tolerance.
fn outside(pauses: &[(i64, i64)], others: &[(i64, i64)]) -> i64 {
    let mut sum = 0;
    for &(start, end) in pauses {
        let first = others.partition_point(|(_, to)| to + TOLERANCE_MS <= start);
        let mut at = start;
        for (from, to) in &others[first..] {
            if from - TOLERANCE_MS >= end {
                break;
            }
            sum += (from - TOLERANCE_MS - at).max(0);
            at = at.max(to + TOLERANCE_MS);
        }
        sum += (end - at).max(0);
    }
    sum
}

/// The first of `pauses` that is longer than all pauses of `others` at its place together. Many short
/// ones close to each other leave nothing outside, but do not make one long pause.
fn longer_pause(pauses: &[(i64, i64)], others: &[(i64, i64)]) -> Option<(i64, i64)> {
    pauses.iter().copied().find(|(start, end)| {
        let first = others.partition_point(|(_, to)| to + TOLERANCE_MS <= *start);
        let near = others[first..].iter();
        let near = near.take_while(|(from, _)| from - TOLERANCE_MS < *end);
        end - start - near.map(|(from, to)| to - from).sum::<i64>() > TOLERANCE_MS
    })
}

/// ` (not the same pause at 45.000 s)`, for the first pause that only one of the tracks has.
fn different_pause(new: &StreamContent, old: &StreamContent) -> String {
    let only = |pauses: &[(i64, i64)], others: &[(i64, i64)]| {
        let mut pauses = pauses.iter().copied();
        pauses.find(|pause| outside(&[*pause], others) > 0)
    };
    only(&new.pauses, &old.pauses)
        .or_else(|| longer_pause(&new.pauses, &old.pauses))
        .or_else(|| only(&lasting(&old.pauses), &new.pauses))
        .map_or_else(String::new, |(start, _)| {
            format!(" (not the same pause at {})", seconds(start))
        })
}

/// `from 0.000 s to 60.020 s with pauses of 2.000 s, the first at 12.000 s`
fn times(track: &StreamContent) -> String {
    let pauses = track.pauses.first().map_or_else(String::new, |(first, _)| {
        let (length, first) = (seconds(track.pauses_ms), seconds(*first));
        format!(" with pauses of {length}, the first at {first}")
    });
    let (start, end) = (seconds(track.start_ms), seconds(track.end_ms));
    format!("from {start} to {end}{pauses}")
}

/// The streams of one kind, with times counted from `base`.
fn of_kind(content: &FileContent, kind: StreamKind, base: i64) -> Vec<StreamContent> {
    let same = content.streams.iter().filter(|stream| stream.kind == kind);
    same.map(|stream| StreamContent {
        start_ms: stream.start_ms - base,
        end_ms: stream.end_ms - base,
        pauses: stream
            .pauses
            .iter()
            .map(|(from, to)| (from - base, to - base))
            .collect(),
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
