//! The short tag VOOM writes into every file it converts (ADR 0168).
//!
//! Matroska and Ogg hold one entry per value. MP4 has no free-form entries, so there all values
//! stand in its `grouping` text as `VOOM_VERSION=…; VOOM_POLICY=…; VOOM_ENCODER=…;
//! VOOM_RECORD=<number>`. The tag never holds a path or a host name.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const VERSION: &str = "VOOM_VERSION";
const POLICY: &str = "VOOM_POLICY";
const ENCODER: &str = "VOOM_ENCODER";
const RECORD: &str = "VOOM_RECORD";

/// Key of the tag in a dispatch payload, beside the rendered ticket payload.
pub const CONVERSION_TAG_KEY: &str = "conversion_tag";

pub const ENTRY_NAMES: [&str; 4] = [VERSION, POLICY, ENCODER, RECORD];

/// What the control plane knows about a conversion; the worker adds its version and settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversionTag {
    /// Policy name and version; absent for work no policy asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    /// The ID `voom file explain --record` takes.
    pub record: u64,
    /// The source's own `VOOM_ENCODER`, kept until its video is encoded again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_encoder: Option<String>,
}

impl ConversionTag {
    /// The entries to write. `encoder` describes the video of the new file.
    #[must_use]
    pub fn entries(&self, version: &str, encoder: Option<&str>) -> Vec<(&'static str, String)> {
        let mut entries = vec![(VERSION, version.to_owned())];
        if let Some(policy) = &self.policy {
            entries.push((POLICY, policy.clone()));
        }
        if let Some(encoder) = encoder {
            entries.push((ENCODER, encoder.to_owned()));
        }
        entries.push((RECORD, self.record.to_string()));
        entries
    }
}

/// The entries as MP4 `grouping` text, after any text that is not from VOOM.
#[must_use]
pub fn grouping_with_entries(source: Option<&str>, entries: &[(&'static str, String)]) -> String {
    let block = entries
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    match source.map(grouping_without_entries) {
        Some(other) if !other.is_empty() => format!("{other}; {block}"),
        _ => block,
    }
}

/// `grouping` text without the entries of an earlier conversion.
#[must_use]
pub fn grouping_without_entries(grouping: &str) -> String {
    let Some((before, _, after)) = split_block(grouping) else {
        return grouping.to_owned();
    };
    let before = before.trim_end_matches([' ', ';']);
    let after = after.trim_start_matches([' ', ';']);
    if before.is_empty() || after.is_empty() {
        format!("{before}{after}")
    } else {
        format!("{before}; {after}")
    }
}

/// The `VOOM_ENCODER` value among a file's container tags, as `ffprobe` lists them.
#[must_use]
pub fn encoder_from_tags(tags: &Map<String, Value>) -> Option<String> {
    if let Some(encoder) = container_tag(tags, ENCODER) {
        return Some(encoder.to_owned());
    }
    let (_, block, _) = split_block(container_tag(tags, "grouping")?)?;
    let (_, value) = block.split_once("; VOOM_ENCODER=")?;
    let (encoder, _) = value.rsplit_once("; VOOM_RECORD=")?;
    Some(encoder.to_owned())
}

/// Matroska tag names are upper case, but `ffprobe` shows a few of them in lower case.
#[must_use]
pub fn container_tag<'a>(tags: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    tags.iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| value.as_str())
}

/// Text before, within and after the VOOM entries.
fn split_block(grouping: &str) -> Option<(&str, &str, &str)> {
    let start = grouping.find("VOOM_VERSION=")?;
    let record = start + grouping[start..].find("VOOM_RECORD=")? + "VOOM_RECORD=".len();
    let digits = grouping[record..]
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(grouping.len() - record);
    let end = record + digits;
    Some((&grouping[..start], &grouping[start..end], &grouping[end..]))
}

#[cfg(test)]
#[path = "conversion_tag_test.rs"]
mod tests;
