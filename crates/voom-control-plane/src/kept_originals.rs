//! Remembers video steps that ended with the original kept, and lets later plans skip them
//! (ADR 0174).

use serde_json::Value;
use time::OffsetDateTime;
use voom_core::{FileVersionId, JobId, TicketId, VoomError};
use voom_plan::{KeptOriginalVideo, kept_video_settings};
use voom_policy::CompiledOperation;
use voom_store::StoreTx;
use voom_store::repo::execution::kept_originals::KeptOriginalRecord;
use voom_worker_protocol::{OriginalKeptReason, TranscodeVideoResult};

use crate::ControlPlane;
use crate::cases::policy::plans::StoredPlanningInput;
use crate::workflow::plan::policy_bridge::policy_plan_node_id;

/// Whether a worker reports that a video step kept the original.
pub(crate) fn is_original_kept(result: &Value) -> bool {
    result.get("status").and_then(Value::as_str) == Some("original_kept")
}

/// The step that kept its original.
pub(crate) struct KeptStep<'a> {
    pub(crate) job: JobId,
    pub(crate) node: &'a str,
    pub(crate) ticket: TicketId,
    pub(crate) file_version: FileVersionId,
}

impl ControlPlane {
    /// What was kept of these files, as the planner needs it; with `job` only by that job.
    pub(crate) async fn kept_originals_for_planning(
        &self,
        versions: &[FileVersionId],
        job: Option<JobId>,
    ) -> Result<Vec<KeptOriginalVideo>, VoomError> {
        let mut kept = Vec::new();
        // A job never puts an original back itself.
        if job.is_none() {
            for swap in self.original_swaps().list_undone(versions).await? {
                kept.push(KeptOriginalVideo {
                    file_version_id: swap.original_version_id,
                    settings: None,
                    reason: format!("the original was put back on {}", swap.changed_at.date()),
                });
            }
        }
        if job.is_none() {
            for rejected in self.quality_checks().list_rejected(versions).await? {
                kept.push(KeptOriginalVideo {
                    file_version_id: rejected.original_version_id,
                    settings: None,
                    reason: format!(
                        "the converted file was rejected on {}",
                        rejected.decided_at.date()
                    ),
                });
            }
        }
        let steps = self
            .kept_originals()
            .list_for_file_versions(versions, job)
            .await?
            .into_iter()
            .map(|record| {
                let kept: OriginalKeptReason = serde_json::from_value(record.kept)
                    .map_err(|error| VoomError::database_context("kept_originals reason", error))?;
                Ok(KeptOriginalVideo {
                    file_version_id: record.file_version_id,
                    settings: Some(record.settings),
                    reason: format!("original kept on {}: {kept}", record.created_at.date()),
                })
            });
        for step in steps {
            kept.push(step?);
        }
        Ok(kept)
    }

    pub(crate) async fn kept_originals_of_input(
        &self,
        input: &StoredPlanningInput,
    ) -> Result<Vec<KeptOriginalVideo>, VoomError> {
        self.kept_originals_for_planning(&input.active_versions(), None)
            .await
    }

    /// Remember a kept original for the settings that the policy stated for this step.
    pub(crate) async fn remember_kept_original_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        step: &KeptStep<'_>,
        result: &Value,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let result: TranscodeVideoResult = serde_json::from_value(result.clone())
            .map_err(|error| VoomError::MalformedWorkerResult(format!("worker result: {error}")))?;
        let TranscodeVideoResult::OriginalKept(result) = result else {
            return Err(VoomError::Internal(
                "a converted video was taken for a kept original".to_owned(),
            ));
        };
        let settings = self.policy_video_settings_in_tx(tx, step).await?;
        let kept = serde_json::to_value(&result.kept)
            .map_err(|error| VoomError::Internal(format!("kept original reason: {error}")))?;
        self.kept_originals()
            .record_in_tx(
                tx,
                &KeptOriginalRecord {
                    file_version_id: step.file_version,
                    settings,
                    kept,
                    ticket_id: step.ticket,
                    created_at: now,
                },
            )
            .await
    }

    /// The stored decision (ADR 0168) has the settings before they were fitted to the file.
    async fn policy_video_settings_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        step: &KeptStep<'_>,
    ) -> Result<Value, VoomError> {
        let missing = || {
            VoomError::database(format!(
                "ticket {} kept an original, but its decision is not stored",
                step.ticket
            ))
        };
        let node = policy_plan_node_id(step.node).ok_or_else(missing)?;
        let decision = self
            .policy_decisions()
            .find_for_node_in_tx(tx, step.job, step.file_version, node)
            .await?
            .ok_or_else(missing)?;
        let statement: CompiledOperation = serde_json::from_value(decision.decision.statement)
            .map_err(|error| VoomError::database_context("policy decision statement", error))?;
        let CompiledOperation::TranscodeVideo(operation) = statement else {
            return Err(missing());
        };
        let profile = operation.resolved_profile.as_ref().ok_or_else(missing)?;
        kept_video_settings(profile, &operation)
            .map_err(|error| VoomError::Internal(format!("video settings: {error}")))
    }
}
