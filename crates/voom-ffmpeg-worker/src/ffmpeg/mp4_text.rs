//! Matroska cannot hold the text subtitles of MP4 (`mov_text`), so they become SRT.

use serde_json::Value;

/// The places of the `mov_text` tracks among the subtitles of a file.
pub(super) fn ordinals(probe: &Value) -> Vec<usize> {
    probe
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|stream| stream["codec_type"] == "subtitle")
        .enumerate()
        .filter(|(_, stream)| stream["codec_name"] == "mov_text")
        .map(|(ordinal, _)| ordinal)
        .collect()
}

/// Must follow the general subtitle options, which these override per track. The output must have
/// all subtitles in the order of the source.
pub(super) fn codec_args(ordinals: &[usize], container: &str) -> Vec<String> {
    if container != "mkv" {
        return Vec::new();
    }
    ordinals
        .iter()
        .flat_map(|ordinal| [format!("-c:s:{ordinal}"), "srt".to_owned()])
        .collect()
}
