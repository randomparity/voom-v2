//! What Matroska states in another way than MP4: it cannot hold the text subtitles of MP4
//! (`mov_text`), so they become SRT, and `FFmpeg` reads the track title of MP4 as `name`, but writes
//! only `title` as one.

use serde_json::Value;

use super::audio_probe::stream_tag;
use super::probe::is_primary_video;

/// A track of a source that a copy must state in another way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Track {
    /// Its kind and its place among the tracks of that kind, such as `a:1`.
    specifier: String,
    is_text: bool,
    name: Option<String>,
}

/// The tracks of the output of a video step, which keeps only the first video track.
pub(super) fn tracks_with_one_video(probe: &Value) -> Vec<Mp4Track> {
    let mut found = tracks(probe);
    found.retain(|track| !track.specifier.starts_with('v') || track.specifier == "v:0");
    found
}

pub(super) fn tracks(probe: &Value) -> Vec<Mp4Track> {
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
        let track = Mp4Track {
            specifier: format!("{kind}:{ordinal}"),
            is_text: stream["codec_name"] == "mov_text",
            name: name(stream).map(str::to_owned),
        };
        *ordinal += 1;
        if track.is_text || track.name.is_some() {
            found.push(track);
        }
    }
    found
}

fn name(stream: &Value) -> Option<&str> {
    let name = stream["tags"]["name"]
        .as_str()
        .filter(|name| !name.is_empty())?;
    stream_tag(stream, "title").is_none().then_some(name)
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
    if stream["codec_name"] == "mov_text" {
        expected["codec_name"] = "subrip".into();
    }
    if let Some(name) = name(stream) {
        expected["tags"]["title"] = name.into();
    }
    expected
}

/// Must follow the general codec and metadata options, which these override per track. The output
/// must have all tracks of each kind in the order of the source, before any added ones.
pub(super) fn track_args(tracks: &[Mp4Track], container: &str) -> Vec<String> {
    let mut args = Vec::new();
    for Mp4Track {
        specifier,
        is_text,
        name,
    } in tracks
    {
        if *is_text && container == "mkv" {
            args.extend([format!("-c:{specifier}"), "srt".to_owned()]);
        }
        if let Some(name) = name {
            args.extend([format!("-metadata:s:{specifier}"), format!("title={name}")]);
        }
    }
    args
}

#[cfg(test)]
#[path = "mp4_text_test.rs"]
mod tests;
