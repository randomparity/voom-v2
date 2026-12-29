//! What Matroska states in another way than the source. It cannot hold the text subtitles of MP4
//! (`mov_text`), so they become SRT, nor the uncompressed sound of Blu-ray and DVD, which becomes
//! FLAC: that keeps every sample and, unlike PCM in Matroska, the places of the speakers. `FFmpeg`
//! reads the track title of MP4 as `name`, but writes only `title` as one.
//!
//! `FFmpeg` cannot write the teletext of broadcasts to Matroska at all.

use serde_json::Value;

use super::FfmpegError;
use super::audio_probe::stream_tag;
use super::probe::is_primary_video;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InMatroska {
    Same,
    As {
        codec: &'static str,
        encoder: &'static str,
    },
    Never,
}

/// A track of a source that a copy must state in another way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestatedTrack {
    /// Its kind and its place among the tracks of that kind, such as `a:1`.
    specifier: String,
    codec: InMatroska,
    name: Option<String>,
}

/// Covers are left out: the steps write them in their own way.
pub(super) fn tracks(probe: &Value) -> Vec<RestatedTrack> {
    let mut found = Vec::new();
    let (mut videos, mut audios, mut subtitles) = (0, 0, 0);
    for stream in probe
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (kind, ordinal) = match stream["codec_type"].as_str() {
            Some("video") if is_primary_video(stream) => ('v', &mut videos),
            Some("audio") => ('a', &mut audios),
            Some("subtitle") => ('s', &mut subtitles),
            _ => continue,
        };
        let track = RestatedTrack {
            specifier: format!("{kind}:{ordinal}"),
            codec: codec(stream),
            name: name(stream).map(str::to_owned),
        };
        *ordinal += 1;
        if track.codec != InMatroska::Same || track.name.is_some() {
            found.push(track);
        }
    }
    found
}

fn codec(stream: &Value) -> InMatroska {
    let (codec, encoder) = match stream["codec_name"].as_str() {
        Some("mov_text") => ("subrip", "srt"),
        Some("pcm_bluray" | "pcm_dvd") => ("flac", "flac"),
        Some("dvb_teletext") => return InMatroska::Never,
        _ => return InMatroska::Same,
    };
    InMatroska::As { codec, encoder }
}

fn name(stream: &Value) -> Option<&str> {
    let name = stream["tags"]["name"]
        .as_str()
        .filter(|name| !name.is_empty())?;
    let is_track = stream["codec_type"] != "attachment";
    (is_track && stream_tag(stream, "title").is_none()).then_some(name)
}

/// The title of a stream, which is its name in MP4.
pub(super) fn title(stream: &Value) -> Option<String> {
    name(stream)
        .map(str::to_owned)
        .or_else(|| stream_tag(stream, "title"))
}

/// The facts of a source stream as they must be in Matroska.
pub(super) fn in_matroska(stream: &Value) -> Value {
    let mut expected = stream.clone();
    if let InMatroska::As { codec, .. } = codec(stream) {
        expected["codec_name"] = codec.into();
    }
    if let Some(name) = name(stream) {
        expected["tags"]["title"] = name.into();
    }
    expected
}

/// Must follow the general codec and metadata options, which these override per track. The output
/// must have all tracks of each kind in the order of the source, before any added ones.
///
/// # Errors
/// [`FfmpegError::UnsupportedInput`] when `FFmpeg` cannot write a track to Matroska.
pub(super) fn track_args(
    tracks: &[RestatedTrack],
    container: &str,
) -> Result<Vec<String>, FfmpegError> {
    let mut args = Vec::new();
    for RestatedTrack {
        specifier,
        codec,
        name,
    } in tracks
    {
        match codec {
            InMatroska::As { encoder, .. } if container == "mkv" => {
                args.extend([format!("-c:{specifier}"), (*encoder).to_owned()]);
            }
            InMatroska::Never if container == "mkv" => {
                return Err(FfmpegError::UnsupportedInput(format!(
                    "track {specifier} is teletext, which FFmpeg cannot write to Matroska; a \
                     policy phase with `container mkv` before this one turns it into SRT"
                )));
            }
            _ => {}
        }
        if let Some(name) = name {
            args.extend([format!("-metadata:s:{specifier}"), format!("title={name}")]);
        }
    }
    Ok(args)
}

#[cfg(test)]
#[path = "restated_test.rs"]
mod tests;
