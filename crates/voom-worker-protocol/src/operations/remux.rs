use serde::{Deserialize, Serialize};

use super::probe_file::ObservedFileFacts;
use crate::conversion_tag::ConversionTag;

pub use voom_core::{REMUX_CONTAINER_MKV, RemuxTrackGroup, is_supported_remux_container};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemuxExpectedFacts {
    pub size_bytes: u64,
    pub content_hash: String,
    pub modified_at: Option<String>,
    pub local_file_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemuxInput {
    pub path: String,
    pub expected: RemuxExpectedFacts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemuxOutput {
    pub staging_root: String,
    pub path: String,
    pub container: String,
    pub overwrite: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemuxStreamRef {
    pub snapshot_stream_id: String,
    pub provider_stream_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemuxSelection {
    pub keep_streams: Vec<RemuxStreamRef>,
    pub default_streams: Vec<RemuxStreamRef>,
    pub clear_default_streams: Vec<RemuxStreamRef>,
    pub track_order: Vec<RemuxTrackGroup>,
    /// Streams pinned to the front of the track order, ahead of the
    /// `track_order` group order. Additive since ADR 0023 (#277); absent in
    /// older payloads and defaults empty.
    #[serde(default)]
    pub head_streams: Vec<RemuxStreamRef>,
    /// Move one retained audio stream to the first audio slot, preserving
    /// non-audio positions. Cannot be combined with global heads (ADR 0111).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_head_stream: Option<RemuxStreamRef>,
    /// Streams to mark with the forced flag (`--forced-display-flag id:1`).
    /// Additive since ADR 0023 (#277); defaults empty.
    #[serde(default)]
    pub forced_streams: Vec<RemuxStreamRef>,
    /// Streams to clear the forced flag on (`--forced-display-flag id:0`),
    /// mirroring `clear_default_streams`. Additive since ADR 0023 (#277).
    #[serde(default)]
    pub clear_forced_streams: Vec<RemuxStreamRef>,
    /// The kind of each source stream, in the order of the provider indexes. The worker refuses a
    /// source of which its tool lists other tracks (ADR 0111, #1371). Empty in older payloads, which
    /// are not checked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_streams: Vec<RemuxTrackGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemuxRequest {
    pub input: RemuxInput,
    pub output: RemuxOutput,
    pub selection: RemuxSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<ConversionTag>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemuxStatus {
    Remuxed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemuxResult {
    pub status: RemuxStatus,
    pub provider: String,
    pub provider_version: String,
    pub input_pre: ObservedFileFacts,
    pub input_post: ObservedFileFacts,
    pub output: ObservedFileFacts,
    pub output_container: String,
    pub kept_snapshot_stream_ids: Vec<String>,
    pub default_snapshot_stream_ids: Vec<String>,
}

#[cfg(test)]
#[path = "remux_test.rs"]
mod tests;
