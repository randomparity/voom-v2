//! What the control plane and a node agent say to each other to replace originals (ADR 0184)
//! and to delete held ones (ADR 0185).

use serde::{Deserialize, Serialize};
use voom_core::ids::OriginalSwapId;
use voom_core::{NodeId, NodeIncarnationId, ProviderRelativeLocator, StorageRootId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginalSwapAction {
    /// Move the original away and put the converted file in its place.
    Replace,
    /// Put the original back.
    Undo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwappedFile {
    pub size_bytes: u64,
    pub content_hash: String,
}

/// One file to replace or to put back. Every address but `converted_locator` is in
/// `storage_root_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalSwapTask {
    pub swap_id: OriginalSwapId,
    /// Goes up with every request of the user, so that an agent tries again.
    pub epoch: u64,
    pub action: OriginalSwapAction,
    pub storage_root_id: StorageRootId,
    pub original: SwappedFile,
    pub original_locator: ProviderRelativeLocator,
    /// Where the original is held.
    pub held_locator: ProviderRelativeLocator,
    pub converted: SwappedFile,
    pub converted_root_id: StorageRootId,
    /// Where the converted file was before the replacement.
    pub converted_locator: ProviderRelativeLocator,
    /// Where the converted file belongs after the replacement.
    pub title_locator: ProviderRelativeLocator,
    /// Where the converted file is held after the original was put back.
    pub undone_locator: ProviderRelativeLocator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalSwapsOpenRequest {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
    /// The storage roots of the node that can be read now.
    pub storage: Vec<StorageSpaceReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageSpaceReport {
    pub storage_root_id: StorageRootId,
    pub total_bytes: u64,
    /// What the agent can still write.
    pub free_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalSwapsOpenOutcome {
    pub swaps: Vec<OriginalSwapTask>,
    /// To be done after `swaps`.
    pub deletion: Option<HeldFileDeletion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocatedFile {
    pub locator: ProviderRelativeLocator,
    pub file: SwappedFile,
}

/// Delete `held`, but only while `kept` is there with all its bytes. Both are in
/// `storage_root_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldFileDeletion {
    pub swap_id: OriginalSwapId,
    pub epoch: u64,
    pub storage_root_id: StorageRootId,
    pub held: LocatedFile,
    pub kept: LocatedFile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginalSwapResult {
    /// The files are where the task wants them.
    Done,
    /// The files are where they were before the task, for this reason.
    Unchanged(String),
    /// The files are neither here nor there, for this reason. None was lost.
    Stuck(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalSwapReport {
    pub node_id: NodeId,
    pub incarnation_id: NodeIncarnationId,
    pub epoch: u64,
    pub result: OriginalSwapResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalSwapReportOutcome {
    pub swap_id: OriginalSwapId,
}
