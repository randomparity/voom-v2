//! Remote lease completion: success path and complete-evidence validation.

use serde_json::Value as JsonValue;
use voom_core::{FailureClass, NodeId, VoomError, WorkerId};
use voom_store::StoreTx;
use voom_store::repo::execution::remote_idempotency::{
    IdempotencyOutcome, RemoteIdempotencyInput, RemoteMutationReplay,
};
use voom_store::repo::execution::tickets::Ticket;
use voom_store::repo::media::artifact_access_plans::{
    ArtifactAccessPlan, ArtifactAccessPlanStatus,
};

use crate::ControlPlane;
use crate::cases::commit_tx;
use crate::cases::execution::remote_execution::{
    RemoteCompleteInput, RemoteCompleteOutcome, ReplayRoute, ValidatedArtifactAccess,
    decode_replay, is_remote_replayable_error, remote_error_message, route_lease_complete,
};
use crate::cases::media::score_quality::{ReceivedScores, is_score};

impl ControlPlane {
    /// Complete a held remote lease successfully.
    ///
    /// # Errors
    /// Returns authentication, idempotency, ownership, artifact validation,
    /// or lease-release errors.
    pub async fn remote_complete(
        &self,
        input: RemoteCompleteInput,
    ) -> Result<RemoteCompleteOutcome, VoomError> {
        let now = self.clock().now();
        let route_key = route_lease_complete(input.lease_id);
        let mut tx = self
            .begin_authenticated_remote_tx("complete: remote_complete", input.node_id, &input.token)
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

        let replay_input = RemoteIdempotencyInput {
            node_id: input.node_id,
            route_key: route_key.clone(),
            worker_id: Some(input.worker_id),
            idempotency_key: replay_key.clone(),
            request_hash: input.request_hash.clone(),
            created_at: now,
        };
        if let Some(replay) = self
            .remote_idempotency()
            .lookup_replay_in_tx(&mut tx, &replay_input)
            .await?
        {
            return self
                .finish_replay_in_tx(tx, input.replay_slot(), replay, |data| {
                    decode_replay::<RemoteCompleteOutcome>(data, "remote complete")
                })
                .await;
        }

        if let Err(err) =
            super::recover::validate_remote_node_live(&auth, input.node_id, now, false)
        {
            self.remote_idempotency()
                .reserve_or_replay_in_tx(&mut tx, replay_input.clone())
                .await?;
            self.complete_remote_error_in_tx(
                &mut tx,
                input.node_id,
                &route_key,
                Some(input.worker_id),
                &replay_key,
                &err,
            )
            .await?;
            commit_tx(tx).await?;
            return Err(err);
        }

        let prepared = match self.remote_complete_preflight_in_tx(&mut tx, &input).await {
            Ok(prepared) => prepared,
            Err(err) => {
                if !is_remote_replayable_error(&err) {
                    return Err(err);
                }
                self.remote_idempotency()
                    .reserve_or_replay_in_tx(&mut tx, replay_input.clone())
                    .await?;
                self.complete_remote_error_in_tx(
                    &mut tx,
                    input.node_id,
                    &route_key,
                    Some(input.worker_id),
                    &replay_key,
                    &err,
                )
                .await?;
                commit_tx(tx).await?;
                return Err(err);
            }
        };

        self.remote_complete_after_preflight(tx, input, prepared, replay_input, now)
            .await
    }

    async fn remote_complete_after_preflight(
        &self,
        mut tx: StoreTx<'_>,
        input: RemoteCompleteInput,
        prepared: RemoteCompletePrepared,
        replay_input: RemoteIdempotencyInput,
        now: time::OffsetDateTime,
    ) -> Result<RemoteCompleteOutcome, VoomError> {
        let route_key = replay_input.route_key.clone();
        let lease = self
            .leases()
            .get_held_for_worker_in_tx(&mut tx, input.lease_id, input.worker_id)
            .await?;
        let ticket = self
            .tickets()
            .get_in_tx(&mut tx, lease.ticket_id)
            .await?
            .ok_or_else(|| VoomError::database("held completion ticket disappeared".to_owned()))?;
        if let Some(pending) =
            crate::artifact::publication::stage_in_tx(self, &mut tx, &input, &ticket, now).await?
        {
            commit_tx(tx).await?;
            return pending.wait(self).await;
        }
        match self
            .remote_idempotency()
            .reserve_or_replay_in_tx(&mut tx, replay_input)
            .await?
        {
            IdempotencyOutcome::Reserved => {}
            IdempotencyOutcome::Replay(_) => {
                return Err(VoomError::Conflict(
                    "completion changed while held".to_owned(),
                ));
            }
        }
        let outcome = self
            .remote_complete_mutation_in_tx(&mut tx, &input, &route_key, prepared, now)
            .await?;
        commit_tx(tx).await?;
        Ok(outcome)
    }

    pub(super) async fn remote_complete_preflight_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteCompleteInput,
    ) -> Result<RemoteCompletePrepared, VoomError> {
        let worker = self
            .workers()
            .node_owned_worker_in_tx(tx, input.worker_id, input.node_id)
            .await?;
        super::recover::require_remote_worker(&worker)?;
        let lease = self
            .leases()
            .get_held_for_worker_in_tx(tx, input.lease_id, input.worker_id)
            .await?;
        let plan = self
            .artifact_access_plans()
            .get_by_lease_in_tx(tx, input.lease_id)
            .await?
            .ok_or_else(|| {
                VoomError::Conflict(format!(
                    "remote complete rejected: lease {} has no artifact access plan",
                    input.lease_id
                ))
            })?;
        let evidence = validated_artifact_complete_evidence(&input.result, &plan)?;
        let ticket = self
            .tickets()
            .get_in_tx(tx, lease.ticket_id)
            .await?
            .ok_or_else(|| VoomError::database("held completion ticket disappeared".to_owned()))?;
        self.require_dispatched_assignment_in_tx(tx, input, &ticket)
            .await?;
        let scores = if is_score(&ticket.kind) {
            let offered = self.scorers_of_worker_in_tx(tx, input.worker_id).await?;
            Some(ReceivedScores::new(&ticket, &offered, &input.result)?)
        } else {
            None
        };
        Ok(RemoteCompletePrepared {
            plan_id: plan.id,
            evidence,
            scores,
        })
    }

    /// The result must repeat the hardware assignment that was dispatched, or none
    /// when none was (ADR 0049 §7).
    async fn require_dispatched_assignment_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteCompleteInput,
        ticket: &Ticket,
    ) -> Result<(), VoomError> {
        let sent = self
            .dispatched_assignment_in_tx(tx, input.worker_id, &ticket.kind, &ticket.payload)
            .await?;
        let sent = serde_json::to_value(sent).map_err(|error| {
            VoomError::Internal(format!("serialize hardware assignment: {error}"))
        })?;
        let reported = &input.result["hardware_assignment"];
        if *reported != sent {
            return Err(VoomError::Conflict(format!(
                "remote complete rejected: reported hardware assignment {reported} does not \
                 match the dispatched {sent}"
            )));
        }
        Ok(())
    }

    async fn remote_complete_mutation_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: &RemoteCompleteInput,
        route_key: &str,
        prepared: RemoteCompletePrepared,
        now: time::OffsetDateTime,
    ) -> Result<RemoteCompleteOutcome, VoomError> {
        let consumed = self
            .artifact_access_plans()
            .mark_status_in_tx(
                tx,
                prepared.plan_id,
                ArtifactAccessPlanStatus::Consumed,
                Some("worker validated artifact access".to_owned()),
                prepared.evidence,
                now,
            )
            .await?;
        let released = self
            .release_lease_in_tx(tx, input.lease_id, input.result.clone(), now)
            .await?;
        if let Some(scores) = prepared.scores {
            scores.store_in_tx(self, tx, released.ticket_id).await?;
            self.settle_quality_check_in_tx(tx, released.ticket_id)
                .await?;
        }
        let outcome = RemoteCompleteOutcome {
            lease_id: released.id,
            ticket_id: released.ticket_id,
            worker_id: released.worker_id,
            artifact_access_plan: super::acquire::remote_plan(&consumed),
        };
        self.complete_remote_ok_in_tx(
            tx,
            input.node_id,
            route_key,
            Some(input.worker_id),
            &super::incarnation_replay_key(input.incarnation_id, &input.idempotency_key),
            &outcome,
        )
        .await?;
        Ok(outcome)
    }

    pub(crate) async fn complete_remote_ok_in_tx<T>(
        &self,
        tx: &mut StoreTx<'_>,
        node_id: NodeId,
        route_key: &str,
        worker_id: Option<WorkerId>,
        idempotency_key: &str,
        outcome: &T,
    ) -> Result<(), VoomError>
    where
        T: serde::Serialize,
    {
        self.remote_idempotency()
            .complete_in_tx(
                tx,
                node_id,
                route_key,
                worker_id,
                idempotency_key,
                RemoteMutationReplay::Ok {
                    data: serde_json::to_value(outcome).map_err(|e| {
                        VoomError::Internal(format!("remote replay serialization: {e}"))
                    })?,
                },
            )
            .await
    }

    pub(crate) async fn complete_remote_error_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node_id: NodeId,
        route_key: &str,
        worker_id: Option<WorkerId>,
        idempotency_key: &str,
        err: &VoomError,
    ) -> Result<(), VoomError> {
        self.remote_idempotency()
            .complete_in_tx(
                tx,
                node_id,
                route_key,
                worker_id,
                idempotency_key,
                RemoteMutationReplay::Error {
                    code: err.code().to_owned(),
                    message: remote_error_message(err),
                },
            )
            .await
    }
}

pub(super) struct RemoteCompletePrepared {
    plan_id: u64,
    evidence: JsonValue,
    /// Only a `score_quality` ticket has them.
    scores: Option<ReceivedScores>,
}

pub(super) fn artifact_failure_status(
    class: FailureClass,
    reason: &str,
) -> ArtifactAccessPlanStatus {
    if matches!(
        class,
        FailureClass::WorkerTimeout
            | FailureClass::WorkerCrash
            | FailureClass::ProgressTimeout
            | FailureClass::ExternalSystemUnavailable
            | FailureClass::ExternalSystemRateLimited
            | FailureClass::BackupFailure
            | FailureClass::CommitFailure
    ) {
        return ArtifactAccessPlanStatus::Failed;
    }

    let reason = reason.to_ascii_lowercase();
    if matches!(
        class,
        FailureClass::ArtifactUnavailable
            | FailureClass::ArtifactChecksumMismatch
            | FailureClass::MalformedWorkerResult
            | FailureClass::WorkerConfigInvalid
            | FailureClass::MissingCapability
    ) || reason.contains("artifact")
        || reason.contains("access mode")
        || reason.contains("selected mode")
    {
        ArtifactAccessPlanStatus::Rejected
    } else {
        ArtifactAccessPlanStatus::Failed
    }
}

pub(crate) fn validated_artifact_complete_evidence(
    result: &JsonValue,
    plan: &ArtifactAccessPlan,
) -> Result<JsonValue, VoomError> {
    let echo = result.get("artifact_access").ok_or_else(|| {
        VoomError::Conflict(
            "remote complete rejected: artifact access validation missing".to_owned(),
        )
    })?;
    // Exact typed consumption evidence: unknown fields are rejected before
    // any agreement check (issue #479, ADR 0073).
    let evidence: ValidatedArtifactAccess = serde_json::from_value(echo.clone()).map_err(|e| {
        VoomError::Conflict(format!(
            "remote complete rejected: echoed artifact access is not exact consumption \
                 evidence: {e}"
        ))
    })?;
    if !evidence.validated {
        return Err(VoomError::Conflict(
            "remote complete rejected: artifact access validation missing".to_owned(),
        ));
    }
    // The echo must agree with the persisted owner-local proof (ADR 0071):
    // byte-work plans require the same owner and an equal evidence value;
    // declaration-free plans must not claim either.
    match (&plan.access_evidence, plan.owner_node_id) {
        (Some(expected), Some(owner)) => {
            if evidence.owner_node_id != Some(owner.0) {
                return Err(VoomError::Conflict(format!(
                    "remote complete rejected: echoed artifact access owner {:?} \
                     does not match selected plan owner {}",
                    evidence.owner_node_id, owner.0
                )));
            }
            if evidence.access_evidence.as_ref() != Some(expected) {
                return Err(VoomError::Conflict(
                    "remote complete rejected: echoed artifact access does not match selected plan"
                        .to_owned(),
                ));
            }
        }
        (None, None) => {
            if evidence.owner_node_id.is_some() || evidence.access_evidence.is_some() {
                return Err(VoomError::Conflict(
                    "remote complete rejected: ticket declared no artifact access but the \
                     worker echoed an access claim"
                        .to_owned(),
                ));
            }
        }
        _ => {
            return Err(VoomError::Internal(
                "artifact access plan owner/evidence pair is half-present".to_owned(),
            ));
        }
    }
    serde_json::to_value(&evidence)
        .map_err(|e| VoomError::Internal(format!("consumption evidence unserializable: {e}")))
}
