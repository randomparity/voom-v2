//! Candidate construction, scoring, and selection.

use std::collections::HashMap;

use super::evidence::{capacity_suppression_key, scheduler_summary, suppression_key};
use crate::cases::execution::remote_execution::RemoteAcquireInput;
use crate::scheduler::{
    NodeCandidate, SCORING_VERSION, SchedulerCandidate, SchedulerScorer, ScoreDecision,
    ScoreOutcome, ScoreReasonCode, TicketCandidate, WorkerCandidate,
};
use serde_json::{Value as JsonValue, json};
use time::OffsetDateTime;
use voom_core::{
    ArtifactAccessMode, LeaseId, NodeId, TicketId, TicketOperation, VoomError, WorkerId,
    owner_access_evidence::DecisionAccessEvidence,
};
use voom_store::repo::execution::scheduler_decisions::{
    NewSchedulerDecision, SchedulerDecisionKind, SchedulerDecisionOutcome,
    SchedulerReasonCode as StoreSchedulerReasonCode, SchedulerRequestSource,
};
use voom_store::repo::execution::tickets::Ticket;
use voom_store::repo::execution::workers::WorkerOperationEligibility;

pub(super) fn candidate_from_ticket(
    input: &RemoteAcquireInput,
    ticket: &Ticket,
    eligibility: &WorkerOperationEligibility,
    worker_active: u32,
    worker_limit: u32,
    node_active: u32,
    node_limit: u32,
) -> Result<SchedulerCandidate, VoomError> {
    if worker_limit == 0 || node_limit == 0 {
        return Err(VoomError::Config(
            "scheduler candidate limits must be positive".to_owned(),
        ));
    }
    Ok(SchedulerCandidate {
        ticket: TicketCandidate {
            ticket_id: ticket.id,
            operation: ticket.kind.clone(),
            priority: ticket.priority,
            next_eligible_at_epoch_seconds: ticket.next_eligible_at.unix_timestamp(),
        },
        worker: WorkerCandidate {
            worker_id: input.worker_id,
            node_id: input.node_id,
            executable: true,
            has_capability: eligibility.has_capability,
            has_grant: eligibility.has_grant,
            denied: eligibility.is_denied,
            active_leases: worker_active,
            max_parallel: worker_limit,
            artifact_access: eligibility
                .artifact_access
                .iter()
                .filter_map(|mode| ArtifactAccessMode::from_wire(mode))
                .collect(),
        },
        node: NodeCandidate {
            node_id: input.node_id,
            executable: true,
            heartbeat_fresh: true,
            active_leases: node_active,
            max_parallel_leases: node_limit,
        },
    })
}

pub(in super::super) fn score_remote_candidates(
    candidates: &[SchedulerCandidate],
) -> Result<ScoreDecision, VoomError> {
    if candidates.is_empty() {
        #[expect(
            clippy::default_constructed_unit_structs,
            reason = "Task 4 keeps scorer ownership of idle explanations"
        )]
        return SchedulerScorer::default().score(candidates);
    }

    // Remote acquire is still scoped to one worker's ready-ticket snapshot, so
    // candidate breadth stays bounded. Keep the scorer API simple with cloned
    // homogeneous operation slices unless this path grows beyond that scope.
    let mut operation_order = Vec::new();
    let mut by_operation: HashMap<TicketOperation, Vec<SchedulerCandidate>> = HashMap::new();
    for candidate in candidates {
        if !by_operation.contains_key(&candidate.ticket.operation) {
            operation_order.push(candidate.ticket.operation.clone());
        }
        by_operation
            .entry(candidate.ticket.operation.clone())
            .or_default()
            .push(candidate.clone());
    }

    #[expect(
        clippy::default_constructed_unit_structs,
        reason = "Task 4 intentionally uses the default scheduler scorer"
    )]
    let scorer = SchedulerScorer::default();
    let mut best_selected: Option<(ScoreDecision, SchedulerCandidate)> = None;
    let mut first_no_candidate = None;
    let mut group_scores = Vec::new();

    for operation in operation_order {
        let operation_candidates = by_operation.remove(&operation).ok_or_else(|| {
            VoomError::Internal(format!(
                "remote acquire candidate group vanished operation={operation}"
            ))
        })?;
        let score = scorer.score(&operation_candidates)?;
        match score.outcome {
            ScoreOutcome::Selected => {
                let selected_candidate =
                    selected_candidate_for_score(&score, &operation_candidates)?;
                match &best_selected {
                    Some((best_score, best_candidate))
                        if !selected_score_is_better(
                            &score,
                            &selected_candidate,
                            best_score,
                            best_candidate,
                        ) => {}
                    _ => best_selected = Some((score.clone(), selected_candidate)),
                }
            }
            ScoreOutcome::NoEligibleCandidate => {
                first_no_candidate.get_or_insert_with(|| score.clone());
            }
            ScoreOutcome::Idle => {}
        }
        group_scores.push(score);
    }

    if let Some((score, _)) = best_selected {
        return Ok(aggregate_score_decision(
            score,
            &group_scores,
            candidates.len(),
        ));
    }
    first_no_candidate
        .map(|score| aggregate_score_decision(score, &group_scores, candidates.len()))
        .ok_or_else(|| VoomError::Internal("remote acquire scorer returned no decision".to_owned()))
}

pub(super) fn aggregate_score_decision(
    mut base: ScoreDecision,
    group_scores: &[ScoreDecision],
    candidate_count: usize,
) -> ScoreDecision {
    let mut candidate_rows = Vec::new();
    let mut operations = Vec::new();
    for score in group_scores {
        if let Some(operation) = score
            .explanation
            .get("operation")
            .and_then(JsonValue::as_str)
            && operations.iter().all(|existing| existing != operation)
        {
            operations.push(operation.to_owned());
        }
        if let Some(rows) = score
            .explanation
            .get("candidates")
            .and_then(JsonValue::as_array)
        {
            candidate_rows.extend(rows.iter().cloned());
        }
    }
    if let Some(object) = base.explanation.as_object_mut() {
        object.insert("candidates".to_owned(), JsonValue::Array(candidate_rows));
        object.insert("operation_set".to_owned(), json!(operations));
        if operations.len() != 1 {
            object.insert("operation".to_owned(), JsonValue::Null);
        }
    }
    base.candidate_count = candidate_count;
    if base.outcome == ScoreOutcome::NoEligibleCandidate {
        base.reason_code = first_rejection_reason(&base.explanation);
    }
    base
}

pub(super) fn first_rejection_reason(explanation: &JsonValue) -> ScoreReasonCode {
    explanation
        .get("candidates")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row.get("reasons").and_then(JsonValue::as_array))
        .flatten()
        .filter_map(JsonValue::as_str)
        .filter_map(ScoreReasonCode::parse)
        .min_by_key(|reason| reason.priority())
        .unwrap_or(ScoreReasonCode::NoEligibleCandidate)
}

pub(super) fn selected_candidate_for_score(
    score: &crate::scheduler::ScoreDecision,
    candidates: &[SchedulerCandidate],
) -> Result<SchedulerCandidate, VoomError> {
    let selected = score
        .selected
        .as_ref()
        .ok_or_else(|| VoomError::Internal("selected score missing tuple".to_owned()))?;
    candidates
        .iter()
        .find(|candidate| {
            candidate.ticket.ticket_id == selected.ticket_id
                && candidate.worker.worker_id == selected.worker_id
                && candidate.node.node_id == selected.node_id
        })
        .cloned()
        .ok_or_else(|| {
            VoomError::Internal(format!(
                "selected score references missing candidate ticket={}",
                selected.ticket_id
            ))
        })
}

pub(super) fn selected_score_is_better(
    challenger: &ScoreDecision,
    challenger_candidate: &SchedulerCandidate,
    incumbent: &ScoreDecision,
    incumbent_candidate: &SchedulerCandidate,
) -> bool {
    let challenger_score = challenger
        .selected
        .as_ref()
        .map_or(i64::MIN, |selected| selected.score);
    let incumbent_score = incumbent
        .selected
        .as_ref()
        .map_or(i64::MIN, |selected| selected.score);
    challenger_score > incumbent_score
        || (challenger_score == incumbent_score
            && selected_candidate_key(challenger_candidate)
                < selected_candidate_key(incumbent_candidate))
}

pub(super) fn selected_candidate_key(
    candidate: &SchedulerCandidate,
) -> (std::cmp::Reverse<i64>, i64, u64, u64, u64) {
    (
        std::cmp::Reverse(candidate.ticket.priority),
        candidate.ticket.next_eligible_at_epoch_seconds,
        candidate.node.node_id.0,
        candidate.worker.worker_id.0,
        candidate.ticket.ticket_id.0,
    )
}

pub(in super::super) fn decision_from_score(
    input: &RemoteAcquireInput,
    score: &crate::scheduler::ScoreDecision,
    selected: Option<(TicketId, WorkerId, NodeId, LeaseId)>,
    access_evidence: Result<Option<DecisionAccessEvidence>, VoomError>,
    now: OffsetDateTime,
) -> Result<NewSchedulerDecision, VoomError> {
    let (ticket_id, selected_worker_id, selected_node_id, selected_lease_id) = selected.map_or(
        (None, None, None, None),
        |(ticket_id, worker_id, node_id, lease_id)| {
            (
                Some(ticket_id),
                Some(worker_id),
                Some(node_id),
                Some(lease_id),
            )
        },
    );
    let (decision_kind, outcome) = match score.outcome {
        ScoreOutcome::Selected => (
            SchedulerDecisionKind::LeaseAcquire,
            SchedulerDecisionOutcome::Selected,
        ),
        ScoreOutcome::Idle => (SchedulerDecisionKind::Idle, SchedulerDecisionOutcome::Idle),
        ScoreOutcome::NoEligibleCandidate => (
            SchedulerDecisionKind::NoCandidate,
            SchedulerDecisionOutcome::NoEligibleCandidate,
        ),
    };
    let candidate_count = u32::try_from(score.candidate_count).unwrap_or(u32::MAX);
    Ok(NewSchedulerDecision {
        decision_kind,
        request_source: SchedulerRequestSource::RemoteAcquire,
        idempotency_key: Some(input.idempotency_key.clone()),
        request_node_id: Some(input.node_id),
        request_worker_id: Some(input.worker_id),
        ticket_id,
        selected_worker_id,
        selected_node_id,
        selected_lease_id,
        outcome,
        reason_code: scheduler_reason(score.reason_code),
        summary: scheduler_summary(score),
        candidate_count,
        selected_score: match score.outcome {
            ScoreOutcome::Selected => score.selected.as_ref().map(|selected| selected.score),
            ScoreOutcome::Idle | ScoreOutcome::NoEligibleCandidate => None,
        },
        access_evidence: access_evidence?,
        suppression_key: suppression_key(input, score, candidate_count),
        explanation: score.explanation.clone(),
        now,
    })
}

pub(in super::super) fn capacity_decision(
    input: &RemoteAcquireInput,
    reason_code: StoreSchedulerReasonCode,
    selected_candidate: &SchedulerCandidate,
    candidate_count: usize,
    observed_active: u32,
    observed_limit: u32,
    now: OffsetDateTime,
) -> NewSchedulerDecision {
    let reason = reason_code.as_str();
    let candidate_count = u32::try_from(candidate_count).unwrap_or(u32::MAX);
    NewSchedulerDecision {
        decision_kind: SchedulerDecisionKind::NoCandidate,
        request_source: SchedulerRequestSource::RemoteAcquire,
        idempotency_key: Some(input.idempotency_key.clone()),
        request_node_id: Some(input.node_id),
        request_worker_id: Some(input.worker_id),
        // The key names this ticket, so the row must agree with it.
        ticket_id: Some(selected_candidate.ticket.ticket_id),
        selected_worker_id: None,
        selected_node_id: None,
        selected_lease_id: None,
        outcome: SchedulerDecisionOutcome::NoEligibleCandidate,
        reason_code,
        summary: format!("no eligible candidate: {reason}"),
        candidate_count,
        selected_score: None,
        access_evidence: None,
        suppression_key: Some(capacity_suppression_key(
            input,
            reason,
            &selected_candidate.ticket.operation,
            selected_candidate.ticket.ticket_id,
            candidate_count,
        )),
        explanation: json!({
            "scoring_version": SCORING_VERSION,
            "outcome": "no_eligible_candidate",
            "reason": reason,
            "operation": selected_candidate.ticket.operation.as_str(),
            "selected_ticket_id": selected_candidate.ticket.ticket_id.0,
            "observed": {
                "active_leases": observed_active,
                "limit": observed_limit
            }
        }),
        now,
    }
}

pub(in super::super) fn scheduler_reason(reason: ScoreReasonCode) -> StoreSchedulerReasonCode {
    match reason {
        ScoreReasonCode::Selected => StoreSchedulerReasonCode::Selected,
        ScoreReasonCode::NoReadyTicket => StoreSchedulerReasonCode::NoReadyTicket,
        ScoreReasonCode::MissingCapability => StoreSchedulerReasonCode::MissingCapability,
        ScoreReasonCode::MissingGrant => StoreSchedulerReasonCode::MissingGrant,
        ScoreReasonCode::OperationDenied => StoreSchedulerReasonCode::OperationDenied,
        ScoreReasonCode::WorkerNotExecutable => StoreSchedulerReasonCode::WorkerNotExecutable,
        ScoreReasonCode::NodeNotExecutable => StoreSchedulerReasonCode::NodeNotExecutable,
        ScoreReasonCode::HeartbeatExpired => StoreSchedulerReasonCode::HeartbeatExpired,
        ScoreReasonCode::UnsupportedArtifactAccess => {
            StoreSchedulerReasonCode::UnsupportedArtifactAccess
        }
        ScoreReasonCode::WorkerCapacityFull => StoreSchedulerReasonCode::WorkerCapacityFull,
        ScoreReasonCode::NodeCapacityFull => StoreSchedulerReasonCode::NodeCapacityFull,
        ScoreReasonCode::NoEligibleCandidate => StoreSchedulerReasonCode::NoEligibleCandidate,
    }
}
