//! Converts Matroska `S_TEXT/WEBVTT` subtitle tracks to SRT.
//!
//! `FFmpeg` has no codec for these tracks: it cannot copy or decode them, and a forced
//! decoder exits cleanly with an empty track. `ffprobe` still reads every cue, so the worker
//! writes them to an SRT file that the main command copies from an extra input. The text does
//! not pass through `FFmpeg`'s `WebVTT` decoder, which changes braces, backslashes and some
//! character references.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use voom_worker_protocol::ToolRunPurpose;

use super::audio_probe::stream_tag;
use super::probe::probe_json_with;
use super::{FfmpegConfig, FfmpegError};

fn invalid(message: impl std::fmt::Display) -> FfmpegError {
    FfmpegError::UnsupportedInput(format!("WebVTT subtitle: {message}"))
}

fn is_subtitle(stream: &Value) -> bool {
    stream.get("codec_type").and_then(Value::as_str) == Some("subtitle")
}

/// True when a subtitle track has a codec `ffprobe` cannot name.
pub(super) fn has_unnamed_subtitles(probe: &Value) -> bool {
    probe
        .get("streams")
        .and_then(Value::as_array)
        .is_some_and(|streams| {
            streams.iter().any(|stream| {
                is_subtitle(stream)
                    && matches!(
                        stream.get("codec_name").and_then(Value::as_str),
                        None | Some("none" | "unknown")
                    )
            })
        })
}

struct Track {
    path: PathBuf,
    language: Option<String>,
    title: Option<String>,
    disposition: String,
}

pub(super) struct PreparedSubtitles {
    directory: tempfile::TempDir,
    input_offset: String,
    /// One entry per source subtitle track, in order; `None` is copied unchanged.
    tracks: Vec<Option<Track>>,
}

impl PreparedSubtitles {
    /// Writes each `WebVTT` track of `input` to a private folder under `staging`. Tracks
    /// with another unnamed codec are left for `FFmpeg` to refuse.
    pub(super) async fn prepare(
        config: &FfmpegConfig,
        input: &Path,
        staging: &Path,
    ) -> Result<Self, FfmpegError> {
        let sections = ["-select_streams", "s", "-show_streams", "-show_data"];
        let probe = probe_json_with(config, input, &sections, ToolRunPurpose::Probe).await?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("voom-webvtt-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let mut prepared = Self {
            directory: builder.tempdir_in(staging).map_err(invalid)?,
            input_offset: input_offset(&probe)?,
            tracks: Vec::new(),
        };
        let streams = probe
            .get("streams")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("missing stream inventory"))?;
        for (ordinal, stream) in streams.iter().enumerate() {
            let track = if is_webvtt(stream)? {
                Some(prepared.write_track(config, input, ordinal, stream).await?)
            } else {
                None
            };
            prepared.tracks.push(track);
        }
        Ok(prepared)
    }

    async fn write_track(
        &self,
        config: &FfmpegConfig,
        input: &Path,
        ordinal: usize,
        stream: &Value,
    ) -> Result<Track, FfmpegError> {
        let index = stream
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("missing stream index"))?;
        let packets = probe_json_with(
            config,
            input,
            &[
                "-select_streams",
                &index.to_string(),
                "-show_packets",
                "-show_data",
            ],
            ToolRunPurpose::ExtractSubtitles,
        )
        .await?;
        let path = self.directory.path().join(format!("{ordinal}.srt"));
        tokio::fs::write(&path, srt_document(&packets)?)
            .await
            .map_err(invalid)?;
        Ok(Track {
            path,
            language: stream_tag(stream, "language"),
            title: stream_tag(stream, "title"),
            disposition: disposition(stream),
        })
    }

    /// Adds the extra inputs, numbered from 1 after the source.
    pub(super) fn append_inputs(&self, command: &mut Command) {
        for track in self.tracks.iter().flatten() {
            // FFmpeg moves the source's first timestamp to zero, so the cues move with it.
            command
                .arg("-itsoffset")
                .arg(&self.input_offset)
                .args(["-f", "srt", "-i"])
                .arg(&track.path);
        }
    }

    /// Maps every subtitle track in source order.
    pub(super) fn append_maps(&self, command: &mut Command) {
        let mut input = 0;
        for (ordinal, track) in self.tracks.iter().enumerate() {
            let map = if track.is_some() {
                input += 1;
                format!("{input}:0")
            } else {
                format!("0:s:{ordinal}")
            };
            command.arg("-map").arg(map);
        }
    }

    /// Must follow the general subtitle options, which these override per track.
    pub(super) fn append_options(&self, command: &mut Command) {
        for (ordinal, track) in self.tracks.iter().enumerate() {
            let Some(track) = track else { continue };
            for (name, value) in [("language", &track.language), ("title", &track.title)] {
                if let Some(value) = value {
                    command
                        .arg(format!("-metadata:s:s:{ordinal}"))
                        .arg(format!("{name}={value}"));
                }
            }
            command
                .arg(format!("-disposition:s:{ordinal}"))
                .arg(&track.disposition);
        }
    }

    pub(super) fn close(self) -> Result<(), FfmpegError> {
        self.directory.close().map_err(invalid)
    }
}

fn input_offset(probe: &Value) -> Result<String, FfmpegError> {
    let start = match probe.pointer("/format/start_time").and_then(Value::as_str) {
        None => 0.0,
        Some(value) => value
            .parse::<f64>()
            .map_err(|_| invalid(format!("invalid source start time `{value}`")))?,
    };
    Ok(format!("{:.6}", -start))
}

/// Matroska keeps the `WebVTT` header, which starts with `WEBVTT`, as the track's private data.
fn is_webvtt(stream: &Value) -> Result<bool, FfmpegError> {
    if stream
        .get("codec_name")
        .is_some_and(|name| !matches!(name.as_str(), Some("none" | "unknown")))
    {
        return Ok(false);
    }
    let Some(dump) = stream.get("extradata").and_then(Value::as_str) else {
        return Ok(false);
    };
    let header = parse_hex_dump(dump)?;
    let header = header.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&header);
    Ok(header.starts_with(b"WEBVTT"))
}

fn disposition(stream: &Value) -> String {
    let flags: Vec<&str> = stream
        .get("disposition")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, value)| value.as_u64() == Some(1))
        .map(|(name, _)| name.as_str())
        .collect();
    if flags.is_empty() {
        "0".to_owned()
    } else {
        flags.join("+")
    }
}

/// Builds an SRT file from `ffprobe` packets. Cue names and settings are left out because
/// SRT cannot hold them.
fn srt_document(probe: &Value) -> Result<String, FfmpegError> {
    let packets = probe
        .get("packets")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("missing cue packets"))?;
    // `ffprobe` leaves out a zero duration, and such a cue is never shown.
    let visible: Vec<&Value> = packets
        .iter()
        .filter(|packet| packet.get("duration_time").is_some())
        .collect();
    if visible.is_empty() && !packets.is_empty() {
        return Err(invalid("no cue has a duration"));
    }
    let mut document = String::new();
    let mut number = 0;
    for packet in visible {
        let start = packet_time(packet, "pts_time")?;
        let end = start + packet_time(packet, "duration_time")?;
        let dump = packet
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("cue has no text"))?;
        let text = srt_text(&String::from_utf8_lossy(&parse_hex_dump(dump)?));
        if text.is_empty() {
            continue;
        }
        number += 1;
        let (start, end) = (timestamp(start), timestamp(end));
        let _ = write!(document, "{number}\n{start} --> {end}\n{text}\n\n");
    }
    Ok(document)
}

/// Cue text for SRT: italic, bold and underline tags stay, other `WebVTT` tags go, and
/// character references become characters. Blank lines go because they would end the cue,
/// and NUL characters because `FFmpeg` stops reading an SRT file at one.
fn srt_text(cue: &str) -> String {
    let cue = cue.replace('\0', "");
    let mut text = String::with_capacity(cue.len());
    let mut rest = cue.as_str();
    while let Some(at) = rest.find(['<', '&']) {
        let (before, special) = rest.split_at(at);
        text.push_str(before);
        let parsed = if special.starts_with('<') {
            tag(special)
        } else {
            character_reference(special)
        };
        let (replacement, length) = parsed.unwrap_or_else(|| (special[..1].to_owned(), 1));
        text.push_str(&replacement);
        rest = &special[length..];
    }
    text.push_str(rest);
    text.split(['\n', '\r'])
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            // `FFmpeg` would read such a line as the timing of a new cue. The invisible
            // word joiner prevents that.
            if line
                .trim_start()
                .starts_with(|c: char| c.is_ascii_digit() || "+-".contains(c))
            {
                line.replace("-->", "--\u{2060}>")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The SRT form of the tag that starts `text`, and the tag's length. `None` when `<` starts
/// no `WebVTT` tag, as in `5<6 and 7>3`.
fn tag(text: &str) -> Option<(String, usize)> {
    let end = 1 + text[1..].find(['<', '>'])?;
    if !text[end..].starts_with('>') {
        return None;
    }
    let body = &text[1..end];
    let (name, annotation) = body.split_once([' ', '\t', '\n']).unwrap_or((body, ""));
    let name = name.split('.').next().unwrap_or(name);
    let replacement = match name.strip_prefix('/').unwrap_or(name) {
        "i" | "b" | "u" if annotation.trim().is_empty() => format!("<{name}>"),
        "c" | "ruby" | "rt" if annotation.trim().is_empty() => String::new(),
        "v" | "lang" => String::new(),
        _ if is_timestamp(body) => String::new(),
        _ => return None,
    };
    Some((replacement, end + 1))
}

/// Whether a tag body is a time inside the cue, as in `<00:01.000>`.
fn is_timestamp(body: &str) -> bool {
    body.contains(':')
        && body.contains('.')
        && body.chars().all(|c| c.is_ascii_digit() || ":.".contains(c))
}

/// The character that the reference at the start of `text` stands for, and the reference's
/// length. `None` leaves an unknown reference as it is.
fn character_reference(text: &str) -> Option<(String, usize)> {
    let end = 1 + text[1..].find([';', '&'])?;
    if !text[end..].starts_with(';') {
        return None;
    }
    let name = &text[1..end];
    let character = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "lrm" => '\u{200e}',
        "rlm" => '\u{200f}',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => number.parse(),
            };
            char::from_u32(code.ok()?).filter(|c| !c.is_control())?
        }
    };
    Some((character.to_string(), end + 1))
}

fn packet_time(packet: &Value, field: &str) -> Result<Duration, FfmpegError> {
    packet
        .get(field)
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<f64>().ok())
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .ok_or_else(|| invalid(format!("cue has no usable {field}")))
}

fn timestamp(time: Duration) -> String {
    let millis = (time.as_micros() + 500) / 1000;
    format!(
        "{:02}:{:02}:{:02},{:03}",
        millis / 3_600_000,
        millis / 60_000 % 60,
        millis / 1000 % 60,
        millis % 1000
    )
}

/// Reads `ffprobe -show_data` output: per line an offset, a colon and a space, then up to
/// 16 bytes as hex in a 40-column field, then the same bytes as text.
fn parse_hex_dump(dump: &str) -> Result<Vec<u8>, FfmpegError> {
    let malformed = || invalid("unreadable ffprobe data dump");
    let mut bytes = Vec::new();
    for line in dump.lines().filter(|line| !line.is_empty()) {
        let (_, rest) = line.split_once(": ").ok_or_else(malformed)?;
        let digits: Vec<u8> = rest.bytes().take(40).filter(|byte| *byte != b' ').collect();
        for pair in digits.chunks(2) {
            let pair = std::str::from_utf8(pair).map_err(|_| malformed())?;
            if pair.len() != 2 {
                return Err(malformed());
            }
            bytes.push(u8::from_str_radix(pair, 16).map_err(|_| malformed())?);
        }
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "webvtt_test.rs"]
mod tests;
