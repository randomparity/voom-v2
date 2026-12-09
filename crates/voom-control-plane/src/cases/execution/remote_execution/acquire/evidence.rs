//! Scheduler decision evidence and suppression-key construction.

use crate::cases::execution::remote_execution::{ROUTE_ACQUIRE, RemoteAcquireInput};
use crate::scheduler::{SCORING_VERSION, ScoreOutcome};
use crate::workflow::plan::artifact_access_resolution::AccessResolution;
use serde_json::{Value as JsonValue, json};
use time::OffsetDateTime;
use voom_core::{
    ArtifactAccessDeclaration, LeaseId, NodeId, StorageRootId, TicketId, TicketOperation,
    VoomError,
    owner_access_evidence::{
        AccessRejectionEvidence, DecisionAccessEvidence, OwnerAccessEvidence, RootEpoch,
    },
};
use voom_store::repo::execution::leases::{LeaseAcquireOutcome, LeaseIneligibilityReason};
use voom_store::repo::execution::scheduler_decisions::{
    NewSchedulerDecision, SchedulerDecisionKind, SchedulerDecisionOutcome,
    SchedulerReasonCode as StoreSchedulerReasonCode, SchedulerRequestSource,
};
use voom_store::repo::execution::tickets::Ticket;
use voom_store::repo::execution::workers::WorkerOperationEligibility;
use voom_store::repo::media::artifact_access_plans::NewArtifactAccessPlan;

pub(super) fn scheduler_summary(score: &crate::scheduler::ScoreDecision) -> String {
    match score.outcome {
        ScoreOutcome::Selected => {
            if let Some(selected) = &score.selected {
                format!(
                    "selected worker {} on node {} for ticket {}",
                    selected.worker_id, selected.node_id, selected.ticket_id
                )
            } else {
                "selected scheduler candidate".to_owned()
            }
        }
        ScoreOutcome::Idle => "no ready tickets".to_owned(),
        ScoreOutcome::NoEligibleCandidate => {
            format!("no eligible candidate: {}", score.reason_code.as_str())
        }
    }
}

pub(in super::super) fn suppression_key(
    input: &RemoteAcquireInput,
    score: &crate::scheduler::ScoreDecision,
    candidate_count: u32,
) -> Option<String> {
    if score.outcome == ScoreOutcome::Selected {
        return None;
    }
    Some(remote_acquire_suppression_key(
        input,
        score.reason_code.as_str(),
        &operation_fingerprint(&score.explanation),
        None,
        candidate_count,
    ))
}

pub(in super::super) fn capacity_suppression_key(
    input: &RemoteAcquireInput,
    reason: &str,
    operation: &TicketOperation,
    ticket_id: TicketId,
    candidate_count: u32,
) -> String {
    remote_acquire_suppression_key(
        input,
        reason,
        operation.as_str(),
        Some(ticket_id),
        candidate_count,
    )
}

pub(super) fn remote_acquire_suppression_key(
    input: &RemoteAcquireInput,
    reason: &str,
    operation_fingerprint: &str,
    ticket_id: Option<TicketId>,
    candidate_count: u32,
) -> String {
    let bucket = input.lease_ttl_seconds.max(1) / 30;
    let ticket_segment = ticket_id
        .map(|ticket| format!(":ticket:{}", ticket.0))
        .unwrap_or_default();
    format!(
        "remote_acquire:node:{}:worker:{}{ticket_segment}:reason:{}:ops:{}:\
         candidates:{candidate_count}:bucket:{}",
        input.node_id, input.worker_id, reason, operation_fingerprint, bucket
    )
}

pub(super) fn set_operation_set(explanation: &mut JsonValue, operations: &[TicketOperation]) {
    if let Some(object) = explanation.as_object_mut() {
        object.insert(
            "operation_set".to_owned(),
            json!(
                operations
                    .iter()
                    .map(TicketOperation::as_str)
                    .collect::<Vec<_>>()
            ),
        );
    }
}

pub(super) fn operation_fingerprint(explanation: &JsonValue) -> String {
    let mut operations = explanation
        .get("operation_set")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(JsonValue::as_str)
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();

    if operations.is_empty()
        && let Some(operation) = explanation.get("operation").and_then(JsonValue::as_str)
    {
        operations.push(operation.to_owned());
    }

    if operations.is_empty() {
        operations = explanation
            .get("candidates")
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
            .filter_map(|candidate| candidate.get("operation").and_then(JsonValue::as_str))
            .map(ToOwned::to_owned)
            .collect();
    }

    operations.sort();
    operations.dedup();
    if operations.is_empty() {
        "none".to_owned()
    } else {
        operations.join("+")
    }
}

/// Build the selected decision's owner-local evidence from the resolution the
/// gate already proved — one resolution, one point in time.
pub(super) fn decision_owner_evidence(
    declaration: &ArtifactAccessDeclaration,
    resolution: &AccessResolution,
) -> Result<DecisionAccessEvidence, VoomError> {
    Ok(DecisionAccessEvidence::Owner(owner_access_evidence(
        declaration,
        resolution,
    )?))
}

/// Fold every resolved reference's root epoch into one canonical epoch set.
///
/// Roots reached through `file_location` and `existing_artifact` entries carry
/// their epoch on the resolved location, so one resolution yields the complete
/// set; a disagreement between references to the same root is corruption.
pub(super) fn owner_access_evidence(
    declaration: &ArtifactAccessDeclaration,
    resolution: &AccessResolution,
) -> Result<OwnerAccessEvidence, VoomError> {
    let mut epoch_by_root: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    let mut record = |root_id: u64, epoch: i64| -> Result<(), VoomError> {
        let epoch = u64::try_from(epoch).map_err(|_| {
            VoomError::database("artifact access resolution returned a negative root epoch")
        })?;
        match epoch_by_root.get(&root_id) {
            Some(existing) if *existing != epoch => Err(VoomError::database(format!(
                "artifact access resolution disagreed on root {root_id} epoch"
            ))),
            _ => {
                epoch_by_root.insert(root_id, epoch);
                Ok(())
            }
        }
    };
    for root in &resolution.resolved_roots {
        record(root.storage_root_id.0, root.root_epoch)?;
    }
    for location in &resolution.resolved_locations {
        record(location.storage_root_id.0, location.root_epoch)?;
    }
    let root_epochs = epoch_by_root
        .into_iter()
        .map(|(storage_root_id, root_epoch)| RootEpoch {
            storage_root_id: StorageRootId(storage_root_id),
            root_epoch,
        })
        .collect();
    OwnerAccessEvidence::new(declaration.clone(), root_epochs)
        .map_err(|err| VoomError::Internal(format!("owner access evidence rejected: {err}")))
}

/// The durable plan record for a selected lease: full owner-local proof when
/// the ticket declared byte work, the explicit absent pair otherwise.
pub(super) fn artifact_plan_input(
    input: &RemoteAcquireInput,
    ticket: &Ticket,
    eligibility: &WorkerOperationEligibility,
    locality: Option<&(ArtifactAccessDeclaration, AccessResolution)>,
    lease_id: LeaseId,
    now: time::OffsetDateTime,
) -> Result<NewArtifactAccessPlan, VoomError> {
    let (owner_node_id, access_evidence) = match locality {
        Some((declaration, resolution)) => (
            Some(NodeId(u64::try_from(resolution.owner_node_id).map_err(
                |_| VoomError::database("artifact access resolution owner node id overflow"),
            )?)),
            Some(owner_access_evidence(declaration, resolution)?),
        ),
        None => (None, None),
    };
    Ok(NewArtifactAccessPlan {
        lease_id,
        ticket_id: ticket.id,
        worker_id: input.worker_id,
        node_id: input.node_id,
        owner_node_id,
        access_evidence,
        evidence: json!({
            "selected_by": "remote_acquire",
            "route": ROUTE_ACQUIRE,
            "advertised_artifact_access": eligibility.artifact_access,
        }),
        now,
    })
}

/// Durable rejection decision for one gated ticket: stable reason on the
/// failing reference, suppressed by ticket + locality identity (ADR 0071).
pub(super) fn gate_rejection_decision(
    input: &RemoteAcquireInput,
    ticket: &Ticket,
    evidence: &AccessRejectionEvidence,
    fingerprint: &str,
    now: OffsetDateTime,
) -> NewSchedulerDecision {
    let bucket = input.lease_ttl_seconds.max(1) / 30;
    NewSchedulerDecision {
        decision_kind: SchedulerDecisionKind::NoCandidate,
        request_source: SchedulerRequestSource::RemoteAcquire,
        idempotency_key: Some(input.idempotency_key.clone()),
        request_node_id: Some(input.node_id),
        request_worker_id: Some(input.worker_id),
        ticket_id: Some(ticket.id),
        selected_worker_id: None,
        selected_node_id: None,
        selected_lease_id: None,
        outcome: SchedulerDecisionOutcome::NoEligibleCandidate,
        reason_code: StoreSchedulerReasonCode::UnsupportedArtifactAccess,
        summary: "no eligible candidate: unsupported_artifact_access".to_owned(),
        candidate_count: 1,
        selected_score: None,
        access_evidence: Some(DecisionAccessEvidence::Rejected(evidence.clone())),
        suppression_key: Some(format!(
            "remote_acquire:node:{}:worker:{}:ticket:{}:reason:unsupported_artifact_access:\
             refs:{}:bucket:{}",
            input.node_id, input.worker_id, ticket.id.0, fingerprint, bucket
        )),
        explanation: json!({
            "scoring_version": SCORING_VERSION,
            "outcome": "no_eligible_candidate",
            "reason": "unsupported_artifact_access",
            "rejected_references": evidence
                .references
                .iter()
                .map(|reference| json!({ "reason": reference.reason.as_str() }))
                .collect::<Vec<_>>(),
        }),
        now,
    }
}

/// Map a structured changed-gate outcome onto its documented stable reason.
pub(in super::super) fn outcome_reason_code(
    outcome: &LeaseAcquireOutcome,
) -> StoreSchedulerReasonCode {
    match outcome {
        LeaseAcquireOutcome::TicketNotReady { .. } => StoreSchedulerReasonCode::NoReadyTicket,
        LeaseAcquireOutcome::WorkerIneligible { reason, .. } => match reason {
            LeaseIneligibilityReason::WorkerNotReady
            | LeaseIneligibilityReason::WorkerStale
            | LeaseIneligibilityReason::WorkerRetired => {
                StoreSchedulerReasonCode::WorkerNotExecutable
            }
            LeaseIneligibilityReason::OperationDenied => StoreSchedulerReasonCode::OperationDenied,
            LeaseIneligibilityReason::MissingCapability => {
                StoreSchedulerReasonCode::MissingCapability
            }
            LeaseIneligibilityReason::MissingGrant => StoreSchedulerReasonCode::MissingGrant,
            LeaseIneligibilityReason::WorkerMissing => {
                StoreSchedulerReasonCode::NoEligibleCandidate
            }
        },
        LeaseAcquireOutcome::CapacityFull(_) => StoreSchedulerReasonCode::WorkerCapacityFull,
        LeaseAcquireOutcome::Acquired(_) => StoreSchedulerReasonCode::Selected,
    }
}

/// Locator-free observed facts for one changed post-selection gate.
pub(in super::super) fn changed_gate_explanation(
    outcome: &LeaseAcquireOutcome,
    reason_code: StoreSchedulerReasonCode,
) -> JsonValue {
    let mut explanation = json!({
        "scoring_version": SCORING_VERSION,
        "outcome": "no_eligible_candidate",
        "reason": reason_code.as_str(),
    });
    let Some(object) = explanation.as_object_mut() else {
        return explanation;
    };
    match outcome {
        LeaseAcquireOutcome::TicketNotReady { ticket_id } => {
            object.insert("selected_ticket_id".to_owned(), json!(ticket_id.0));
        }
        LeaseAcquireOutcome::WorkerIneligible { operation, .. } => {
            object.insert("operation".to_owned(), json!(operation.as_str()));
        }
        LeaseAcquireOutcome::CapacityFull(saturation) => {
            object.insert("operation".to_owned(), json!(saturation.operation.as_str()));
            object.insert(
                "observed".to_owned(),
                json!({
                    "active_leases": saturation.active_leases,
                    "limit": saturation.max_parallel
                }),
            );
        }
        LeaseAcquireOutcome::Acquired(_) => {}
    }
    explanation
}

/// Durable no-candidate record for one changed post-selection gate: it names
/// the selected ticket, and its suppression key carries the matching ticket
/// segment so key and row agree (ADR 0072).
pub(in super::super) fn changed_gate_decision(
    input: &RemoteAcquireInput,
    ticket: &Ticket,
    reason_code: StoreSchedulerReasonCode,
    explanation: JsonValue,
    now: OffsetDateTime,
) -> NewSchedulerDecision {
    NewSchedulerDecision {
        decision_kind: SchedulerDecisionKind::NoCandidate,
        request_source: SchedulerRequestSource::RemoteAcquire,
        idempotency_key: Some(input.idempotency_key.clone()),
        request_node_id: Some(input.node_id),
        request_worker_id: Some(input.worker_id),
        ticket_id: Some(ticket.id),
        selected_worker_id: None,
        selected_node_id: None,
        selected_lease_id: None,
        outcome: SchedulerDecisionOutcome::NoEligibleCandidate,
        reason_code,
        summary: format!("no eligible candidate: {}", reason_code.as_str()),
        candidate_count: 1,
        selected_score: None,
        access_evidence: None,
        suppression_key: Some(remote_acquire_suppression_key(
            input,
            reason_code.as_str(),
            ticket.kind.as_str(),
            Some(ticket.id),
            1,
        )),
        explanation,
        now,
    }
}
