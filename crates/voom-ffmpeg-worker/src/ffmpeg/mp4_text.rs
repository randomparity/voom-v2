//! Matroska cannot hold the text subtitles of MP4 (`mov_text`), so they become SRT.

use serde_json::Value;

/// A `mov_text` track of a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4TextTrack {
    /// Its place among the subtitles.
    ordinal: usize,
    /// `FFmpeg` reads the track title of MP4 as `name`, but writes only `title` as one.
    name: Option<String>,
}

pub(super) fn tracks(probe: &Value) -> Vec<Mp4TextTrack> {
    probe
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|stream| stream["codec_type"] == "subtitle")
        .enumerate()
        .filter(|(_, stream)| stream["codec_name"] == "mov_text")
        .map(|(ordinal, stream)| Mp4TextTrack {
            ordinal,
            name: name(stream).map(str::to_owned),
        })
        .collect()
}

fn name(stream: &Value) -> Option<&str> {
    let tags = &stream["tags"];
    let name = tags["name"].as_str().filter(|name| !name.is_empty())?;
    tags["title"].is_null().then_some(name)
}

/// The facts of a source stream as they must be in Matroska.
pub(super) fn in_matroska(stream: &Value) -> Value {
    let mut expected = stream.clone();
    if stream["codec_name"] == "mov_text" {
        expected["codec_name"] = "subrip".into();
        if let Some(name) = name(stream) {
            expected["tags"]["title"] = name.into();
        }
    }
    expected
}

/// Must follow the general subtitle and metadata options, which these override per track. The
/// output must have all subtitles in the order of the source.
pub(super) fn track_args(tracks: &[Mp4TextTrack], container: &str) -> Vec<String> {
    let mut args = Vec::new();
    for Mp4TextTrack { ordinal, name } in tracks {
        if container == "mkv" {
            args.extend([format!("-c:s:{ordinal}"), "srt".to_owned()]);
        }
        if let Some(name) = name {
            args.extend([format!("-metadata:s:s:{ordinal}"), format!("title={name}")]);
        }
    }
    args
}

#[cfg(test)]
#[path = "mp4_text_test.rs"]
mod tests;
