//! The conversion tag as `ffmpeg` arguments (ADR 0168).

use serde_json::Value;
use std::ffi::OsString;
use voom_worker_protocol::ConversionTag;
use voom_worker_protocol::conversion_tag::{
    ENTRY_NAMES, container_tag, encoder_from_tags, grouping_with_entries, grouping_without_entries,
};

/// The container tags of a source that decide what is written to the new file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTags {
    grouping: Option<String>,
    encoder: Option<String>,
}

impl SourceTags {
    pub const NONE: Self = Self {
        grouping: None,
        encoder: None,
    };

    pub(super) fn from_probe(probe: &Value) -> Self {
        let Some(tags) = probe.pointer("/format/tags").and_then(Value::as_object) else {
            return Self::NONE;
        };
        Self {
            grouping: container_tag(tags, "grouping").map(str::to_owned),
            encoder: encoder_from_tags(tags),
        }
    }
}

/// How the video of the new file came about.
pub(super) enum VideoOrigin<'a> {
    Encoded(&'a [OsString]),
    Copied,
    NoVideo,
}

/// Global `-metadata` arguments. They must follow `-map_metadata`, and they name every entry, so
/// that none of an earlier conversion stays.
pub(super) fn tag_args(
    tag: Option<&ConversionTag>,
    source: &SourceTags,
    video: &VideoOrigin<'_>,
    container: &str,
) -> Vec<String> {
    let Some(tag) = tag else {
        return Vec::new();
    };
    let encoder = match video {
        VideoOrigin::Encoded(args) => Some(encoder_text(args)),
        VideoOrigin::Copied => source.encoder.clone(),
        VideoOrigin::NoVideo => None,
    };
    let entries = tag.entries(env!("CARGO_PKG_VERSION"), encoder.as_deref());
    let mut metadata = Vec::new();
    if container == "mp4" {
        // `use_metadata_tags` would allow free names, but it drops cover art.
        let grouping = grouping_with_entries(source.grouping.as_deref(), &entries);
        metadata.push(format!("grouping={grouping}"));
    } else {
        for name in ENTRY_NAMES {
            let value = entries
                .iter()
                .find(|(entry, _)| *entry == name)
                .map_or("", |(_, value)| value);
            metadata.push(format!("{name}={value}"));
        }
        if let Some(grouping) = &source.grouping {
            let own = grouping_without_entries(grouping);
            if own != *grouping {
                metadata.push(format!("grouping={own}"));
            }
        }
    }
    metadata
        .into_iter()
        .flat_map(|value| ["-metadata".to_owned(), value])
        .collect()
}

/// `-c:v libx265 -crf 20 -preset slow` as `libx265 crf=20 preset=slow`.
fn encoder_text(args: &[OsString]) -> String {
    args.chunks(2)
        .map(|pair| {
            let option = pair[0].to_string_lossy();
            let value = pair.get(1).map(|value| value.to_string_lossy());
            let value = value.as_deref().unwrap_or_default();
            match option.trim_start_matches('-').trim_end_matches(":v") {
                "c" => value.to_owned(),
                name => format!("{name}={value}"),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
#[path = "tag_test.rs"]
mod tests;
