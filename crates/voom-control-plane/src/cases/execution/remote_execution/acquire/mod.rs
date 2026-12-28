//! Remote lease acquire: scoring, capacity recheck, decision and plan building.

use std::collections::{HashMap, HashSet};
use voom_store::StoreTx;

use crate::ControlPlane;
use crate::cases::commit_tx;
use crate::cases::execution::remote_execution::{
    ROUTE_ACQUIRE, RemoteAcquireInput, RemoteAcquireOutcome, RemoteArtifactAccessPlan,
    RemoteLeaseDispatch, is_remote_replayable_error,
};
use crate::cases::media::score_quality::{has_scorers, is_score};
use crate::scheduler::{SchedulerCandidate, SchedulerScorer, ScoreDecision, ScoreOutcome};
use crate::video_hardware::{
    CandidateCompatibility, MetricProof, assign_owner_node_hardware,
    candidate_accelerator_descriptor, compatible_assignment, device_assignment, metric_proof,
    owner_node_requirement, requires_accelerator, wanted_quality_metric,
};
use crate::workflow::plan::artifact_access_resolution::AccessResolution;
use time::Duration;
use voom_core::{
    ArtifactAccessDeclaration, OperationKind, TicketId, TicketOperation, VoomError, WorkerId,
};
use voom_store::repo::execution::leases::{
    LeaseAcquireOutcome, LeaseIneligibilityReason, NewLease,
};
use voom_store::repo::execution::remote_idempotency::{IdempotencyOutcome, RemoteIdempotencyInput};
use voom_store::repo::execution::scheduler_decisions::SchedulerReasonCode as StoreSchedulerReasonCode;
use voom_store::repo::execution::tickets::Ticket;
use voom_store::repo::execution::workers::{WorkerOperationCandidate, WorkerOperationEligibility};
use voom_store::repo::media::artifact_access_plans::ArtifactAccessPlan;
use voom_worker_protocol::VideoHardwareAssignment;

mod evidence;
mod locality;
mod replay;
mod scoring;
mod tag;

use evidence::{
    artifact_plan_input, decision_owner_evidence, gate_rejection_decision, set_operation_set,
};
use locality::{TicketLocality, legacy_workflow_media_ticket, resolve_ticket_owner_locality_in_tx};
use scoring::candidate_from_ticket;

pub(super) use evidence::{changed_gate_decision, changed_gate_explanation, outcome_reason_code};
pub(super) use scoring::{capacity_decision, decision_from_score, score_remote_candidates};

#[cfg(test)]
pub(super) use evidence::{capacity_suppression_key, suppression_key};
#[cfg(test)]
pub(super) use scoring::scheduler_reason;

impl ControlPlane {
    /// Acquire the next ready ticket for a node-owned remote worker.
    ///
    /// # Errors
    /// Returns authentication, idempotency, eligibility, lease, or artifact
    /// access plan errors.
    #[expect(
        clippy::too_many_lines,
        reason = "the atomic replay, validation, and lease branches are clearer in transaction order"
    )]
    pub async fn remote_acquire(
        &self,
        input: RemoteAcquireInput,
    ) -> Result<RemoteAcquireOutcome, VoomError> {
        let now = self.clock().now();
        let mut tx = self
            .begin_authenticated_remote_tx("acquire: remote_acquire", input.node_id, &input.token)
            .await?;
        let auth = self
            .require_remote_incarnation_fence_in_tx(
                &mut tx,
                input.node_id,
                &input.token,
                input.incarnation_id,
                Some(input.worker_id),
            )
            .await?;
        let replay_key =
            super::incarnation_replay_key(input.incarnation_id, &input.idempotency_key);

        match self
            .remote_idempotency()
            .reserve_or_replay_in_tx(
                &mut tx,
                RemoteIdempotencyInput {
                    node_id: input.node_id,
                    route_key: ROUTE_ACQUIRE.to_owned(),
                    worker_id: Some(input.worker_id),
                    idempotency_key: replay_key.clone(),
                    request_hash: input.request_hash.clone(),
                    created_at: now,
                },
            )
            .await?
        {
            IdempotencyOutcome::Reserved => {}
            IdempotencyOutcome::Replay(replay) => {
                return self.finish_acquire_replay_in_tx(tx, &input, replay).await;
            }
        }

        if let Err(err) = super::recover::validate_remote_node_live(&auth, input.node_id, now, true)
        {
            self.complete_remote_error_in_tx(
                &mut tx,
                input.node_id,
                ROUTE_ACQUIRE,
                Some(input.worker_id),
                &replay_key,
                &err,
            )
            .await?;
            commit_tx(tx).await?;
            return Err(err);
        }

        // Every reuse releases a distinct existing ticket. No ticket is
        // created here, so this loop is bounded by the finite persisted queue.
        let mut settled = std::collections::BTreeSet::new();
        let outcome = loop {
            let prepared = match self
                .remote_acquire_preflight_in_tx(&mut tx, &input, now)
                .await
            {
                Ok(prepared) => prepared,
                Err(err) => {
                    if !is_remote_replayable_error(&err) {
                        return Err(err);
                    }
                    self.complete_remote_error_in_tx(
                        &mut tx,
                        input.node_id,
                        ROUTE_ACQUIRE,
                        Some(input.worker_id),
                        &replay_key,
                        &err,
                    )
                    .await?;
                    commit_tx(tx).await?;
                    return Err(err);
                }
            };

            let outcome = match prepared {
                RemoteAcquirePrepared::Idle(outcome)
                | RemoteAcquirePrepared::NoCandidate(outcome) => {
                    self.complete_remote_ok_in_tx(
                        &mut tx,
                        input.node_id,
                        ROUTE_ACQUIRE,
                        Some(input.worker_id),
                        &replay_key,
                        &outcome,
                    )
                    .await?;
                    commit_tx(tx).await?;
                    return Ok(outcome);
                }
                RemoteAcquirePrepared::Leased {
                    ticket,
                    eligibility,
                    locality,
                    assignment,
                    score,
                } => {
                    let ticket_id = ticket.id;
                    let next = self
                        .remote_acquire_leased_in_tx(
                            &mut tx,
                            &input,
                            ticket,
                            eligibility,
                            locality,
                            assignment.as_ref(),
                            &score,
                            now,
                        )
                        .await?;
                    let Some(outcome) = next else {
                        if !settled.insert(ticket_id) {
                            return Err(VoomError::database(
                                "audio admission did not retire its selected ticket".to_owned(),
                            ));
                        }
                        continue;
                    };
                    outcome
                }
            };
            break outcome;
        };
        commit_tx(tx).await?;
        Ok(outcome)
    }

    async fn remote_acquire_preflight_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteAcquireInput,
        now: time::OffsetDateTime,
    ) -> Result<RemoteAcquirePrepared, VoomError> {
        super::recover::require_positive_ttl(input.lease_ttl_seconds)?;
        let worker = self
            .workers()
            .node_owned_worker_in_tx(tx, input.worker_id, input.node_id)
            .await?;
        super::recover::require_remote_worker(&worker)?;
        let operations = self
            .workers()
            .candidate_operations_in_tx(tx, input.worker_id)
            .await?;
        let mut tickets = self
            .tickets()
            .ready_for_operations_in_tx(tx, &operations, now)
            .await?;
        // Owner-local gate: reject non-owner and mixed-owner byte work before
        // scoring, and persist each rejection as a durable scheduler decision
        // (issue #477). Filtering here keeps the deterministic ready-ticket
        // ordering and lets a fully rejected snapshot fall through to the
        // idle path.
        let mut gated = Vec::with_capacity(tickets.len());
        let mut locality_by_ticket = HashMap::new();
        for ticket in tickets {
            // ADR0075 leaves markerless policy verification on its existing
            // bundled adapter. A remote lease must not race that adapter for
            // a workflow ticket carrying no node execution envelope.
            if legacy_workflow_media_ticket(&ticket) {
                continue;
            }
            match resolve_ticket_owner_locality_in_tx(tx, &ticket, input.node_id).await? {
                TicketLocality::OwnerLocal(declaration, resolution) => {
                    locality_by_ticket.insert(ticket.id, (declaration, resolution));
                    gated.push(ticket);
                }
                TicketLocality::Rejected {
                    evidence,
                    fingerprint,
                } => {
                    self.scheduler_decision_repo()
                        .create_or_suppress_in_tx(
                            tx,
                            gate_rejection_decision(input, &ticket, &evidence, &fingerprint, now),
                        )
                        .await?;
                }
                TicketLocality::NoDeclaration => gated.push(ticket),
                TicketLocality::Undecodable => {}
            }
        }
        tickets = gated;
        if tickets.is_empty() {
            #[expect(
                clippy::default_constructed_unit_structs,
                reason = "Task 3 intentionally wires the default scheduler scorer"
            )]
            let mut score = SchedulerScorer::default().score(&[])?;
            set_operation_set(&mut score.explanation, &operations);
            let decision = self
                .scheduler_decision_repo()
                .create_or_suppress_in_tx(
                    tx,
                    decision_from_score(input, &score, None, Ok(None), now)?,
                )
                .await?;
            return Ok(RemoteAcquirePrepared::Idle(RemoteAcquireOutcome::Idle {
                worker_id: input.worker_id,
                scheduler_decision_id: decision.id,
            }));
        }

        let candidate_set = self
            .remote_acquire_candidates_in_tx(tx, input, tickets, locality_by_ticket)
            .await?;
        let score = score_remote_candidates(&candidate_set.candidates)?;
        match score.outcome {
            ScoreOutcome::Idle => Err(VoomError::Internal(
                "remote acquire scorer returned idle for non-empty candidates".to_owned(),
            )),
            ScoreOutcome::NoEligibleCandidate => {
                let decision = self
                    .scheduler_decision_repo()
                    .create_or_suppress_in_tx(
                        tx,
                        decision_from_score(input, &score, None, Ok(None), now)?,
                    )
                    .await?;
                Ok(RemoteAcquirePrepared::NoCandidate(
                    RemoteAcquireOutcome::NoCandidate {
                        worker_id: input.worker_id,
                        scheduler_decision_id: decision.id,
                    },
                ))
            }
            ScoreOutcome::Selected => {
                self.remote_acquire_selected_in_tx(tx, input, &candidate_set, &score, now)
                    .await
            }
        }
    }

    async fn remote_acquire_selected_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteAcquireInput,
        candidate_set: &RemoteAcquireCandidateSet,
        score: &ScoreDecision,
        now: time::OffsetDateTime,
    ) -> Result<RemoteAcquirePrepared, VoomError> {
        let selected = score.selected.as_ref().ok_or_else(|| {
            VoomError::Internal("remote acquire selected score missing tuple".to_owned())
        })?;
        let selected_candidate = candidate_set
            .candidates
            .iter()
            .find(|candidate| {
                candidate.ticket.ticket_id == selected.ticket_id
                    && candidate.worker.worker_id == selected.worker_id
                    && candidate.node.node_id == selected.node_id
            })
            .ok_or_else(|| {
                VoomError::Internal(format!(
                    "remote acquire selected candidate vanished ticket={}",
                    selected.ticket_id
                ))
            })?;
        let ticket = candidate_set
            .tickets
            .iter()
            .find(|ticket| ticket.id == selected.ticket_id)
            .ok_or_else(|| {
                VoomError::Internal(format!(
                    "remote acquire selected ticket vanished id={}",
                    selected.ticket_id
                ))
            })?
            .clone();
        let eligibility = candidate_set
            .eligibility_by_operation
            .get(&ticket.kind)
            .ok_or_else(|| {
                VoomError::Internal(format!(
                    "remote acquire selected eligibility vanished operation={}",
                    ticket.kind
                ))
            })?
            .clone();
        // Advisory scoring used stale capacity facts; re-read them before
        // committing to this candidate.
        if let Some(outcome) = self
            .recheck_selected_remote_capacity_in_tx(tx, input, selected_candidate, &ticket, now)
            .await?
        {
            return Ok(RemoteAcquirePrepared::NoCandidate(outcome));
        }

        // Reuse the gate's resolution: one resolution, one point in time.
        // The selected decision is created only after the lease and plan
        // exist, so a changed post-selection gate never leaves a selected
        // decision row behind (ADR 0072).
        let locality = candidate_set.locality_by_ticket.get(&selected.ticket_id);
        Ok(RemoteAcquirePrepared::Leased {
            ticket,
            eligibility,
            locality: locality.cloned(),
            assignment: candidate_set
                .assignment_by_ticket
                .get(&selected.ticket_id)
                .cloned(),
            score: score.clone(),
        })
    }

    async fn remote_acquire_candidates_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteAcquireInput,
        tickets: Vec<Ticket>,
        locality_by_ticket: HashMap<TicketId, (ArtifactAccessDeclaration, AccessResolution)>,
    ) -> Result<RemoteAcquireCandidateSet, VoomError> {
        let mut eligibility_by_operation = HashMap::new();
        let mut capacity_by_operation = HashMap::new();
        let node_limit = self
            .scheduler_node_limits()
            .node_limit_in_tx(tx, input.node_id)
            .await?;
        let node_active_leases = self
            .leases()
            .active_count_for_node_in_tx(tx, input.node_id)
            .await?;
        let mut candidates = Vec::with_capacity(tickets.len());
        let mut assignment_by_ticket = HashMap::new();
        let device = self.transcode_device_in_tx(tx, input.worker_id).await?;
        let scorers = self.scorers_of_worker_in_tx(tx, input.worker_id).await?;
        for ticket in &tickets {
            let mut eligibility =
                if let Some(eligibility) = eligibility_by_operation.get(&ticket.kind).cloned() {
                    eligibility
                } else {
                    let eligibility = self
                        .workers()
                        .operation_eligibility_in_tx(tx, input.worker_id, &ticket.kind)
                        .await?;
                    eligibility_by_operation.insert(ticket.kind.clone(), eligibility.clone());
                    eligibility
                };

            let capacity = if let Some(capacity) = capacity_by_operation.get(&ticket.kind) {
                *capacity
            } else {
                let capacity = self
                    .workers()
                    .operation_capacity_in_tx(tx, input.worker_id, &ticket.kind)
                    .await?;
                capacity_by_operation.insert(ticket.kind.clone(), capacity);
                capacity
            };
            if let Some(requirement) = owner_node_requirement(&ticket.kind, &ticket.payload) {
                // Acquire counts sessions per device across workers, so two workers
                // declaring different limits share the lower one (ADR 0159).
                let measurable = ticket
                    .payload
                    .get("rendered_payload")
                    .and_then(wanted_quality_metric)
                    .is_none_or(|metric| {
                        metric_proof(&device.capability_extra, metric) == MetricProof::Proven
                    });
                match compatible_assignment(&device, Some(&requirement), &HashSet::new()) {
                    CandidateCompatibility::Incompatible => eligibility.has_capability = false,
                    CandidateCompatibility::Compatible(_) if !measurable => {
                        eligibility.has_capability = false;
                    }
                    CandidateCompatibility::Compatible(Some(assignment)) => {
                        assignment_by_ticket.insert(ticket.id, assignment);
                    }
                    CandidateCompatibility::Compatible(None) => {}
                }
            }
            if is_score(&ticket.kind) && !has_scorers(&scorers, ticket) {
                eligibility.has_capability = false;
            }
            candidates.push(candidate_from_ticket(
                input,
                ticket,
                &eligibility,
                capacity.active_leases,
                capacity.max_parallel,
                node_active_leases,
                node_limit,
            )?);
        }

        Ok(RemoteAcquireCandidateSet {
            tickets,
            candidates,
            eligibility_by_operation,
            locality_by_ticket,
            assignment_by_ticket,
        })
    }

    /// The assignment the holder of an owner-node ticket was sent, derived from the
    /// leasing worker's own device because the ticket never stores it. `None` when
    /// none was sent.
    ///
    /// # Errors
    /// Returns a database error when the worker's device can no longer be read.
    pub(super) async fn dispatched_assignment_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
        kind: &TicketOperation,
        payload: &serde_json::Value,
    ) -> Result<Option<VideoHardwareAssignment>, VoomError> {
        if !requires_accelerator(owner_node_requirement(kind, payload).as_ref()) {
            return Ok(None);
        }
        let device = self.transcode_device_in_tx(tx, worker_id).await?;
        candidate_accelerator_descriptor(&device)
            .ok()
            .flatten()
            .map(|descriptor| Some(device_assignment(&descriptor)))
            .ok_or_else(|| {
                VoomError::database(format!(
                    "leasing worker {worker_id} declares no readable device"
                ))
            })
    }

    /// The transcode device one worker declares, in the shape the matcher reads.
    async fn transcode_device_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker_id: WorkerId,
    ) -> Result<WorkerOperationCandidate, VoomError> {
        let (hardware, capability_extra) = self
            .workers()
            .operation_capability_details_in_tx(
                tx,
                worker_id,
                &TicketOperation::from(OperationKind::TranscodeVideo),
            )
            .await?;
        Ok(WorkerOperationCandidate {
            worker_id,
            active_leases: 0,
            max_parallel: 0,
            hardware,
            capability_extra,
        })
    }

    async fn recheck_selected_remote_capacity_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteAcquireInput,
        selected_candidate: &SchedulerCandidate,
        ticket: &Ticket,
        now: time::OffsetDateTime,
    ) -> Result<Option<RemoteAcquireOutcome>, VoomError> {
        // Candidate scoring uses advisory capacity facts; re-read the selected
        // worker and node before lease creation so capacity decisions use the
        // current transaction view.
        let capacity = self
            .workers()
            .operation_capacity_in_tx(tx, input.worker_id, &ticket.kind)
            .await?;
        if !capacity.has_capacity() {
            return self
                .capacity_no_candidate_in_tx(
                    tx,
                    input,
                    SelectedCapacityFull {
                        reason_code: StoreSchedulerReasonCode::WorkerCapacityFull,
                        selected_candidate,
                        observed_active: capacity.active_leases,
                        observed_limit: capacity.max_parallel,
                    },
                    now,
                )
                .await
                .map(Some);
        }

        let node_active = self
            .leases()
            .active_count_for_node_in_tx(tx, input.node_id)
            .await?;
        let node_limit = self
            .scheduler_node_limits()
            .node_limit_in_tx(tx, input.node_id)
            .await?;
        if node_active >= node_limit {
            return self
                .capacity_no_candidate_in_tx(
                    tx,
                    input,
                    SelectedCapacityFull {
                        reason_code: StoreSchedulerReasonCode::NodeCapacityFull,
                        selected_candidate,
                        observed_active: node_active,
                        observed_limit: node_limit,
                    },
                    now,
                )
                .await
                .map(Some);
        }

        Ok(None)
    }

    async fn capacity_no_candidate_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteAcquireInput,
        capacity: SelectedCapacityFull<'_>,
        now: time::OffsetDateTime,
    ) -> Result<RemoteAcquireOutcome, VoomError> {
        let decision = self
            .scheduler_decision_repo()
            .create_or_suppress_in_tx(
                tx,
                capacity_decision(
                    input,
                    capacity.reason_code,
                    capacity.selected_candidate,
                    1,
                    capacity.observed_active,
                    capacity.observed_limit,
                    now,
                ),
            )
            .await?;
        Ok(RemoteAcquireOutcome::NoCandidate {
            worker_id: input.worker_id,
            scheduler_decision_id: decision.id,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "remote acquire keeps the transaction input and selected facts explicit"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "the acquired and changed-gate branches are clearer in transaction order"
    )]
    async fn remote_acquire_leased_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteAcquireInput,
        ticket: Ticket,
        eligibility: WorkerOperationEligibility,
        locality: Option<(ArtifactAccessDeclaration, AccessResolution)>,
        assignment: Option<&VideoHardwareAssignment>,
        score: &ScoreDecision,
        now: time::OffsetDateTime,
    ) -> Result<Option<RemoteAcquireOutcome>, VoomError> {
        let outcome = self
            .try_acquire_lease_in_tx(
                tx,
                NewLease {
                    ticket_id: ticket.id,
                    worker_id: input.worker_id,
                    ttl: Duration::seconds(input.lease_ttl_seconds),
                    now,
                },
            )
            .await?;
        let lease = match &outcome {
            LeaseAcquireOutcome::Acquired(lease) => lease.clone(),
            LeaseAcquireOutcome::WorkerIneligible {
                worker_id,
                reason: LeaseIneligibilityReason::WorkerMissing,
                ..
            } => {
                // The same transaction read this worker at preflight; a
                // mid-transaction vanish is an invariant violation, not a
                // scheduling gate.
                return Err(VoomError::Internal(format!(
                    "remote acquire selected worker {worker_id} vanished before lease creation"
                )));
            }
            rejected => {
                // A post-selection gate changed under the selected candidate.
                // The savepoint rolled back, so zero leases and zero bound
                // access plans exist; the changed gate becomes one durable
                // decision carrying the documented stable reason (ADR 0072).
                let reason_code = outcome_reason_code(rejected);
                let decision = self
                    .scheduler_decision_repo()
                    .create_or_suppress_in_tx(
                        tx,
                        changed_gate_decision(
                            input,
                            &ticket,
                            reason_code,
                            changed_gate_explanation(rejected, reason_code),
                            now,
                        ),
                    )
                    .await?;
                let outcome = RemoteAcquireOutcome::NoCandidate {
                    worker_id: input.worker_id,
                    scheduler_decision_id: decision.id,
                };
                // The request reached a terminal decision, so its idempotency
                // reservation must complete — an unfinished reservation would
                // poison every replay of this key with a conflict.
                self.complete_remote_ok_in_tx(
                    tx,
                    input.node_id,
                    ROUTE_ACQUIRE,
                    Some(input.worker_id),
                    &super::incarnation_replay_key(input.incarnation_id, &input.idempotency_key),
                    &outcome,
                )
                .await?;
                return Ok(Some(outcome));
            }
        };

        let mut dispatch_payload =
            match crate::artifact::publication::admit_audio_in_tx(self, tx, &ticket, &lease, now)
                .await?
            {
                crate::artifact::publication::AudioAdmission::Dispatch(payload) => payload,
                crate::artifact::publication::AudioAdmission::Committed(result) => {
                    self.release_lease_in_tx(tx, lease.id, result, now).await?;
                    return Ok(None);
                }
                crate::artifact::publication::AudioAdmission::Refused(reason) => {
                    self.fail_lease_in_tx(
                        tx,
                        lease.id,
                        reason,
                        voom_core::FailureClass::CommitFailure,
                        now,
                    )
                    .await?;
                    return Ok(None);
                }
            };
        if let Some(assignment) = assignment {
            assign_owner_node_hardware(&mut dispatch_payload, assignment)?;
        }
        self.add_conversion_tag_in_tx(tx, &ticket, &mut dispatch_payload)
            .await?;
        let plan = self
            .artifact_access_plans()
            .create_selected_in_tx(
                tx,
                artifact_plan_input(
                    input,
                    &ticket,
                    &eligibility,
                    locality.as_ref(),
                    lease.id,
                    now,
                )?,
            )
            .await?;
        let access_evidence = locality
            .as_ref()
            .map(|(declaration, resolution)| decision_owner_evidence(declaration, resolution))
            .transpose()?;
        let scheduler_decision = self
            .scheduler_decision_repo()
            .create_in_tx(
                tx,
                decision_from_score(
                    input,
                    score,
                    Some((ticket.id, input.worker_id, input.node_id, lease.id)),
                    Ok(access_evidence),
                    now,
                )?,
            )
            .await?;
        let outcome = RemoteAcquireOutcome::Leased(RemoteLeaseDispatch {
            lease_id: lease.id,
            scheduler_decision_id: scheduler_decision.id,
            ticket_id: ticket.id,
            worker_id: input.worker_id,
            operation: ticket.kind.normalize().matching_token().into_string(),
            dispatch_payload,
            lease_ttl_seconds: lease.ttl_seconds,
            heartbeat_after_seconds: heartbeat_after_seconds(lease.ttl_seconds),
            artifact_access_plan: remote_plan(&plan),
        });
        self.complete_remote_ok_in_tx(
            tx,
            input.node_id,
            ROUTE_ACQUIRE,
            Some(input.worker_id),
            &super::incarnation_replay_key(input.incarnation_id, &input.idempotency_key),
            &outcome,
        )
        .await?;
        Ok(Some(outcome))
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "Task 3 carries the selected scheduler decision through prepared state for lease linking"
)]
enum RemoteAcquirePrepared {
    Idle(RemoteAcquireOutcome),
    NoCandidate(RemoteAcquireOutcome),
    Leased {
        ticket: Ticket,
        eligibility: WorkerOperationEligibility,
        locality: Option<(ArtifactAccessDeclaration, AccessResolution)>,
        assignment: Option<VideoHardwareAssignment>,
        score: ScoreDecision,
    },
}

#[derive(Debug)]
struct RemoteAcquireCandidateSet {
    tickets: Vec<Ticket>,
    candidates: Vec<SchedulerCandidate>,
    eligibility_by_operation: HashMap<TicketOperation, WorkerOperationEligibility>,
    /// The owner-local proof the gate captured for each byte-work ticket,
    /// reused at selection time so no second resolution runs.
    locality_by_ticket: HashMap<TicketId, (ArtifactAccessDeclaration, AccessResolution)>,
    /// The acquiring worker's device, for each owner-node transcode bound to it.
    assignment_by_ticket: HashMap<TicketId, VideoHardwareAssignment>,
}

#[derive(Debug, Clone, Copy)]
struct SelectedCapacityFull<'a> {
    reason_code: StoreSchedulerReasonCode,
    selected_candidate: &'a SchedulerCandidate,
    observed_active: u32,
    observed_limit: u32,
}

fn heartbeat_after_seconds(ttl_seconds: i64) -> i64 {
    (ttl_seconds / 2).max(1)
}

pub(crate) fn remote_plan(plan: &ArtifactAccessPlan) -> RemoteArtifactAccessPlan {
    RemoteArtifactAccessPlan {
        id: plan.id,
        owner_node_id: plan.owner_node_id.map(|id| id.0),
        access_evidence: plan.access_evidence.clone(),
    }
}
