//! The executor's dispatch seam: spawning ticket dispatches onto the join set,
//! processing joined dispatch outcomes, worker-candidate selection, and the
//! local reservation/capacity bookkeeping. Named `spawn` to avoid clashing with
//! the sibling `workflow::execution::dispatch` module.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::scheduler::{WorkerView, select_least_loaded_worker};
use voom_core::OperationKind;
use voom_core::quality_target::QualityMetric;
use voom_core::{FailureClass, StorageRootId, TicketId, TicketOperation, VoomError, WorkerId};
use voom_store::repo::execution::jobs::JobState;
use voom_store::repo::execution::leases::{LeaseAcquireOutcome, NewLease};
use voom_store::repo::execution::tickets::{Ticket, TicketState};
use voom_store::repo::execution::workers::{WorkerOperationCandidate, WorkerStatus};
use voom_worker_protocol::{
    VideoAcceleratorDescriptor, VideoHardwareAssignment, VideoHardwareRequirement,
};

use crate::cases::execution::tickets::PreLeaseFailureOutcome;
use crate::cases::execution::undecodable_tickets::UndecodableTicketOutcome;
use crate::video_hardware::{
    CandidateCompatibility, MetricProof, candidate_accelerator_descriptor, compatible_assignment,
    historical_accelerator_descriptor, metric_proof, nvidia_encode_format_proven,
    owner_node_requirement, requires_accelerator, vaapi_encode_format_proven,
    video_hardware_requirement, videotoolbox_decoder_matches, wanted_quality_metric,
};
use crate::workflow::execution::dispatch::{DispatchOutcome, DispatchTerminal, dispatch_ticket};
use crate::workflow::execution::executor::errors::{
    recorded_failure_error, selector_failure_class,
};
use crate::workflow::execution::executor::tickets::parse_payload;
use crate::workflow::execution::executor::{
    DispatchIdentity, RunFailureMode, RunInvocation, RunLoopState, WorkflowDispatchOptions,
    WorkflowExecutor,
};
use crate::workflow::execution::leases::{
    acquire_lease_with_retry, fail_lease_with_retry, failure_class_for_error, time_duration,
};
use crate::workflow::execution::operation_adapters::uses_bundled_policy_verification;
use crate::workflow::execution::runtime::{WorkerRuntime, WorkerRuntimeRegistry};
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;

/// Whether a node-local settlement pass expands newly succeeded tickets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettlementMode {
    Expand,
    CountOnly,
}

#[derive(Debug)]
pub(super) enum SpawnOutcome {
    Spawned(Vec<String>),
    PreLeaseTerminal(VoomError),
    CapacityDeferred,
    AcceleratorUnavailable(Vec<String>),
    /// The ticket executes through its storage owner's node agent (ADR 0075):
    /// the executor neither leases nor pushes it. It stays `ready` until an
    /// agent acquires it through the remote-lease flow, and the run loop waits
    /// for that externally owned progress.
    NodeLocalDispatched,
    /// The ticket's parent job was cancelled before its pre-lease failure was
    /// recorded, so the failure was not recorded and the run must stop.
    JobCancelled,
}

struct DispatchTask {
    identity: DispatchIdentity,
    control: crate::ControlPlane,
    runtime: Option<WorkerRuntime>,
    ticket: Ticket,
    workflow_payload: WorkflowTicketPayload,
    options: WorkflowDispatchOptions,
    #[cfg(test)]
    panic_after_lease: Option<OperationKind>,
}

impl DispatchTask {
    async fn run(self) -> DispatchOutcome {
        #[cfg(test)]
        assert!(
            self.panic_after_lease != Some(self.identity.operation),
            "injected dispatch panic after lease acquisition"
        );
        dispatch_ticket(
            self.control,
            self.identity.worker_id,
            self.runtime,
            self.ticket,
            self.workflow_payload,
            self.identity.lease_id,
            self.options,
        )
        .await
    }
}

fn spawn_dispatch_task(state: &mut RunLoopState, task: DispatchTask) {
    let identity = task.identity;
    let abort_handle = state.active.spawn(task.run());
    state.active_identities.insert(abort_handle.id(), identity);
}

impl WorkflowExecutor {
    fn start_dispatch(
        &self,
        state: &mut RunLoopState,
        ticket: Ticket,
        workflow_payload: WorkflowTicketPayload,
        runtime: Option<WorkerRuntime>,
        identity: DispatchIdentity,
    ) {
        increment_reservation(&mut state.reservations, identity.worker_id);
        state.attempt_counted.remove(&identity.ticket_id);
        state
            .summary
            .record_dispatch(identity.worker_id, &state.reservations);
        spawn_dispatch_task(
            state,
            DispatchTask {
                identity,
                control: self.control_plane.clone(),
                runtime,
                ticket,
                workflow_payload,
                options: self.options.dispatch_options(),
                #[cfg(test)]
                panic_after_lease: self.options.chaos.panic_after_lease_operation,
            },
        );
    }
}

impl WorkflowExecutor {
    pub(super) async fn try_spawn_dispatch(
        &self,
        state: &mut RunLoopState,
        invocation: &RunInvocation<'_>,
        ticket: Ticket,
        accelerator_runtimes: &mut Option<WorkerRuntimeRegistry>,
    ) -> Result<SpawnOutcome, VoomError> {
        let mut workflow_payload = match parse_payload(&ticket) {
            Ok(payload) => payload,
            Err(decode) => {
                return self
                    .settle_undecodable_ticket(state, invocation, ticket.id, &decode)
                    .await;
            }
        };
        if let Some(outcome) = self
            .owner_node_outcome(state, &ticket, &workflow_payload)
            .await?
        {
            return Ok(outcome);
        }
        let projected = self
            .candidate_workers(
                workflow_payload.operation,
                &workflow_payload.rendered_payload,
                &state.reservations,
                &mut state.accelerator_history,
                accelerator_runtimes,
            )
            .await?;
        let ProjectedCandidates {
            workers: candidates,
            assignments,
            unavailable_tokens,
            mut recovery_tokens,
        } = projected;
        if candidates.is_empty() && !unavailable_tokens.is_empty() {
            return Ok(SpawnOutcome::AcceleratorUnavailable(unavailable_tokens));
        }
        let worker_id = match select_least_loaded_worker(workflow_payload.operation, &candidates) {
            Ok(worker_id) => worker_id,
            Err(source) => {
                if matches!(source, VoomError::NoEligibleWorker(_))
                    && all_candidates_at_capacity(&candidates)
                {
                    return Ok(SpawnOutcome::CapacityDeferred);
                }
                return self
                    .record_selection_failure(state, ticket.id, workflow_payload.operation, source)
                    .await;
            }
        };
        let selected_assignment = assignments.get(&worker_id);
        let uses_accelerator = apply_hardware_assignment(
            &mut workflow_payload.rendered_payload,
            selected_assignment,
            &mut recovery_tokens,
        )?;
        let uses_bundled_verify = uses_bundled_policy_verification(
            workflow_payload.operation,
            &workflow_payload.rendered_payload,
        );
        let runtime = self.dispatch_runtime(
            uses_bundled_verify,
            uses_accelerator,
            accelerator_runtimes.as_ref(),
            worker_id,
        )?;
        let acquisition = acquire_lease_with_retry(
            &self.control_plane,
            NewLease {
                ticket_id: ticket.id,
                worker_id,
                ttl: time_duration(self.options.timing.lease_ttl)?,
                now: self.control_plane.clock().now(),
            },
        )
        .await?;
        let lease = match acquisition {
            LeaseAcquireOutcome::Acquired(lease) => lease,
            // Only capacity saturation defers the spawn: the worker may gain
            // capacity later. A ticket that is not ready or a worker that is
            // ineligible is a loud error with the legacy classification,
            // never a silent deferral loop.
            LeaseAcquireOutcome::CapacityFull(_) => {
                return Ok(SpawnOutcome::CapacityDeferred);
            }
            rejection => {
                return match rejection.into_lease_result() {
                    Err(error) => Err(error),
                    Ok(_) => Err(VoomError::Internal(
                        "lease acquisition reported no lease".to_owned(),
                    )),
                };
            }
        };
        let identity = DispatchIdentity {
            ticket_id: ticket.id,
            worker_id,
            lease_id: lease.id,
            operation: workflow_payload.operation,
        };
        self.start_dispatch(state, ticket, workflow_payload, runtime, identity);
        Ok(SpawnOutcome::Spawned(recovery_tokens))
    }

    /// Hold an owner-node ticket for its agent, or fail it when no worker that node has
    /// declared could run it. `None` for a ticket the bundled executor dispatches itself.
    async fn owner_node_outcome(
        &self,
        state: &mut RunLoopState,
        ticket: &Ticket,
        workflow_payload: &WorkflowTicketPayload,
    ) -> Result<Option<SpawnOutcome>, VoomError> {
        if let Some(lack) = self.owner_node_lack(ticket).await? {
            let source = VoomError::NoEligibleWorker(format!(
                "ticket {}: no worker declared by its owner node can {lack}",
                ticket.id
            ));
            match self
                .record_selection_failure(state, ticket.id, workflow_payload.operation, source)
                .await
            {
                // The ticket changed since it was read, so a worker may have it: hold it.
                Err(VoomError::Conflict(_)) => {}
                outcome => return outcome.map(Some),
            }
        }
        let held = node_local_dispatch_outcome(state, ticket.id, workflow_payload);
        if held.is_none()
            && workflow_payload.operation.is_node_local_media_dispatch()
            && self.ticket_job_cancelled(ticket).await?
        {
            // A cancelled job keeps a media ticket that has no envelope `ready`
            // instead of failing it, so no worker may be offered it.
            return Ok(Some(SpawnOutcome::JobCancelled));
        }
        Ok(held)
    }

    async fn ticket_job_cancelled(&self, ticket: &Ticket) -> Result<bool, VoomError> {
        let Some(job_id) = ticket.job_id else {
            return Ok(false);
        };
        let job = self.control_plane.jobs().get(job_id).await?;
        Ok(job.is_some_and(|job| job.state == JobState::Cancelled))
    }

    /// What no worker that an owner-node transcode's node has ever declared can do, or `None`
    /// when one could run it.
    ///
    /// Retired workers count: a suitable worker that is only offline can come back, and
    /// the ticket waits for it (ADR 0159). Which quality metrics a worker has is known once it
    /// was ready, so a current one that is still starting counts too (ADR 0176). Any other ticket, and one whose requirement or
    /// owner cannot be derived, is left to the path that already reports its failure.
    async fn owner_node_lack(&self, ticket: &Ticket) -> Result<Option<String>, VoomError> {
        let Some(requirement) = owner_node_requirement(&ticket.kind, &ticket.payload) else {
            return Ok(None);
        };
        let Some(root_id) = ticket
            .payload
            .pointer("/rendered_payload/media_dispatch/output/storage_root_id")
            .and_then(serde_json::Value::as_u64)
        else {
            return Ok(None);
        };
        let Some(owner) = self
            .control_plane
            .libraries()
            .get_library_root(StorageRootId(root_id))
            .await?
            .and_then(|root| root.owner_node_id)
        else {
            return Ok(None);
        };
        let workers = self.control_plane.workers();
        let owned = workers
            .list_by_node(owner)
            .await?
            .into_iter()
            .map(|worker| (worker.id, worker.status))
            .collect::<HashMap<_, _>>();
        let history = workers
            .operation_capability_history(&TicketOperation::from(OperationKind::TranscodeVideo))
            .await?;
        let suitable = history
            .into_iter()
            .filter(|capability| owned.contains_key(&capability.worker_id))
            .filter_map(|capability| {
                let candidate = WorkerOperationCandidate {
                    worker_id: capability.worker_id,
                    active_leases: 0,
                    max_parallel: 0,
                    hardware: capability.hardware,
                    capability_extra: vec![capability.extra],
                };
                (compatible_assignment(&candidate, Some(&requirement), &HashSet::new())
                    != CandidateCompatibility::Incompatible)
                    .then_some(candidate)
            })
            .collect::<Vec<_>>();
        if suitable.is_empty() {
            return Ok(Some("run this transcode".to_owned()));
        }
        let Some(metric) = ticket
            .payload
            .get("rendered_payload")
            .and_then(wanted_quality_metric)
        else {
            return Ok(None);
        };
        let measurable = suitable.iter().any(|candidate| {
            match metric_proof(&candidate.capability_extra, metric) {
                MetricProof::Proven => true,
                MetricProof::Missing => false,
                MetricProof::Unknown => {
                    owned.get(&candidate.worker_id) != Some(&WorkerStatus::Retired)
                }
            }
        });
        Ok((!measurable).then(|| {
            format!(
                "run this transcode and measure its quality target with {}",
                metric.as_str()
            )
        }))
    }

    /// Record a worker-selection failure on its still-unleased ticket and map
    /// the writer's outcome. A job cancelled before the record (#937) writes
    /// nothing and stops the run instead of counting a failure.
    async fn record_selection_failure(
        &self,
        state: &mut RunLoopState,
        ticket_id: TicketId,
        operation: OperationKind,
        source: VoomError,
    ) -> Result<SpawnOutcome, VoomError> {
        let class = selector_failure_class(&source)?;
        #[cfg(test)]
        if let Some(sync) = &self.options.pre_lease_record_sync {
            sync.observed.notify_one();
            sync.resume.notified().await;
        }
        let outcome = self
            .control_plane
            .record_pre_lease_ticket_failure(ticket_id, class, self.control_plane.clock().now())
            .await?;
        if matches!(outcome, PreLeaseFailureOutcome::JobCancelled { .. }) {
            return Ok(SpawnOutcome::JobCancelled);
        }
        state.summary.failure_count += 1;
        // Node-local settlement re-reads every failed media row and would replace
        // this cause with a generic one; the row is already folded into the run.
        state.summary.record_failure(operation, class);
        state.node_local_settled.insert(ticket_id);
        Ok(SpawnOutcome::PreLeaseTerminal(source))
    }

    /// Fail an undecodable ready ticket terminally without a lease (#956,
    /// ADR 0149) so the rest of its batch keeps dispatching (#957).
    async fn settle_undecodable_ticket(
        &self,
        state: &mut RunLoopState,
        invocation: &RunInvocation<'_>,
        ticket_id: TicketId,
        decode: &VoomError,
    ) -> Result<SpawnOutcome, VoomError> {
        #[cfg(test)]
        if let Some(sync) = &self.options.pre_lease_record_sync {
            sync.observed.notify_one();
            sync.resume.notified().await;
        }
        let outcome = self
            .control_plane
            .fail_undecodable_workflow_ticket(
                invocation.job_id,
                invocation.workflow_id,
                ticket_id,
                self.control_plane.clock().now(),
            )
            .await?;
        match outcome {
            UndecodableTicketOutcome::JobCancelled { .. } => return Ok(SpawnOutcome::JobCancelled),
            UndecodableTicketOutcome::Failed { .. } => state.summary.failure_count += 1,
            UndecodableTicketOutcome::AlreadyFailed { .. } => {}
        }
        // Node-local settlement re-reads terminal media rows by their stored
        // operation and decodes them; this row is already folded into the run.
        state.node_local_settled.insert(ticket_id);
        Ok(SpawnOutcome::PreLeaseTerminal(
            VoomError::MalformedTicketPayload(format!("workflow ticket {ticket_id}: {decode}")),
        ))
    }

    /// Poll the node-locally dispatched media tickets (ADR 0075) and settle
    /// their durable outcomes into the run.
    ///
    /// The executor holds no lease for these tickets: the storage owner's
    /// agent drives the fenced remote-lease flow, so their completion is
    /// observed here rather than arriving through a dispatch task. A succeeded
    /// ticket expands exactly as a locally dispatched one would; a failed one
    /// keeps its recorded failure class and follows the run's failure mode.
    ///
    /// `SettlementMode::CountOnly` records outcomes without expanding: once the
    /// job is terminal its children could never lease (issue #971).
    ///
    /// Returns whether the pass folded at least one newly terminal ticket into
    /// the run, so the caller can re-evaluate a `workflow_finished` read the
    /// settlement may have invalidated by expanding one.
    pub(super) async fn settle_node_local_completions(
        &self,
        state: &mut RunLoopState,
        invocation: &RunInvocation<'_>,
        mode: SettlementMode,
    ) -> Result<bool, VoomError> {
        // Settlement is driven off durable state, not just the outstanding
        // map: an agent can complete a ticket between observation windows —
        // before the executor ever observed it `ready` — and its expansion
        // children must still run. Candidates are therefore the union of the
        // outstanding map and every terminal media ticket durably recorded
        // for this workflow; `node_local_settled` folds each in exactly once.
        // Ordered, so the failure a run reports first does not vary between runs.
        let mut candidate_ids: BTreeSet<TicketId> =
            state.node_local_outstanding.keys().copied().collect();
        for (ticket_id, _, _) in self
            .control_plane
            .tickets()
            .terminal_workflow_media_tickets(invocation.job_id, invocation.workflow_id)
            .await?
        {
            candidate_ids.insert(ticket_id);
        }

        let mut settled_any = false;
        // A dispatch task records its ticket's end before the run loop joins it. The
        // join counts that ticket, unless the run is over and will not join again.
        let awaiting_join: HashSet<TicketId> = match mode {
            SettlementMode::Expand => state
                .active_identities
                .values()
                .map(|identity| identity.ticket_id)
                .collect(),
            SettlementMode::CountOnly => HashSet::new(),
        };
        for ticket_id in candidate_ids {
            if state.node_local_settled.contains(&ticket_id) || awaiting_join.contains(&ticket_id) {
                continue;
            }
            let Some(ticket) = self.control_plane.tickets().get(ticket_id).await? else {
                state.node_local_outstanding.remove(&ticket_id);
                continue;
            };
            if !matches!(ticket.state, TicketState::Succeeded | TicketState::Failed) {
                // Still awaiting its storage owner's agent.
                continue;
            }
            let operation = match state.node_local_outstanding.remove(&ticket_id) {
                Some(operation) => operation,
                None => parse_payload(&ticket)?.operation,
            };
            state.node_local_settled.insert(ticket_id);
            settled_any = true;
            let counted = state.attempt_counted.contains(&ticket_id);
            match ticket.state {
                TicketState::Succeeded => {
                    if !counted {
                        state.summary.record_success(operation);
                    }
                    if mode == SettlementMode::Expand {
                        self.expand_successful_ticket(
                            invocation.plan,
                            invocation.workflow_id,
                            invocation.job_id,
                            ticket_id,
                        )
                        .await?;
                    }
                }
                TicketState::Failed => {
                    let (class, source) = recorded_failure_error(
                        &format!("node-locally dispatched {operation:?} ticket {ticket_id} failed"),
                        self.control_plane
                            .recorded_ticket_failure(ticket_id)
                            .await?,
                    );
                    if !counted {
                        state.summary.record_failure(operation, class);
                    }
                    record_terminal_dispatch_failure(state, source, invocation.failure_mode, false);
                }
                TicketState::Pending | TicketState::Ready | TicketState::Leased => {}
            }
        }
        Ok(settled_any)
    }

    fn dispatch_runtime(
        &self,
        uses_bundled_verify: bool,
        uses_accelerator: bool,
        accelerator_runtimes: Option<&WorkerRuntimeRegistry>,
        worker_id: WorkerId,
    ) -> Result<Option<WorkerRuntime>, VoomError> {
        if uses_bundled_verify {
            return Ok(None);
        }
        let runtimes = if uses_accelerator {
            accelerator_runtimes.ok_or_else(|| {
                VoomError::Internal(
                    "accelerator candidate projection omitted live runtimes".to_owned(),
                )
            })?
        } else {
            &self.runtimes
        };
        runtimes.get(worker_id).map(Some)
    }

    pub(super) async fn process_joined_dispatch(
        &self,
        joined: Result<DispatchOutcome, tokio::task::JoinError>,
        identity: DispatchIdentity,
        invocation: &RunInvocation<'_>,
        state: &mut RunLoopState,
    ) {
        match joined {
            Ok(outcome) => {
                self.process_dispatch_outcome(outcome, identity, invocation, state)
                    .await;
            }
            Err(error) => {
                self.process_dispatch_join_error(error, identity, invocation, state)
                    .await;
            }
        }
    }

    async fn process_dispatch_outcome(
        &self,
        outcome: DispatchOutcome,
        identity: DispatchIdentity,
        invocation: &RunInvocation<'_>,
        state: &mut RunLoopState,
    ) {
        if outcome.ticket_id != identity.ticket_id
            || outcome.worker_id != identity.worker_id
            || outcome.operation != identity.operation
        {
            state.record_fatal_error(VoomError::Internal(format!(
                "workflow dispatch identity mismatch: registered {identity:?}, \
                 returned ticket {}, worker {}, operation {:?}",
                outcome.ticket_id, outcome.worker_id, outcome.operation
            )));
            return;
        }
        match outcome.terminal {
            DispatchTerminal::Success => {
                state.node_local_settled.insert(identity.ticket_id);
                state.summary.record_success(identity.operation);
                if let Err(source) = self
                    .expand_successful_ticket(
                        invocation.plan,
                        invocation.workflow_id,
                        invocation.job_id,
                        identity.ticket_id,
                    )
                    .await
                {
                    state.record_fatal_error(source);
                }
            }
            DispatchTerminal::Failure { source } => {
                self.process_dispatch_failure(identity, source, invocation, state, false)
                    .await;
            }
        }
    }

    async fn process_dispatch_join_error(
        &self,
        error: tokio::task::JoinError,
        identity: DispatchIdentity,
        invocation: &RunInvocation<'_>,
        state: &mut RunLoopState,
    ) {
        let lifecycle_fatal = error.is_cancelled();
        let source = VoomError::WorkerCrash(format!(
            "workflow dispatch task {} failed for ticket {}, worker {}, lease {}, \
             operation {:?}: {error}",
            error.id(),
            identity.ticket_id,
            identity.worker_id,
            identity.lease_id,
            identity.operation
        ));
        if let Err(transition) = fail_lease_with_retry(
            &self.control_plane,
            identity.lease_id,
            source.to_string(),
            FailureClass::WorkerCrash,
        )
        .await
        {
            state
                .summary
                .record_failure(identity.operation, FailureClass::WorkerCrash);
            state.record_fatal_error(join_cleanup_failure(&source, transition, identity));
            return;
        }
        self.process_dispatch_failure(identity, source, invocation, state, lifecycle_fatal)
            .await;
    }

    async fn process_dispatch_failure(
        &self,
        identity: DispatchIdentity,
        source: VoomError,
        invocation: &RunInvocation<'_>,
        state: &mut RunLoopState,
        lifecycle_fatal: bool,
    ) {
        let fallback_class = failure_class_for_error(&source);
        let class = match self
            .resolved_ticket_failure_class(identity.ticket_id, fallback_class)
            .await
        {
            Ok(class) => class,
            Err(error) => {
                state
                    .summary
                    .record_failure(identity.operation, fallback_class);
                super::log_dropped_failure(&error, &source);
                state.record_fatal_error(error);
                return;
            }
        };
        state.summary.record_failure(identity.operation, class);
        let ticket = match self.control_plane.tickets().get(identity.ticket_id).await {
            Ok(ticket) => ticket,
            Err(error) => {
                super::log_dropped_failure(&error, &source);
                state.record_fatal_error(error);
                return;
            }
        };
        let Some(ticket) = ticket else {
            let error = VoomError::NotFound(format!(
                "ticket {} vanished after dispatch failure",
                identity.ticket_id
            ));
            super::log_dropped_failure(&error, &source);
            state.record_fatal_error(error);
            return;
        };
        if ticket.state == TicketState::Failed {
            state.node_local_settled.insert(identity.ticket_id);
            record_terminal_dispatch_failure(
                state,
                source,
                invocation.failure_mode,
                lifecycle_fatal,
            );
        } else if lifecycle_fatal {
            state.record_fatal_error(source);
        }
    }

    async fn resolved_ticket_failure_class(
        &self,
        ticket_id: TicketId,
        fallback: FailureClass,
    ) -> Result<FailureClass, VoomError> {
        Ok(self
            .ticket_failure_class(ticket_id)
            .await?
            .unwrap_or(fallback))
    }

    async fn candidate_workers(
        &self,
        operation: OperationKind,
        payload: &serde_json::Value,
        reservations: &HashMap<WorkerId, u32>,
        history: &mut HashMap<String, Vec<String>>,
        accelerator_runtimes: &mut Option<WorkerRuntimeRegistry>,
    ) -> Result<ProjectedCandidates, VoomError> {
        let candidates = self
            .control_plane
            .workers()
            .operation_candidates(&TicketOperation::from(operation))
            .await?;
        let requirement = video_hardware_requirement(operation, payload)?;
        let device_bound = requires_accelerator(requirement.as_ref());
        if device_bound && accelerator_runtimes.is_none() {
            *accelerator_runtimes = Some(self.control_plane.live_policy_runtime_registry().await?);
        }
        let metric = wanted_quality_metric(payload);
        let conflicts = conflicting_accelerator_tokens(&candidates);
        let mut workers = Vec::new();
        let mut assignments = HashMap::new();
        for candidate in candidates {
            if device_bound
                && !accelerator_runtimes
                    .as_ref()
                    .is_some_and(|runtimes| runtimes.contains(candidate.worker_id))
            {
                continue;
            }
            if metric.is_some_and(|metric| {
                metric_proof(&candidate.capability_extra, metric) != MetricProof::Proven
            }) {
                continue;
            }
            let assignment =
                match compatible_assignment(&candidate, requirement.as_ref(), &conflicts) {
                    CandidateCompatibility::Incompatible => continue,
                    CandidateCompatibility::Compatible(assignment) => assignment,
                };
            if let Some(assignment) = assignment {
                assignments.insert(candidate.worker_id, assignment);
            }
            workers.push(WorkerView {
                worker_id: candidate.worker_id,
                supports: vec![operation],
                active_leases: candidate
                    .active_leases
                    .max(reservations.get(&candidate.worker_id).copied().unwrap_or(0)),
                max_parallel: candidate.max_parallel,
            });
        }
        let recovery_tokens = self
            .historical_accelerator_tokens(operation, requirement.as_ref(), metric, history)
            .await?
            .into_iter()
            .filter(|token| !conflicts.contains(token))
            .collect::<Vec<_>>();
        let unavailable_tokens = if workers.is_empty() {
            recovery_tokens.clone()
        } else {
            Vec::new()
        };
        Ok(ProjectedCandidates {
            workers,
            assignments,
            unavailable_tokens,
            recovery_tokens,
        })
    }

    async fn historical_accelerator_tokens(
        &self,
        operation: OperationKind,
        requirement: Option<&VideoHardwareRequirement>,
        metric: Option<QualityMetric>,
        history: &mut HashMap<String, Vec<String>>,
    ) -> Result<Vec<String>, VoomError> {
        let Some(requirement) = requirement else {
            return Ok(Vec::new());
        };
        if matches!(requirement, VideoHardwareRequirement::Software(_)) {
            return Ok(Vec::new());
        }
        let cache_key = serde_json::to_string(&(requirement, metric))
            .map_err(|error| VoomError::Internal(format!("serialize requirement: {error}")))?;
        if let Some(tokens) = history.get(&cache_key) {
            return Ok(tokens.clone());
        }
        let capabilities = self
            .control_plane
            .workers()
            .operation_capability_history(&TicketOperation::from(operation))
            .await?;
        let mut tokens = Vec::new();
        for capability in capabilities {
            if metric.is_some_and(|metric| {
                metric_proof(std::slice::from_ref(&capability.extra), metric)
                    == MetricProof::Missing
            }) {
                continue;
            }
            // A historical row written by a build that knew a backend this one does
            // not must not make the whole token lookup fail.
            let descriptor = match historical_accelerator_descriptor(&capability) {
                Ok(Some(descriptor)) => descriptor,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "skipping historical capability with an unreadable accelerator descriptor"
                    );
                    continue;
                }
            };
            let hardware_token = descriptor.hardware_token();
            let compatible = historical_descriptor_matches(requirement, &descriptor);
            if compatible {
                tokens.push(hardware_token);
            }
        }
        tokens.sort();
        tokens.dedup();
        history.insert(cache_key, tokens.clone());
        Ok(tokens)
    }
}

/// Whether a historical descriptor satisfies the requirement; the projection of
/// recovery tokens must agree with live selection on every match rule.
fn historical_descriptor_matches(
    requirement: &VideoHardwareRequirement,
    descriptor: &VideoAcceleratorDescriptor,
) -> bool {
    match (requirement, descriptor) {
        (
            VideoHardwareRequirement::Nvidia(required),
            VideoAcceleratorDescriptor::Nvidia(device),
        ) => {
            device.encoders.contains(&required.encoder)
                && nvidia_encode_format_proven(required, device)
                && required
                    .decoder
                    .as_ref()
                    .is_none_or(|decoder| device.decoders.contains(decoder))
        }
        (VideoHardwareRequirement::Vaapi(required), VideoAcceleratorDescriptor::Vaapi(device)) => {
            device.encoders.contains(&required.encoder)
                && vaapi_encode_format_proven(required, device)
                && required
                    .decoder
                    .as_ref()
                    .is_none_or(|decoder| device.decoders.contains(decoder))
        }
        (
            VideoHardwareRequirement::VideoToolbox(required),
            VideoAcceleratorDescriptor::VideoToolbox(device),
        ) => {
            device.encoders.contains(&required.encoder)
                && required
                    .decoder
                    .as_ref()
                    .is_none_or(|decoder| videotoolbox_decoder_matches(&device.decoders, decoder))
        }
        (
            VideoHardwareRequirement::Software(_)
            | VideoHardwareRequirement::Nvidia(_)
            | VideoHardwareRequirement::Vaapi(_)
            | VideoHardwareRequirement::VideoToolbox(_),
            _,
        ) => false,
    }
}

fn join_cleanup_failure(
    source: &VoomError,
    transition: VoomError,
    identity: DispatchIdentity,
) -> VoomError {
    let context = format!(
        "{source}; failing lease {} for ticket {}, worker {}, operation {:?} also failed",
        identity.lease_id, identity.ticket_id, identity.worker_id, identity.operation
    );
    match transition {
        VoomError::Database {
            message,
            source: database_source,
        } => VoomError::Database {
            message: format!("{context}: database error: {message}"),
            source: database_source,
        },
        transition => VoomError::Internal(format!("{context}: {transition}")),
    }
}

fn apply_hardware_assignment(
    payload: &mut serde_json::Value,
    assignment: Option<&VideoHardwareAssignment>,
    recovery_tokens: &mut Vec<String>,
) -> Result<bool, VoomError> {
    let Some(assignment) = assignment else {
        return Ok(false);
    };
    let hardware_token = match assignment {
        VideoHardwareAssignment::Nvidia(nvidia) => nvidia.hardware_token.clone(),
        VideoHardwareAssignment::Vaapi(vaapi) => vaapi.hardware_token.clone(),
        VideoHardwareAssignment::VideoToolbox(videotoolbox) => videotoolbox.hardware_token.clone(),
        VideoHardwareAssignment::Software(_) => {
            return Err(VoomError::Internal(
                "software dispatch unexpectedly carried a hardware assignment".to_owned(),
            ));
        }
    };
    recovery_tokens.push(hardware_token);
    recovery_tokens.sort();
    recovery_tokens.dedup();
    payload["hardware_assignment"] = serde_json::to_value(assignment)
        .map_err(|error| VoomError::Internal(format!("serialize hardware assignment: {error}")))?;
    Ok(true)
}

struct ProjectedCandidates {
    workers: Vec<WorkerView>,
    assignments: HashMap<WorkerId, VideoHardwareAssignment>,
    unavailable_tokens: Vec<String>,
    recovery_tokens: Vec<String>,
}

fn conflicting_accelerator_tokens(candidates: &[WorkerOperationCandidate]) -> HashSet<String> {
    let mut capacities = HashMap::new();
    let mut conflicts = HashSet::new();
    for candidate in candidates {
        // Same rule as `compatible_assignment`: an unreadable descriptor drops that
        // one candidate out of the conflict survey rather than failing the survey.
        let descriptor = match candidate_accelerator_descriptor(candidate) {
            Ok(Some(descriptor)) => descriptor,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(
                    worker_id = candidate.worker_id.0,
                    %error,
                    "skipping candidate with an unreadable accelerator descriptor"
                );
                continue;
            }
        };
        let token = descriptor.hardware_token();
        if let Some(capacity) = capacities.insert(token.clone(), descriptor.max_sessions())
            && capacity != descriptor.max_sessions()
        {
            conflicts.insert(token);
        }
    }
    conflicts
}

fn increment_reservation(reservations: &mut HashMap<WorkerId, u32>, worker_id: WorkerId) {
    *reservations.entry(worker_id).or_default() += 1;
}

/// The ADR 0075 routing gate: an envelope-bearing byte-touching ticket
/// executes ONLY through its storage owner's agent via the remote-lease flow.
/// The bundled executor never leases or pushes it, so no candidate projection,
/// accelerator reservation, or local runtime applies; the ticket stays `ready`
/// until an agent takes it. Tickets still rendered without the
/// `media_dispatch` object keep the pre-ADR-0075 path until the payload
/// renderers flip.
fn node_local_dispatch_outcome(
    state: &mut RunLoopState,
    ticket_id: TicketId,
    workflow_payload: &WorkflowTicketPayload,
) -> Option<SpawnOutcome> {
    if !workflow_payload.operation.is_node_local_media_dispatch()
        || workflow_payload
            .rendered_payload
            .get("media_dispatch")
            .is_none()
    {
        return None;
    }
    state
        .node_local_outstanding
        .insert(ticket_id, workflow_payload.operation);
    Some(SpawnOutcome::NodeLocalDispatched)
}

pub(super) fn record_terminal_dispatch_failure(
    state: &mut RunLoopState,
    source: VoomError,
    failure_mode: RunFailureMode,
    lifecycle_fatal: bool,
) {
    if lifecycle_fatal || failure_mode == RunFailureMode::AbortJob {
        state.record_fatal_error(source);
    } else {
        state.record_isolated_error(source);
    }
}

pub(super) fn decrement_reservation(
    reservations: &mut HashMap<WorkerId, u32>,
    worker_id: WorkerId,
) {
    if let Some(count) = reservations.get_mut(&worker_id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            reservations.remove(&worker_id);
        }
    }
}

fn all_candidates_at_capacity(candidates: &[WorkerView]) -> bool {
    !candidates.is_empty()
        && candidates
            .iter()
            .all(|candidate| candidate.active_leases >= candidate.max_parallel)
}

#[cfg(test)]
#[path = "spawn_test.rs"]
mod tests;
