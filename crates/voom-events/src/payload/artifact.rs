use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use voom_core::ids::{ArtifactCommitRecordId, ArtifactVerificationId};
use voom_core::{
    ArtifactHandleId, ArtifactLocationId, FileLocationId, FileVersionId, NodeId, StorageRootId,
    UseLeaseId, WorkerId,
};

// --- artifacts -------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactHandleCreatedPayload {
    pub artifact_handle_id: ArtifactHandleId,
    pub privacy_class: String,
    pub durability_class: String,
    pub mutability: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactLocationRecordedPayload {
    pub artifact_location_id: ArtifactLocationId,
    pub artifact_handle_id: ArtifactHandleId,
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactLocationRetiredPayload {
    pub artifact_location_id: ArtifactLocationId,
    pub artifact_handle_id: ArtifactHandleId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactLineageRecordedPayload {
    pub artifact_lineage_id: u64,
    pub parent_artifact_id: ArtifactHandleId,
    pub child_artifact_id: ArtifactHandleId,
    pub operation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactVerificationStartedPayload {
    pub artifact_handle_id: ArtifactHandleId,
    pub artifact_location_id: ArtifactLocationId,
    pub worker_id: WorkerId,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactVerificationSucceededPayload {
    pub verification_id: ArtifactVerificationId,
    pub artifact_handle_id: ArtifactHandleId,
    pub artifact_location_id: ArtifactLocationId,
    pub worker_id: WorkerId,
    pub observed_size_bytes: u64,
    pub observed_checksum: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactVerificationFailedPayload {
    pub verification_id: ArtifactVerificationId,
    pub artifact_handle_id: ArtifactHandleId,
    pub artifact_location_id: ArtifactLocationId,
    pub worker_id: WorkerId,
    pub error_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCommitStartedPayload {
    pub commit_record_id: ArtifactCommitRecordId,
    pub artifact_handle_id: ArtifactHandleId,
    pub source_file_version_id: FileVersionId,
    pub verification_id: ArtifactVerificationId,
    pub target_path: String,
    pub temp_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCommitCompletedPayload {
    pub commit_record_id: ArtifactCommitRecordId,
    pub artifact_handle_id: ArtifactHandleId,
    pub result_file_version_id: FileVersionId,
    pub result_file_location_id: FileLocationId,
    pub target_path: String,
    /// Use-lease ids the commit safety gate evaluated against the affected
    /// scope at prepare time (none blocked, or the commit would not have
    /// completed). Audit trail for #270. `#[serde(default)]` per the
    /// durable-payload evolution contract (ADR 0013): records written before
    /// this field decode to an empty vec.
    #[serde(default)]
    pub gate_evaluated_lease_ids: Vec<UseLeaseId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCommitFailedPreMutationPayload {
    pub artifact_handle_id: ArtifactHandleId,
    pub commit_record_id: Option<ArtifactCommitRecordId>,
    pub target_path: String,
    pub error_code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCommitRecoveryRequiredPayload {
    pub commit_record_id: ArtifactCommitRecordId,
    pub artifact_handle_id: ArtifactHandleId,
    pub target_path: String,
    pub temp_path: String,
    pub recovery_reason: String,
    pub error_code: String,
    pub message: String,
}

/// `artifact.commit_intent_recorded` — a fenced node-local commit intent was
/// recorded against its target storage root (issue #422, ADR 0074). One per
/// `artifact_commit_intents` row entering `state = 'pending'`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCommitIntentRecordedPayload {
    pub commit_record_id: ArtifactCommitRecordId,
    pub artifact_handle_id: ArtifactHandleId,
    pub verification_id: ArtifactVerificationId,
    pub owner_node_id: NodeId,
    pub target_root_id: StorageRootId,
    pub target_provider_relative_locator: String,
    #[serde(with = "time::serde::iso8601")]
    pub started_at: OffsetDateTime,
}

/// `artifact.commit_intent_authorized` — the owner node authorized the
/// pending intent by minting a one-time opaque commit fence. The fence value
/// itself is never carried here; the event attests only that authorization
/// happened, under which owner incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCommitIntentAuthorizedPayload {
    pub commit_record_id: ArtifactCommitRecordId,
    pub artifact_handle_id: ArtifactHandleId,
    pub owner_node_id: NodeId,
    pub incarnation_id: String,
    #[serde(with = "time::serde::iso8601")]
    pub authorized_at: OffsetDateTime,
    /// Use-lease ids the re-run commit safety gate evaluated at
    /// authorization (ADR 0019 semantics). Records written before this
    /// field existed decode to an empty vec.
    #[serde(default)]
    pub gate_evaluated_lease_ids: Vec<UseLeaseId>,
}

/// `artifact.commit_receipt_reported` — a node reported a receipt outcome
/// (`"applying"`, `"applied"`, `"mismatched"`, `"outcome_unknown"`) for a
/// fenced commit intent. Observation fields are optional: the reporter
/// includes only what it actually observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCommitReceiptReportedPayload {
    pub commit_record_id: ArtifactCommitRecordId,
    pub artifact_handle_id: ArtifactHandleId,
    pub kind: String,
    pub reason: Option<String>,
    pub observed_size_bytes: Option<u64>,
    pub observed_checksum: Option<String>,
    #[serde(with = "time::serde::iso8601")]
    pub reported_at: OffsetDateTime,
}

#[cfg(test)]
#[path = "artifact_test.rs"]
mod tests;
