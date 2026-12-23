//! Records what each phase decided for each file, before any work is dispatched (ADR 0168).

use serde_json::json;
use voom_core::{JobId, PolicyVersionId, VoomError};
use voom_plan::{DecisionCondition, PolicyDecision, gated_out_decisions};
use voom_policy::TargetRef;
use voom_store::repo::execution::policy_decisions::{DecisionSubject, StatementDecision};
use voom_store::tx::begin_write_first;

use super::PhaseFile;
use crate::ControlPlane;
use crate::cases::commit_tx;

/// The planner's decisions, with the `run_if` gate the coordinator resolved. A file the gate
/// did not admit has none from the planner, so its statements are listed here as skipped.
pub(super) fn phase_decisions(
    policy: &voom_policy::CompiledPolicy,
    phase_name: &str,
    entering: &[PhaseFile],
    gate_admission: &[bool],
    mut planned: Vec<PolicyDecision>,
) -> Result<Vec<PolicyDecision>, VoomError> {
    let phase = policy
        .phases
        .iter()
        .find(|phase| phase.name == phase_name)
        .ok_or_else(|| {
            VoomError::Internal(format!("phase `{phase_name}` has no compiled phase"))
        })?;
    let Some(run_if) = &phase.run_if else {
        return Ok(planned);
    };
    let referenced = policy
        .phase_order
        .iter()
        .position(|name| *name == run_if.phase)
        .and_then(|ordinal| u32::try_from(ordinal).ok());
    for (file, admitted) in entering.iter().zip(gate_admission) {
        let outcome = referenced
            .and_then(|ordinal| file.phase_history.get(&ordinal))
            .map(|outcome| outcome.as_str());
        let gate = DecisionCondition::run_if(run_if, outcome, *admitted);
        let target = TargetRef::FileVersion {
            id: file.version_id,
        };
        if *admitted {
            for decision in planned.iter_mut().filter(|row| row.target == target) {
                decision.conditions.insert(0, gate.clone());
            }
        } else {
            planned.extend(gated_out_decisions(&phase.operations, &target, &gate));
        }
    }
    Ok(planned)
}

impl ControlPlane {
    pub(super) async fn record_job_policy(
        &self,
        job_id: JobId,
        policy_version_id: PolicyVersionId,
    ) -> Result<(), VoomError> {
        let mut tx = begin_write_first(&self.pool, "coordinator: record_job_policy").await?;
        self.policy_decisions()
            .set_job_policy_in_tx(&mut tx, job_id, policy_version_id)
            .await?;
        commit_tx(tx).await
    }

    /// Store the decisions that were made for the subject's file.
    pub(super) async fn record_phase_decisions(
        &self,
        subject: &DecisionSubject,
        decisions: &[PolicyDecision],
    ) -> Result<(), VoomError> {
        let target = TargetRef::FileVersion {
            id: subject.file_version_id,
        };
        let rows = decisions
            .iter()
            .filter(|decision| decision.target == target)
            .map(|decision| StatementDecision {
                location: decision.location.clone(),
                kind: decision.kind.clone(),
                statement: decision.statement.clone(),
                conditions: json!(decision.conditions),
                outcome: decision.outcome.as_str().to_owned(),
                reason: decision.reason.clone(),
                settings: decision.settings.clone(),
                node_id: decision.node_id.clone(),
            })
            .collect::<Vec<_>>();
        let mut tx = begin_write_first(&self.pool, "coordinator: record_phase_decisions").await?;
        self.policy_decisions()
            .record_in_tx(&mut tx, subject, &rows, self.clock().now())
            .await?;
        commit_tx(tx).await
    }
}

#[cfg(test)]
#[path = "decisions_test.rs"]
mod tests;
