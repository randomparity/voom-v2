//! Converts Matroska `S_TEXT/WEBVTT` subtitle tracks to SRT.
//!
//! `FFmpeg` has no codec for these tracks: it cannot copy or decode them, and a forced
//! decoder exits cleanly with an empty track. `ffprobe` still reads every cue, so the cues
//! are written to a `WebVTT` file that the main command takes as an extra input.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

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
        let probe = probe_json_with(config, input, &["-show_streams", "-show_data"]).await?;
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
        for (ordinal, stream) in streams.iter().filter(|s| is_subtitle(s)).enumerate() {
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
        )
        .await?;
        let path = self.directory.path().join(format!("{ordinal}.vtt"));
        tokio::fs::write(&path, webvtt_document(&packets)?)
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
                .args(["-f", "webvtt", "-i"])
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
            command.arg(format!("-c:s:{ordinal}")).arg("subrip");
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

/// Rebuilds a `WebVTT` file from `ffprobe` packets. Cue names and settings are left out
/// because SRT cannot hold them.
fn webvtt_document(probe: &Value) -> Result<Vec<u8>, FfmpegError> {
    let packets = probe
        .get("packets")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("missing cue packets"))?;
    let mut document = b"WEBVTT\n\n".to_vec();
    for packet in packets {
        let start = packet_time(packet, "pts_time")?;
        let end = start + packet_time(packet, "duration_time")?;
        let dump = packet
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("cue has no text"))?;
        let mut timing = String::new();
        let _ = writeln!(timing, "{} --> {}", timestamp(start), timestamp(end));
        document.extend_from_slice(timing.as_bytes());
        // A blank line would end the cue early.
        for line in parse_hex_dump(dump)?
            .split(|byte| matches!(byte, b'\n' | b'\r'))
            .filter(|line| !line.is_empty())
        {
            document.extend_from_slice(line);
            document.push(b'\n');
        }
        document.push(b'\n');
    }
    Ok(document)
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
        "{:02}:{:02}:{:02}.{:03}",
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
