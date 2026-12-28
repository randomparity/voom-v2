use super::*;

use crate::scheduler::{
    NodeCandidate, SCORING_VERSION, SchedulerCandidate, ScoreDecision, ScoreOutcome,
    ScoreReasonCode, TicketCandidate, WorkerCandidate,
};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use voom_core::quality_score::QualityVerdict;
use voom_core::{
    ArtifactAccessMode, ErrorCode, FailureClass, LeaseId, LibraryId, NodeId, OperationKind,
    ProviderLocator, ProviderRelativeLocator, ScanSessionStatus, StorageProviderKind,
    StorageRootId, TicketId, TicketOperation, WorkerReadiness, clock_test_support::FrozenClock,
};
use voom_events::EventKind;
use voom_store::repo::execution::node_incarnations::NewNodeIncarnation;
use voom_store::repo::execution::nodes::NodeKind;
use voom_store::repo::execution::remote_idempotency::RemoteMutationReplay;
use voom_store::repo::execution::scheduler_decisions::{
    SchedulerDecisionFilter, SchedulerDecisionKind, SchedulerDecisionOutcome, SchedulerReasonCode,
};
use voom_store::repo::execution::tickets::{NewTicket, TicketState};
use voom_store::repo::execution::workers::WorkerKind;
use voom_store::repo::library::libraries::{LibraryMediaKind, NewLibrary};
use voom_store::repo::library::library_roots::{
    HiddenFilePolicy, LibraryScanMode, NewLibraryRoot, SymlinkPolicy,
};
use voom_store::repo::media::artifact_access_plans::ArtifactAccessPlanStatus;
use voom_store::repo::scan::sessions::ScanObservation;

use crate::cases::count;
use crate::cases::workers::nodes::RegisterNodeInput;
use crate::cases::workers::{
    NewWorkerCapabilityDraft, NewWorkerGrantDraft, RegisterWorkerForNodeInput,
};
use crate::scan::{RemoteScanBatchInput, RemoteScanStartInput};
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
const OP: &str = "test.remote";

#[test]
fn remote_replay_outcomes_reject_unknown_fields() {
    assert_unknown_rejected::<RemoteNodeHeartbeatOutcome>(json!({
        "node_id": 1,
        "status": "active"
    }));
    assert_unknown_rejected::<RemoteAcquireOutcome>(json!({
        "outcome": "idle",
        "worker_id": 1,
        "scheduler_decision_id": 2
    }));
    assert_unknown_rejected::<RemoteAcquireOutcome>(json!({
        "outcome": "no_candidate",
        "worker_id": 1,
        "scheduler_decision_id": 2
    }));
    let mut leased = remote_lease_dispatch_json();
    leased["outcome"] = json!("leased");
    assert_unknown_rejected::<RemoteAcquireOutcome>(leased);
    assert_unknown_rejected::<RemoteLeaseDispatch>(remote_lease_dispatch_json());
    assert_unknown_rejected::<RemoteLeaseHeartbeatOutcome>(json!({
        "lease_id": 1,
        "worker_id": 2,
        "ttl_seconds": 60
    }));
    assert_unknown_rejected::<RemoteCompleteOutcome>(json!({
        "lease_id": 1,
        "ticket_id": 2,
        "worker_id": 3,
        "artifact_access_plan": remote_artifact_access_plan_json()
    }));
    assert_unknown_rejected::<RemoteFailOutcome>(json!({
        "lease_id": 1,
        "ticket_id": 2,
        "worker_id": 3,
        "artifact_access_plan": remote_artifact_access_plan_json()
    }));
    assert_unknown_rejected::<RemoteArtifactAccessPlan>(remote_artifact_access_plan_json());
}

#[test]
fn remote_acquire_outcomes_preserve_durable_wire_shapes() {
    let idle = RemoteAcquireOutcome::Idle {
        worker_id: voom_core::WorkerId(1),
        scheduler_decision_id: 2,
    };
    assert_eq!(
        serde_json::to_value(idle).unwrap(),
        json!({
            "outcome": "idle",
            "worker_id": 1,
            "scheduler_decision_id": 2
        })
    );

    let no_candidate = RemoteAcquireOutcome::NoCandidate {
        worker_id: voom_core::WorkerId(1),
        scheduler_decision_id: 2,
    };
    assert_eq!(
        serde_json::to_value(no_candidate).unwrap(),
        json!({
            "outcome": "no_candidate",
            "worker_id": 1,
            "scheduler_decision_id": 2
        })
    );

    let leased = RemoteAcquireOutcome::Leased(RemoteLeaseDispatch {
        lease_id: LeaseId(1),
        scheduler_decision_id: 2,
        ticket_id: TicketId(3),
        worker_id: voom_core::WorkerId(4),
        operation: "test.remote".to_owned(),
        dispatch_payload: json!({}),
        lease_ttl_seconds: 60,
        heartbeat_after_seconds: 20,
        artifact_access_plan: RemoteArtifactAccessPlan {
            id: 1,
            owner_node_id: None,
            access_evidence: None,
        },
    });
    let mut expected = remote_lease_dispatch_json();
    expected["outcome"] = json!("leased");
    assert_eq!(serde_json::to_value(leased).unwrap(), expected);
}

fn assert_unknown_rejected<T>(value: serde_json::Value)
where
    T: serde::de::DeserializeOwned,
{
    assert!(serde_json::from_value::<T>(value.clone()).is_ok());
    let mut value = value;
    value["unexpected"] = json!(true);
    assert!(serde_json::from_value::<T>(value).is_err());
}

fn remote_lease_dispatch_json() -> serde_json::Value {
    json!({
        "lease_id": 1,
        "scheduler_decision_id": 2,
        "ticket_id": 3,
        "worker_id": 4,
        "operation": "test.remote",
        "dispatch_payload": {},
        "lease_ttl_seconds": 60,
        "heartbeat_after_seconds": 20,
        "artifact_access_plan": remote_artifact_access_plan_json()
    })
}

fn remote_artifact_access_plan_json() -> serde_json::Value {
    json!({
        "id": 1,
        "owner_node_id": null,
        "access_evidence": null
    })
}

fn ticket_op(value: &str) -> TicketOperation {
    TicketOperation::new(value).unwrap()
}

struct RemoteFixture {
    cp: crate::ControlPlane,
    _tmp: voom_test_support::TempDatabase,
    node_id: NodeId,
    token: secrecy::SecretString,
    incarnation_id: NodeIncarnationId,
    worker_id: voom_core::WorkerId,
}

impl RemoteFixture {
    async fn ready_ticket(&self, kind: &str) -> TicketId {
        self.ready_ticket_with_priority(kind, 0).await
    }

    async fn ready_ticket_with_priority(&self, kind: &str, priority: i64) -> TicketId {
        let ticket = self
            .cp
            .create_ticket(NewTicket {
                job_id: None,
                kind: ticket_op(kind),
                priority,
                payload: json!({
                    "dispatch": {"kind": kind},
                    "artifact_access": {
                        "inputs": ["handle:input:test"],
                        "outputs": ["handle:output:test"]
                    }
                }),
                max_attempts: 2,
                created_at: T0,
            })
            .await
            .unwrap();
        self.cp
            .mark_ready_if_unblocked(ticket.id, T0)
            .await
            .unwrap();
        ticket.id
    }

    fn acquire_input(&self, idempotency_key: &str, request_hash: &str) -> RemoteAcquireInput {
        RemoteAcquireInput {
            node_id: self.node_id,
            token: self.token.clone(),
            incarnation_id: self.incarnation_id,
            worker_id: self.worker_id,
            idempotency_key: idempotency_key.to_owned(),
            request_hash: request_hash.to_owned(),
            lease_ttl_seconds: 60,
        }
    }

    fn acquire_input_with_ttl(
        &self,
        idempotency_key: &str,
        request_hash: &str,
        lease_ttl_seconds: i64,
    ) -> RemoteAcquireInput {
        RemoteAcquireInput {
            node_id: self.node_id,
            token: self.token.clone(),
            incarnation_id: self.incarnation_id,
            worker_id: self.worker_id,
            idempotency_key: idempotency_key.to_owned(),
            request_hash: request_hash.to_owned(),
            lease_ttl_seconds,
        }
    }

    fn complete_input(
        &self,
        lease_id: LeaseId,
        idempotency_key: &str,
        request_hash: &str,
    ) -> RemoteCompleteInput {
        RemoteCompleteInput {
            node_id: self.node_id,
            token: self.token.clone(),
            incarnation_id: self.incarnation_id,
            worker_id: self.worker_id,
            lease_id,
            idempotency_key: idempotency_key.to_owned(),
            request_hash: request_hash.to_owned(),
            result: json!({
                "ok": true,
                "artifact_access": {"validated": true}
            }),
        }
    }

    fn node_heartbeat_input(
        &self,
        idempotency_key: &str,
        request_hash: &str,
    ) -> RemoteNodeHeartbeatInput {
        RemoteNodeHeartbeatInput {
            node_id: self.node_id,
            token: self.token.clone(),
            incarnation_id: self.incarnation_id,
            idempotency_key: idempotency_key.to_owned(),
            request_hash: request_hash.to_owned(),
        }
    }

    fn lease_heartbeat_input(
        &self,
        lease_id: LeaseId,
        idempotency_key: &str,
        request_hash: &str,
    ) -> RemoteLeaseHeartbeatInput {
        RemoteLeaseHeartbeatInput {
            node_id: self.node_id,
            token: self.token.clone(),
            incarnation_id: self.incarnation_id,
            worker_id: self.worker_id,
            lease_id,
            idempotency_key: idempotency_key.to_owned(),
            request_hash: request_hash.to_owned(),
            lease_ttl_seconds: 60,
        }
    }

    fn fail_input(
        &self,
        lease_id: LeaseId,
        idempotency_key: &str,
        request_hash: &str,
    ) -> RemoteFailInput {
        RemoteFailInput {
            node_id: self.node_id,
            token: self.token.clone(),
            incarnation_id: self.incarnation_id,
            worker_id: self.worker_id,
            lease_id,
            idempotency_key: idempotency_key.to_owned(),
            request_hash: request_hash.to_owned(),
            reason: "artifact access mode shared_mount is not advertised".to_owned(),
            class: FailureClass::ArtifactUnavailable,
            evidence: json!({"validated": false}),
        }
    }
}

fn stale_incarnation_id() -> NodeIncarnationId {
    "fedcba9876543210fedcba9876543210".parse().unwrap()
}

#[tokio::test]
async fn remote_node_and_acquire_fences_precede_replay_reservation() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;

    let mut heartbeat = fixture.node_heartbeat_input("stale-node", "hash-stale-node");
    heartbeat.incarnation_id = stale_incarnation_id();
    let heartbeat_error = fixture
        .cp
        .remote_node_heartbeat(heartbeat)
        .await
        .unwrap_err();
    assert_eq!(heartbeat_error.error_code(), ErrorCode::Conflict);

    let mut acquire = fixture.acquire_input("stale-acquire", "hash-stale-acquire");
    acquire.incarnation_id = stale_incarnation_id();
    let acquire_error = fixture.cp.remote_acquire(acquire).await.unwrap_err();
    assert_eq!(acquire_error.error_code(), ErrorCode::Conflict);

    let reserved: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM remote_idempotency_keys \
         WHERE idempotency_key LIKE '%stale-node' \
            OR idempotency_key LIKE '%stale-acquire'",
    )
    .fetch_one(fixture.cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(reserved, 0);
}

#[tokio::test]
async fn remote_fence_rejects_corrupt_active_pointer_before_replay_reservation() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let other = fixture
        .cp
        .register_node(remote_node_input("other-node"))
        .await
        .unwrap();
    let corrupt_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    sqlx::query(
        "INSERT INTO node_incarnations \
         (incarnation_id, node_id, status, started_at, last_seen_at) \
         VALUES (?, ?, 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .bind(corrupt_id)
    .bind(i64::try_from(other.node.id.0).unwrap())
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET active_incarnation_id = ? WHERE id = ?")
        .bind(corrupt_id)
        .bind(i64::try_from(fixture.node_id.0).unwrap())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();

    let error = fixture
        .cp
        .remote_node_heartbeat(
            fixture.node_heartbeat_input("corrupt-pointer", "corrupt-pointer-hash"),
        )
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::DbUnreachable);
    let replay_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM remote_idempotency_keys \
         WHERE idempotency_key LIKE '%:corrupt-pointer'",
    )
    .fetch_one(fixture.cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(replay_rows, 0);
}

#[tokio::test]
async fn node_incarnations_may_reuse_external_idempotency_keys() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    fixture
        .cp
        .remote_node_heartbeat(fixture.node_heartbeat_input("shared-key", "first-hash"))
        .await
        .unwrap();

    let next_incarnation_id = stale_incarnation_id();
    fixture
        .cp
        .remote_activate(RemoteActivateInput {
            storage_roots: Vec::new(),
            max_parallel_jobs: 1,
            node_id: fixture.node_id,
            token: fixture.token.clone(),
            idempotency_key: "activate-next-incarnation".to_owned(),
            request_hash: "activate-next-incarnation-hash".to_owned(),
            incarnation_id: next_incarnation_id,
            workers: vec![RemoteWorkerDeclaration {
                logical_name: "replacement-worker".to_owned(),
                operations: vec![voom_core::OperationKind::BackUpFile],
                artifact_access: vec![ArtifactAccessMode::SharedMount],
                accelerator: None,
                max_parallel: 1,
            }],
        })
        .await
        .unwrap();
    fixture
        .cp
        .remote_node_heartbeat(RemoteNodeHeartbeatInput {
            node_id: fixture.node_id,
            token: fixture.token.clone(),
            incarnation_id: next_incarnation_id,
            idempotency_key: "shared-key".to_owned(),
            request_hash: "second-hash".to_owned(),
        })
        .await
        .unwrap();

    let replay_keys: Vec<String> = sqlx::query_scalar(
        "SELECT idempotency_key FROM remote_idempotency_keys \
         WHERE idempotency_key LIKE '%:shared-key' \
         ORDER BY idempotency_key",
    )
    .fetch_all(fixture.cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(
        replay_keys,
        vec![
            format!("{}:shared-key", fixture.incarnation_id),
            format!("{next_incarnation_id}:shared-key"),
        ]
    );
}

#[tokio::test]
async fn remote_lease_mutation_fences_precede_replay_reservation() {
    for route in ["heartbeat", "complete", "fail"] {
        let fixture = leased_fixture().await;
        let lease_id = fixture_lease_id(&fixture).await;
        let error = match route {
            "heartbeat" => {
                let mut input = fixture.lease_heartbeat_input(
                    lease_id,
                    "stale-lease-heartbeat",
                    "hash-stale-lease-heartbeat",
                );
                input.incarnation_id = stale_incarnation_id();
                fixture.cp.remote_lease_heartbeat(input).await.unwrap_err()
            }
            "complete" => {
                let mut input = fixture.complete_input(
                    lease_id,
                    "stale-lease-complete",
                    "hash-stale-lease-complete",
                );
                input.incarnation_id = stale_incarnation_id();
                fixture.cp.remote_complete(input).await.unwrap_err()
            }
            "fail" => {
                let mut input =
                    fixture.fail_input(lease_id, "stale-lease-fail", "hash-stale-lease-fail");
                input.incarnation_id = stale_incarnation_id();
                fixture.cp.remote_fail(input).await.unwrap_err()
            }
            _ => unreachable!(),
        };
        assert_eq!(error.error_code(), ErrorCode::Conflict);
        let reserved: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM remote_idempotency_keys \
             WHERE idempotency_key LIKE '%stale-lease-%'",
        )
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
        assert_eq!(reserved, 0);
    }
}

#[tokio::test]
async fn remote_acquire_keeps_due_sibling_when_future_offset_crosses_calendar_range() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let due = fixture.ready_ticket(OP).await;
    let future = fixture.ready_ticket_with_priority(OP, 100).await;
    sqlx::query(
        "UPDATE tickets SET next_eligible_at = '9999-12-31T23:59.999999999999-24:00' WHERE id = ?",
    )
    .bind(i64::try_from(future.0).unwrap())
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("offset-range-pull", "offset-range-hash"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected due sibling dispatch, got {outcome:?}");
    };
    assert_eq!(dispatch.ticket_id, due);
    let future = fixture.cp.tickets().get(future).await.unwrap().unwrap();
    assert_eq!(future.state, TicketState::Ready);
    assert_eq!(future.attempt, 0);
    assert_eq!(count(&fixture.cp, EventKind::LeaseAcquired).await, 1);
}

#[tokio::test]
async fn remote_acquire_positive_offset_is_due_on_first_pull() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let due = fixture.ready_ticket(OP).await;
    let future = fixture.ready_ticket_with_priority(OP, 100).await;
    for (ticket_id, timestamp) in [
        (due, "1970-01-01T04:00:00+05:00"),
        (future, "1969-12-31T21:00:00.000000001-03:00"),
    ] {
        sqlx::query("UPDATE tickets SET next_eligible_at = ? WHERE id = ?")
            .bind(timestamp)
            .bind(i64::try_from(ticket_id.0).unwrap())
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();
    }
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("offset-first-pull", "offset-hash"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected due positive-offset ticket on first pull, got {outcome:?}");
    };
    assert_eq!(dispatch.ticket_id, due);
    let future = fixture.cp.tickets().get(future).await.unwrap().unwrap();
    assert_eq!(future.state, TicketState::Ready);
    assert_eq!(future.attempt, 0);
    assert_eq!(count(&fixture.cp, EventKind::LeaseAcquired).await, 1);
}

#[tokio::test]
async fn remote_acquire_returns_idle_when_no_ready_work() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("acquire-idle", "hash-1"))
        .await
        .unwrap();

    let RemoteAcquireOutcome::Idle {
        worker_id,
        scheduler_decision_id: _,
    } = outcome
    else {
        panic!("expected idle remote acquire");
    };
    assert_eq!(worker_id, fixture.worker_id);
    assert_eq!(count(&fixture.cp, EventKind::LeaseAcquired).await, 0);
}

#[tokio::test]
async fn remote_acquire_idle_returns_and_persists_scheduler_decision() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("acquire-idle-decision", "hash-idle-decision"))
        .await
        .unwrap();

    let RemoteAcquireOutcome::Idle {
        worker_id,
        scheduler_decision_id,
    } = outcome
    else {
        panic!("expected idle remote acquire");
    };
    assert_eq!(worker_id, fixture.worker_id);

    let decision = fixture
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.outcome, SchedulerDecisionOutcome::Idle);
    assert_eq!(decision.request_worker_id, Some(fixture.worker_id));
}

#[tokio::test]
async fn remote_acquire_leased_returns_scheduler_decision_id_linked_to_lease() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    fixture.ready_ticket(OP).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("acquire-leased-decision", "hash-leased-decision"))
        .await
        .unwrap();

    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected remote lease dispatch");
    };
    let decision = fixture
        .cp
        .scheduler_decision(dispatch.scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.selected_lease_id, Some(dispatch.lease_id));
    assert_eq!(decision.selected_worker_id, Some(fixture.worker_id));
}

#[tokio::test]
async fn remote_acquire_replay_returns_original_scheduler_decision_without_rescoring() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    fixture.ready_ticket(OP).await;

    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input("replay-decision", "hash-replay-decision"))
        .await
        .unwrap();
    let replay = fixture
        .cp
        .remote_acquire(fixture.acquire_input("replay-decision", "hash-replay-decision"))
        .await
        .unwrap();

    assert_eq!(replay, first);
    let decision_count = fixture
        .cp
        .scheduler_decisions(SchedulerDecisionFilter::default())
        .await
        .unwrap()
        .len();
    assert_eq!(decision_count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_same_key_remote_acquire_mutates_once() {
    for contenders in [2_usize, 6] {
        let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
        let ticket_id = fixture.ready_ticket(OP).await;
        let before = fixture.cp.tickets().get(ticket_id).await.unwrap().unwrap();
        let input = fixture.acquire_input(
            &format!("concurrent-same-key-{contenders}"),
            &format!("hash-concurrent-same-key-{contenders}"),
        );
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(contenders + 1));
        let mut handles = Vec::with_capacity(contenders);

        for _ in 0..contenders {
            let cp = fixture.cp.clone();
            let input = input.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                cp.remote_acquire(input).await
            }));
        }
        barrier.wait().await;

        let mut leased = Vec::new();
        let mut in_progress_conflicts = 0_usize;
        let mut unexpected = Vec::new();
        for handle in handles {
            match handle.await {
                Ok(Ok(RemoteAcquireOutcome::Leased(dispatch))) => leased.push(dispatch),
                Ok(Ok(outcome)) => {
                    unexpected.push(format!("unexpected successful outcome: {outcome:?}"));
                }
                Ok(Err(error))
                    if error.error_code() == ErrorCode::Conflict
                        && error
                            .to_string()
                            .contains("idempotency key is already in progress") =>
                {
                    in_progress_conflicts += 1;
                }
                Ok(Err(error)) => unexpected.push(format!("unexpected error: {error:?}")),
                Err(error) => unexpected.push(format!("contender task failed: {error:?}")),
            }
        }

        let lease_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
            .fetch_one(fixture.cp.pool_for_test())
            .await
            .unwrap();
        let lease_acquired_count = count(&fixture.cp, EventKind::LeaseAcquired).await;
        let decisions = fixture
            .cp
            .scheduler_decisions(SchedulerDecisionFilter::default())
            .await
            .unwrap();
        let after = fixture.cp.tickets().get(ticket_id).await.unwrap().unwrap();

        assert!(unexpected.is_empty(), "{unexpected:?}");
        assert!(
            !leased.is_empty(),
            "at least one caller must receive the stored outcome"
        );
        assert_eq!(leased.len() + in_progress_conflicts, contenders);
        assert!(leased.iter().all(|dispatch| dispatch == &leased[0]));
        assert!(
            leased
                .iter()
                .all(|dispatch| dispatch.ticket_id == ticket_id)
        );
        assert_eq!(lease_count, 1);
        assert_eq!(lease_acquired_count, 1);
        assert_eq!(decisions.len(), 1);
        assert!(
            leased
                .iter()
                .all(|dispatch| dispatch.scheduler_decision_id == decisions[0].id)
        );
        assert_eq!(after.attempt, before.attempt + 1);
    }
}

#[tokio::test]
async fn remote_acquire_uses_scored_priority_then_tie_breaker() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let low = fixture.ready_ticket_with_priority(OP, 0).await;
    let high = fixture.ready_ticket_with_priority(OP, 10).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("priority-score", "hash-priority-score"))
        .await
        .unwrap();

    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected remote lease dispatch");
    };
    assert_eq!(dispatch.ticket_id, high);
    assert_eq!(
        fixture.cp.tickets().get(low).await.unwrap().unwrap().state,
        TicketState::Ready
    );
}

#[tokio::test]
async fn remote_acquire_no_candidate_is_success_with_decision() {
    let fixture = remote_fixture(&[(OP, vec!["local_path"])], &[OP], &[]).await;
    fixture.ready_ticket(OP).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("unsupported-no-candidate", "hash-no-candidate"))
        .await
        .unwrap();

    let RemoteAcquireOutcome::NoCandidate {
        worker_id,
        scheduler_decision_id,
    } = outcome
    else {
        panic!("expected successful no-candidate remote acquire");
    };
    assert_eq!(worker_id, fixture.worker_id);

    let decision = fixture
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.reason_code.as_str(), "unsupported_artifact_access");
}

#[test]
fn score_remote_candidates_uses_global_no_candidate_reason_priority() {
    let unsupported_artifact = scheduler_candidate("test.unsupported", TicketId(1));
    let missing_capability = SchedulerCandidate {
        ticket: TicketCandidate {
            ticket_id: TicketId(2),
            operation: ticket_op("test.missing_capability"),
            priority: 0,
            next_eligible_at_epoch_seconds: 0,
        },
        worker: WorkerCandidate {
            worker_id: voom_core::WorkerId(1),
            node_id: NodeId(1),
            executable: true,
            has_capability: false,
            has_grant: true,
            denied: false,
            active_leases: 0,
            max_parallel: 1,
            artifact_access: vec![ArtifactAccessMode::SharedMount],
        },
        node: NodeCandidate {
            node_id: NodeId(1),
            executable: true,
            heartbeat_fresh: true,
            active_leases: 0,
            max_parallel_leases: 1,
        },
    };

    let score = score_remote_candidates(&[unsupported_artifact, missing_capability]).unwrap();

    assert_eq!(score.outcome, ScoreOutcome::NoEligibleCandidate);
    assert_eq!(score.reason_code, ScoreReasonCode::MissingCapability);
    assert_eq!(score.candidate_count, 2);
    assert_eq!(score.explanation["operation"], serde_json::Value::Null);
    assert_eq!(score.explanation["candidates"].as_array().unwrap().len(), 2);
}

#[test]
fn scheduler_reason_maps_typed_score_reason_codes_to_store_vocab() {
    assert_eq!(
        scheduler_reason(ScoreReasonCode::MissingGrant),
        SchedulerReasonCode::MissingGrant
    );
    assert_eq!(
        scheduler_reason(ScoreReasonCode::UnsupportedArtifactAccess),
        SchedulerReasonCode::UnsupportedArtifactAccess
    );
    assert_eq!(
        scheduler_reason(ScoreReasonCode::NoEligibleCandidate),
        SchedulerReasonCode::NoEligibleCandidate
    );
}

#[test]
fn suppression_key_includes_operation_fingerprint() {
    let fixture_input = RemoteAcquireInput {
        node_id: NodeId(1),
        token: secrecy::SecretString::from("token"),
        incarnation_id: stale_incarnation_id(),
        worker_id: WorkerId(2),
        idempotency_key: "operation-fingerprint".to_owned(),
        request_hash: "hash".to_owned(),
        lease_ttl_seconds: 60,
    };
    let transcode = ScoreDecision {
        outcome: ScoreOutcome::NoEligibleCandidate,
        selected: None,
        candidate_count: 1,
        reason_code: ScoreReasonCode::UnsupportedArtifactAccess,
        explanation: json!({
            "scoring_version": SCORING_VERSION,
            "candidates": [{"operation": "transcode", "reasons": ["unsupported_artifact_access"]}]
        }),
    };
    let probe = ScoreDecision {
        explanation: json!({
            "scoring_version": SCORING_VERSION,
            "candidates": [{"operation": "probe", "reasons": ["unsupported_artifact_access"]}]
        }),
        ..transcode.clone()
    };

    let transcode_key = suppression_key(&fixture_input, &transcode, 1).unwrap();
    let probe_key = suppression_key(&fixture_input, &probe, 1).unwrap();

    assert_ne!(transcode_key, probe_key);
    assert!(transcode_key.contains("ops:transcode"));
    assert!(probe_key.contains("ops:probe"));
}

#[test]
fn capacity_suppression_key_includes_operation_fingerprint() {
    let fixture_input = RemoteAcquireInput {
        node_id: NodeId(1),
        token: secrecy::SecretString::from("token"),
        incarnation_id: stale_incarnation_id(),
        worker_id: WorkerId(2),
        idempotency_key: "capacity-operation-fingerprint".to_owned(),
        request_hash: "hash".to_owned(),
        lease_ttl_seconds: 60,
    };

    let transcode_key = capacity_suppression_key(
        &fixture_input,
        SchedulerReasonCode::NodeCapacityFull.as_str(),
        &ticket_op("transcode"),
        TicketId(3),
        1,
    );
    let probe_key = capacity_suppression_key(
        &fixture_input,
        SchedulerReasonCode::NodeCapacityFull.as_str(),
        &ticket_op("probe"),
        TicketId(3),
        1,
    );

    assert_ne!(transcode_key, probe_key);
    assert!(transcode_key.contains("ops:transcode"));
    assert!(probe_key.contains("ops:probe"));
}

fn counted_suppression_score(candidate_count: usize) -> ScoreDecision {
    ScoreDecision {
        outcome: ScoreOutcome::NoEligibleCandidate,
        selected: None,
        candidate_count,
        reason_code: ScoreReasonCode::NodeCapacityFull,
        explanation: json!({"operation_set": [OP]}),
    }
}

#[tokio::test]
async fn suppression_counts_persist_distinct_producer_decisions() {
    for capacity in [false, true] {
        let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
        let ticket_id = fixture.ready_ticket(OP).await;
        let candidate = scheduler_candidate(OP, ticket_id);
        let input = fixture.acquire_input("counted-decision", "counted-hash");
        let mut ids = Vec::new();
        for count in [2, 2, 1, 1] {
            let decision = if capacity {
                capacity_decision(
                    &input,
                    SchedulerReasonCode::NodeCapacityFull,
                    &candidate,
                    count,
                    1,
                    1,
                    T0,
                )
            } else {
                decision_from_score(
                    &input,
                    &counted_suppression_score(count),
                    None,
                    Ok(None),
                    T0,
                )
                .unwrap()
            };
            let row = fixture
                .cp
                .scheduler_decision_repo()
                .create_or_suppress(decision)
                .await
                .unwrap();
            assert_eq!(row.candidate_count, u32::try_from(count).unwrap());
            ids.push(row.id);
        }
        assert_eq!(ids[0], ids[1]);
        assert_ne!(ids[0], ids[2]);
        assert_eq!(ids[2], ids[3]);
        let rows = fixture
            .cp
            .scheduler_decisions(SchedulerDecisionFilter::default())
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.suppressed_count == 1));
    }
}

#[tokio::test]
async fn suppression_producers_use_the_persisted_bounded_count() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let ticket_id = fixture.ready_ticket(OP).await;
    let candidate = scheduler_candidate(OP, ticket_id);
    let input = fixture.acquire_input("bounded-count", "bounded-hash");
    for (raw, expected) in [(1, 1), (2, 2), (usize::MAX, u32::MAX)] {
        let score = counted_suppression_score(raw);
        let scored = decision_from_score(&input, &score, None, Ok(None), T0).unwrap();
        let capacity = capacity_decision(
            &input,
            SchedulerReasonCode::NodeCapacityFull,
            &candidate,
            raw,
            1,
            1,
            T0,
        );
        for row in [scored, capacity] {
            assert_eq!(row.candidate_count, expected);
            assert!(
                row.suppression_key
                    .unwrap()
                    .contains(&format!(":candidates:{expected}:bucket:"))
            );
        }
    }
    let ticket = fixture.cp.tickets().get(ticket_id).await.unwrap().unwrap();
    let changed = changed_gate_decision(
        &input,
        &ticket,
        SchedulerReasonCode::WorkerCapacityFull,
        json!({}),
        T0,
    );
    let capacity = capacity_decision(
        &input,
        SchedulerReasonCode::WorkerCapacityFull,
        &candidate,
        1,
        1,
        1,
        T0,
    );
    assert_eq!(changed.candidate_count, 1);
    assert!(
        changed
            .suppression_key
            .as_ref()
            .unwrap()
            .contains(":candidates:1:bucket:")
    );
    assert_eq!(changed.suppression_key, capacity.suppression_key);
    let selected = ScoreDecision {
        outcome: ScoreOutcome::Selected,
        ..counted_suppression_score(1)
    };
    assert!(suppression_key(&input, &selected, 1).is_none());
}

#[tokio::test]
async fn suppression_preserves_history_and_rejects_incompatible_reuse() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let input = fixture.acquire_input("historical-count", "historical-hash");
    let current =
        decision_from_score(&input, &counted_suppression_score(2), None, Ok(None), T0).unwrap();
    let mut legacy = current.clone();
    let old_key = format!(
        "remote_acquire:node:{}:worker:{}:reason:node_capacity_full:ops:{OP}:bucket:2",
        input.node_id, input.worker_id
    );
    legacy.suppression_key = Some(old_key.clone());
    let historical = fixture
        .cp
        .scheduler_decision_repo()
        .create_or_suppress(legacy)
        .await
        .unwrap();
    let new = fixture
        .cp
        .scheduler_decision_repo()
        .create_or_suppress(current.clone())
        .await
        .unwrap();
    assert_ne!(historical.id, new.id);
    let old = fixture
        .cp
        .scheduler_decision(historical.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.suppression_key.as_deref(), Some(old_key.as_str()));
    assert_eq!(old.suppressed_count, 0);
    let mut incompatible = current;
    incompatible.candidate_count = 1;
    let error = fixture
        .cp
        .scheduler_decision_repo()
        .create_or_suppress(incompatible)
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Conflict);
    assert!(
        error
            .to_string()
            .contains("already belongs to a different decision")
    );
    assert_eq!(
        fixture
            .cp
            .scheduler_decisions(SchedulerDecisionFilter::default())
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_remote_acquire_does_not_spuriously_fail_on_contention() {
    // M6 regression: worker grant defaults to max_parallel {"*": 1} and the
    // node default limit is 1, so exactly one of N concurrent acquires should
    // win a lease and the rest should cleanly observe "capacity full". A
    // deferred BEGIN makes the read-then-write transactions hit SQLITE_BUSY on
    // lease-insert contention (busy_timeout does not retry a lock upgrade), so
    // the losers error instead. BEGIN IMMEDIATE serializes them on the write
    // lock up front, so every acquire completes: 1 Leased + (N-1) NoCandidate,
    // 0 errors. The safety invariant (never more than one held lease) holds
    // either way.
    const N: usize = 8;
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    for _ in 0..N {
        fixture.ready_ticket(OP).await;
    }

    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let cp = fixture.cp.clone();
        let input = fixture.acquire_input(&format!("concurrent-{i}"), &format!("hash-{i}"));
        handles.push(tokio::spawn(async move { cp.remote_acquire(input).await }));
    }

    let mut leased = 0_usize;
    let mut no_candidate = 0_usize;
    let mut errors = Vec::new();
    for handle in handles {
        match handle.await.unwrap() {
            Ok(RemoteAcquireOutcome::Leased(_)) => leased += 1,
            Ok(_) => no_candidate += 1,
            Err(err) => errors.push(err),
        }
    }

    let held: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM leases WHERE worker_id = ? AND state = 'held'")
            .bind(i64::try_from(fixture.worker_id.0).unwrap())
            .fetch_one(fixture.cp.pool_for_test())
            .await
            .unwrap();

    assert!(
        errors.is_empty(),
        "concurrent acquires must not fail under contention, got {} error(s): {errors:?}",
        errors.len()
    );
    assert_eq!(held, 1, "exactly one held lease expected, found {held}");
    assert_eq!(leased, 1, "exactly one acquire should win the lease");
    assert_eq!(
        no_candidate,
        N - 1,
        "every loser should cleanly observe capacity full"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_node_registration_during_remote_acquire_does_not_fail() {
    // The M6 fix converted only the remote-execution handlers to BEGIN
    // IMMEDIATE; other writers still open a deferred BEGIN. The SQLITE_BUSY
    // trap is specific to *read-then-write* transactions (the write upgrades a
    // lock the busy handler won't retry). `register_node` opens a deferred
    // BEGIN but its first statement is the node INSERT — a clean write
    // acquisition that busy_timeout serializes — so it coexists with the
    // BEGIN IMMEDIATE acquires without failing. This guards that interaction
    // and documents the boundary: write-first deferred transactions are safe.
    const N: usize = 6;
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    for _ in 0..N {
        fixture.ready_ticket(OP).await;
    }

    let mut handles = Vec::with_capacity(N * 2);
    for i in 0..N {
        let cp = fixture.cp.clone();
        let input = fixture.acquire_input(&format!("mixed-acq-{i}"), &format!("mixed-h-{i}"));
        handles.push(tokio::spawn(async move {
            cp.remote_acquire(input)
                .await
                .err()
                .map(|err| format!("acquire-{i}: {err:?}"))
        }));
    }
    for i in 0..N {
        let cp = fixture.cp.clone();
        handles.push(tokio::spawn(async move {
            cp.register_node(node_input(&format!("mixed-node-{i}"), NodeKind::Remote))
                .await
                .err()
                .map(|err| format!("register-{i}: {err:?}"))
        }));
    }

    let mut errors = Vec::new();
    for handle in handles {
        if let Some(err) = handle.await.unwrap() {
            errors.push(err);
        }
    }
    assert!(
        errors.is_empty(),
        "mixed concurrent writers must not fail under contention, got {} error(s): {errors:?}",
        errors.len()
    );
}

#[tokio::test]
async fn node_default_limit_blocks_second_concurrent_remote_acquire() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    sqlx::query("UPDATE worker_grants SET max_parallel = ? WHERE worker_id = ?")
        .bind(serde_json::to_string(&json!({"*": 2})).unwrap())
        .bind(i64::try_from(fixture.worker_id.0).unwrap())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();
    fixture.ready_ticket_with_priority(OP, 10).await;
    fixture.ready_ticket_with_priority(OP, 9).await;

    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input("node-limit-first", "hash-node-limit-first"))
        .await
        .unwrap();
    assert!(matches!(first, RemoteAcquireOutcome::Leased(_)));

    let second = fixture
        .cp
        .remote_acquire(fixture.acquire_input("node-limit-second", "hash-node-limit-second"))
        .await
        .unwrap();

    let RemoteAcquireOutcome::NoCandidate {
        worker_id,
        scheduler_decision_id,
    } = second
    else {
        panic!("expected node-capacity no-candidate remote acquire");
    };
    assert_eq!(worker_id, fixture.worker_id);

    let decision = fixture
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.reason_code.as_str(), "node_capacity_full");
}

fn scheduler_candidate(operation: &str, ticket_id: TicketId) -> SchedulerCandidate {
    SchedulerCandidate {
        ticket: TicketCandidate {
            ticket_id,
            operation: ticket_op(operation),
            priority: 0,
            next_eligible_at_epoch_seconds: 0,
        },
        worker: WorkerCandidate {
            worker_id: voom_core::WorkerId(1),
            node_id: NodeId(1),
            executable: true,
            has_capability: true,
            has_grant: true,
            denied: false,
            active_leases: 0,
            max_parallel: 1,
            artifact_access: Vec::new(),
        },
        node: NodeCandidate {
            node_id: NodeId(1),
            executable: true,
            heartbeat_fresh: true,
            active_leases: 0,
            max_parallel_leases: 1,
        },
    }
}

#[tokio::test]
async fn remote_acquire_replays_new_idle_decision_without_duplicate_log() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let input = fixture.acquire_input("acquire-idle-replay", "hash-idle-replay");

    let first = fixture.cp.remote_acquire(input.clone()).await.unwrap();
    let replay = fixture.cp.remote_acquire(input).await.unwrap();

    assert_eq!(replay, first);
    let rows = fixture
        .cp
        .scheduler_decisions(SchedulerDecisionFilter::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn remote_acquire_repoints_noncanonical_replays_terminal() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let cases = [
        (
            "missing-decision-id",
            json!({
                "outcome": "idle",
                "worker_id": fixture.worker_id,
            }),
        ),
        (
            "null-decision-id",
            json!({
                "outcome": "idle",
                "worker_id": fixture.worker_id,
                "scheduler_decision_id": null,
            }),
        ),
        (
            "wrong-decision-id-type",
            json!({
                "outcome": "idle",
                "worker_id": fixture.worker_id,
                "scheduler_decision_id": "42",
            }),
        ),
        ("non-object-data", json!("idle")),
        (
            "unknown-outcome",
            json!({ "outcome": "unrecognized_future_variant" }),
        ),
    ];

    for (name, data) in cases {
        let key = format!("poison-{name}");
        let request_hash = format!("hash-{name}");
        seed_legacy_acquire_replay(&fixture, &key, &request_hash, data).await;

        let err = fixture
            .cp
            .remote_acquire(fixture.acquire_input(&key, &request_hash))
            .await
            .unwrap_err();
        assert!(
            matches!(err, VoomError::Internal(_)),
            "{name} replay should surface a decode error, got: {err:?}"
        );

        let stored = stored_replay(&fixture, &key).await;
        assert!(
            matches!(stored, RemoteMutationReplay::Error { .. }),
            "{name} replay must be rewritten terminal, still: {stored:?}"
        );
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "single scenario preserves the hard-error and scheduler-no-candidate boundary"
)]
async fn remote_acquire_requires_worker_node_ownership_capability_grant_and_no_deny() {
    let wrong_owner = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let other_node = wrong_owner
        .cp
        .register_node(remote_node_input("other-node"))
        .await
        .unwrap();
    wrong_owner.ready_ticket(OP).await;
    let err = wrong_owner
        .cp
        .remote_acquire(RemoteAcquireInput {
            node_id: other_node.node.id,
            token: other_node.token,
            incarnation_id: stale_incarnation_id(),
            worker_id: wrong_owner.worker_id,
            idempotency_key: "wrong-owner".to_owned(),
            request_hash: "hash-wrong-owner".to_owned(),
            lease_ttl_seconds: 60,
        })
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);

    let missing_grant = remote_fixture(&[(OP, vec!["shared_mount"])], &[], &[]).await;
    let missing_grant_ticket = missing_grant.ready_ticket(OP).await;
    let outcome = missing_grant
        .cp
        .remote_acquire(missing_grant.acquire_input("missing-grant", "hash-missing-grant"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::NoCandidate {
        scheduler_decision_id,
        ..
    } = outcome
    else {
        panic!("expected missing-grant no-candidate");
    };
    let decision = missing_grant
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.reason_code.as_str(), "missing_grant");
    assert_eq!(
        missing_grant
            .cp
            .tickets()
            .get(missing_grant_ticket)
            .await
            .unwrap()
            .unwrap()
            .state,
        TicketState::Ready
    );

    let missing_capability = remote_fixture(&[], &[OP], &[]).await;
    let missing_capability_ticket = missing_capability.ready_ticket(OP).await;
    let outcome = missing_capability
        .cp
        .remote_acquire(
            missing_capability.acquire_input("missing-capability", "hash-missing-capability"),
        )
        .await
        .unwrap();
    let RemoteAcquireOutcome::NoCandidate {
        scheduler_decision_id,
        ..
    } = outcome
    else {
        panic!("expected missing-capability no-candidate");
    };
    let decision = missing_capability
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.reason_code.as_str(), "missing_capability");
    assert_eq!(
        missing_capability
            .cp
            .tickets()
            .get(missing_capability_ticket)
            .await
            .unwrap()
            .unwrap()
            .state,
        TicketState::Ready
    );

    let denied = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[OP]).await;
    let denied_ticket = denied.ready_ticket(OP).await;
    let outcome = denied
        .cp
        .remote_acquire(denied.acquire_input("denied", "hash-denied"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Idle {
        scheduler_decision_id,
        ..
    } = outcome
    else {
        panic!("expected denied idle result");
    };
    let decision = denied
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.outcome, SchedulerDecisionOutcome::Idle);
    assert_eq!(
        denied
            .cp
            .tickets()
            .get(denied_ticket)
            .await
            .unwrap()
            .unwrap()
            .state,
        TicketState::Ready
    );

    let eligible = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let ticket_id = eligible.ready_ticket(OP).await;
    let outcome = eligible
        .cp
        .remote_acquire(eligible.acquire_input("eligible", "hash-eligible"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected remote lease dispatch");
    };
    assert_eq!(dispatch.ticket_id, ticket_id);
    assert_eq!(dispatch.worker_id, eligible.worker_id);
    assert_eq!(dispatch.artifact_access_plan.owner_node_id, None);
    assert_eq!(dispatch.artifact_access_plan.access_evidence, None);
}

#[tokio::test]
async fn remote_acquire_ignores_unknown_artifact_access_when_known_mode_is_advertised() {
    let fixture = remote_fixture(
        &[(OP, vec!["future_transport", "shared_mount"])],
        &[OP],
        &[],
    )
    .await;
    fixture.ready_ticket(OP).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("mixed-access", "hash-mixed-access"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected known artifact access mode to remain selectable");
    };
    let plan = fixture
        .cp
        .artifact_access_plans()
        .get_by_lease(dispatch.lease_id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(dispatch.artifact_access_plan.owner_node_id, None);
    assert_eq!(dispatch.artifact_access_plan.access_evidence, None);
    assert_eq!(plan.owner_node_id, None);
    assert_eq!(plan.access_evidence, None);
}

#[tokio::test]
async fn remote_acquire_replays_unsupported_artifact_access_no_candidate_without_leasing() {
    let fixture = remote_fixture(&[(OP, vec!["local_path"])], &[OP], &[]).await;
    let ticket_id = fixture.ready_ticket(OP).await;

    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input("unsupported-access", "hash-unsupported-access"))
        .await
        .unwrap();

    assert!(matches!(first, RemoteAcquireOutcome::NoCandidate { .. }));
    sqlx::query(
        "UPDATE worker_capabilities \
         SET artifact_access = ? \
         WHERE worker_id = ? AND operation = ?",
    )
    .bind(serde_json::to_string(&vec!["shared_mount"]).unwrap())
    .bind(i64::try_from(fixture.worker_id.0).unwrap())
    .bind(OP)
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();

    let replay = fixture
        .cp
        .remote_acquire(fixture.acquire_input("unsupported-access", "hash-unsupported-access"))
        .await
        .unwrap();

    assert_eq!(replay, first);
    assert_eq!(
        fixture
            .cp
            .tickets()
            .get(ticket_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TicketState::Ready
    );
    assert_eq!(count(&fixture.cp, EventKind::LeaseAcquired).await, 0);
}

#[tokio::test]
async fn remote_authentication_failures_share_unauthorized_error() {
    let missing_node = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let mut missing_node_input = missing_node.acquire_input("missing-node", "hash-missing-node");
    missing_node_input.node_id = NodeId(u64::MAX);
    let missing_node_error = missing_node
        .cp
        .remote_acquire(missing_node_input)
        .await
        .unwrap_err();

    let local_node = fixture_with_options(
        NodeKind::Local,
        WorkerKind::Remote,
        &[(OP, vec!["shared_mount"])],
        &[OP],
        &[],
    )
    .await;
    let local_node_error = local_node
        .cp
        .remote_acquire(local_node.acquire_input("local-node-auth", "hash-local-node-auth"))
        .await
        .unwrap_err();

    let wrong_token = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let mut wrong_token_input = wrong_token.acquire_input("wrong-token", "hash-wrong-token");
    wrong_token_input.token = secrecy::SecretString::from("incorrect-token");
    let wrong_token_error = wrong_token
        .cp
        .remote_acquire(wrong_token_input)
        .await
        .unwrap_err();

    for error in [&missing_node_error, &local_node_error, &wrong_token_error] {
        assert_eq!(error.error_code(), ErrorCode::Unauthorized);
        assert_eq!(
            error.to_string(),
            "unauthorized: remote node authentication failed"
        );
    }
}

#[tokio::test]
async fn remote_acquire_requires_remote_node_and_worker_kind() {
    let local_node = fixture_with_options(
        NodeKind::Local,
        WorkerKind::Remote,
        &[(OP, vec!["shared_mount"])],
        &[OP],
        &[],
    )
    .await;
    local_node.ready_ticket(OP).await;
    let err = local_node
        .cp
        .remote_acquire(local_node.acquire_input("local-node", "hash-local-node"))
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Unauthorized);

    let local_worker = fixture_with_options(
        NodeKind::Remote,
        WorkerKind::Local,
        &[(OP, vec!["shared_mount"])],
        &[OP],
        &[],
    )
    .await;
    let ticket_id = local_worker.ready_ticket(OP).await;
    let err = local_worker
        .cp
        .remote_acquire(local_worker.acquire_input("local-worker", "hash-local-worker"))
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(
        local_worker
            .cp
            .tickets()
            .get(ticket_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TicketState::Ready
    );
}

#[tokio::test]
async fn remote_acquire_skips_ineligible_higher_priority_work_for_eligible_ticket() {
    let fixture = remote_fixture(
        &[
            ("test.denied", vec!["shared_mount"]),
            ("test.allowed", vec!["shared_mount"]),
        ],
        &["test.denied", "test.allowed"],
        &["test.denied"],
    )
    .await;
    fixture.ready_ticket_with_priority("test.denied", 10).await;
    let eligible_ticket = fixture.ready_ticket_with_priority("test.allowed", 0).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("skip-denied", "hash-skip-denied"))
        .await
        .unwrap();

    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected eligible lower-priority lease");
    };
    assert_eq!(dispatch.ticket_id, eligible_ticket);
    assert_eq!(dispatch.operation, "test.allowed");
}

const WF_OP: &str = "synthetic.workflow.operation.back_up_file";

// These fixtures exercise owner access consumption, not media publication.
// Backup retains the same source-read/root-write declaration while keeping
// mutation-publication success out of a synthetic access-protocol fixture.
fn backup_envelope(root: u64) -> serde_json::Value {
    json!({"operation": "back_up_file", "schema": voom_core::PROTOCOL_VERSION,
        "source": {"storage_root_id": root, "provider_relative_locator": "movie.mkv"},
        "destination": {"storage_root_id": root, "provider_relative_locator": "backup/movie.mkv", "overwrite": false}})
}

#[tokio::test]
async fn markerless_policy_verifier_stays_available_to_legacy_claim() {
    let operation = "synthetic.workflow.operation.verify_artifact";
    let fixture = remote_fixture(&[(operation, vec!["shared_mount"])], &[operation], &[]).await;
    let root = create_remote_scan_root(&fixture, "legacy-verifier").await;
    let location = seed_scan_location(&fixture.cp, root, "final.mkv").await;
    let payload = WorkflowTicketPayload::new_for_test(
        "wf",
        "plan",
        "verify",
        "root",
        OperationKind::VerifyArtifact,
        json!({"source_storage_root_id": root, "source_location_id": location}),
    )
    .to_ticket_payload()
    .unwrap();
    let ticket = fixture
        .cp
        .create_ticket(NewTicket {
            job_id: None,
            kind: ticket_op(operation),
            priority: 0,
            payload,
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    fixture
        .cp
        .mark_ready_if_unblocked(ticket.id, T0)
        .await
        .unwrap();
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("legacy-verify", "legacy-verify-hash"))
        .await
        .unwrap();
    assert!(
        matches!(outcome, RemoteAcquireOutcome::Idle { .. }),
        "a markerless legacy verifier has no node execution contract: {outcome:?}"
    );
    assert_eq!(
        fixture
            .cp
            .tickets()
            .get(ticket.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TicketState::Ready
    );
    let lease = fixture
        .cp
        .acquire_lease(voom_store::repo::execution::leases::NewLease {
            ticket_id: ticket.id,
            worker_id: fixture.worker_id,
            ttl: Duration::seconds(60),
            now: T0,
        })
        .await
        .unwrap();
    assert_eq!(
        lease.ticket_id, ticket.id,
        "eligibility filtering must not retire legacy work"
    );
}

#[tokio::test]
async fn enveloped_workflow_verifier_remains_remote_eligible() {
    let operation = "synthetic.workflow.operation.verify_artifact";
    let fixture = remote_fixture(&[(operation, vec!["shared_mount"])], &[operation], &[]).await;
    let root = create_remote_scan_root(&fixture, "enveloped-verifier").await;
    let location = seed_scan_location(&fixture.cp, root, "staged.mkv").await;
    let payload = WorkflowTicketPayload::new_for_test("wf", "plan", "verify", "root", OperationKind::VerifyArtifact,
        json!({"source_storage_root_id": root, "source_location_id": location,
            "media_dispatch": {"operation": "verify_artifact", "schema": voom_core::PROTOCOL_VERSION,
                "target": {"storage_root_id": root, "provider_relative_locator": "staged.mkv"},
                "expected": {"size_bytes": 1, "content_hash": "blake3:fixture", "modified_at": null, "local_file_key": null}}
        })).to_ticket_payload().unwrap();
    let ticket = fixture
        .cp
        .create_ticket(NewTicket {
            job_id: None,
            kind: ticket_op(operation),
            priority: 0,
            payload,
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    fixture
        .cp
        .mark_ready_if_unblocked(ticket.id, T0)
        .await
        .unwrap();
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("enveloped-verify", "enveloped-verify-hash"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("enveloped verification must remain remotely eligible: {outcome:?}")
    };
    assert_eq!(dispatch.ticket_id, ticket.id);
    assert_eq!(
        dispatch.dispatch_payload["rendered_payload"]["media_dispatch"]["operation"],
        "verify_artifact"
    );
}

/// A ready byte-touching ticket whose canonical declaration names the supplied
/// rendered source, as the workflow planner would persist it.
async fn ready_workflow_ticket(
    fixture: &RemoteFixture,
    priority: i64,
    source_storage_root_id: u64,
    source_location_id: u64,
) -> TicketId {
    let payload = WorkflowTicketPayload::new_for_test(
        "wf-owner-local",
        "plan-owner-local",
        "node-owner-local",
        "branch-owner-local",
        OperationKind::BackUpFile,
        json!({
            "operation": "back_up_file",
            "source_storage_root_id": source_storage_root_id,
            "source_location_id": source_location_id,
            "media_dispatch": backup_envelope(source_storage_root_id),
        }),
    )
    .to_ticket_payload()
    .unwrap();
    let ticket = fixture
        .cp
        .create_ticket(NewTicket {
            job_id: None,
            kind: ticket_op(WF_OP),
            priority,
            payload,
            max_attempts: 2,
            created_at: T0,
        })
        .await
        .unwrap();
    fixture
        .cp
        .mark_ready_if_unblocked(ticket.id, T0)
        .await
        .unwrap();
    ticket.id
}

#[tokio::test]
async fn remote_acquire_skips_unresolvable_declaration_and_preserves_order() {
    // The scoring path matches capability rows by ticket kind; the lease write
    // path rechecks under the operation's matching token, so both encodings are
    // registered.
    let fixture = remote_fixture(
        &[
            (WF_OP, vec!["shared_mount"]),
            ("back_up_file", vec!["shared_mount"]),
        ],
        &[WF_OP, "back_up_file"],
        &[],
    )
    .await;
    let root = create_remote_scan_root(&fixture, "owner-local-order").await;
    let location = seed_scan_location(&fixture.cp, root, "owner-local-order.mkv").await;

    // The higher-priority ticket declares a location that names no row: rejected
    // before scoring, so the lower-priority owner-local ticket leases.
    ready_workflow_ticket(&fixture, 10, 999_999_999, 999_999_998).await;
    let real = ready_workflow_ticket(&fixture, 0, root.0, location).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("gate-order", "hash-gate-order"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected the resolvable lower-priority ticket to lease");
    };
    assert_eq!(dispatch.ticket_id, real);
}

#[tokio::test]
async fn remote_acquire_rejects_byte_work_owned_by_another_node() {
    let fixture = remote_fixture(
        &[
            (WF_OP, vec!["shared_mount"]),
            ("back_up_file", vec!["shared_mount"]),
        ],
        &[WF_OP, "back_up_file"],
        &[],
    )
    .await;

    // A real, live root and location owned by a different node (the shared test
    // root's owner 9000001), so only the owner check can reject this candidate.
    voom_store::test_support::seed_test_rooted_location(fixture.cp.pool_for_test())
        .await
        .unwrap();
    sqlx::query(
        "INSERT OR IGNORE INTO node_incarnations (incarnation_id, node_id, status, started_at, last_seen_at) \
         VALUES ('inc-9000001', 9000001, 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
    ready_workflow_ticket(&fixture, 0, 9_000_001, 9_000_001).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("gate-foreign-owner", "hash-gate-foreign-owner"))
        .await
        .unwrap();
    assert!(
        matches!(outcome, RemoteAcquireOutcome::Idle { .. }),
        "non-owner byte work must not become schedulable: {outcome:?}"
    );
    let leased: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(leased, 0);
}

#[tokio::test]
async fn remote_acquire_never_admits_undecodable_workflow_ticket() {
    let operation = "synthetic.workflow.operation.edit_tracks";
    let fixture = remote_fixture(&[(operation, vec!["shared_mount"])], &[operation], &[]).await;
    let ticket = fixture
        .cp
        .create_ticket(NewTicket {
            job_id: None,
            kind: ticket_op(operation),
            priority: 0,
            payload: json!({"not": "a workflow ticket payload"}),
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    fixture
        .cp
        .mark_ready_if_unblocked(ticket.id, T0)
        .await
        .unwrap();

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("gate-undecodable", "hash-gate-undecodable"))
        .await
        .unwrap();

    assert!(
        matches!(outcome, RemoteAcquireOutcome::Idle { .. }),
        "an undecodable workflow ticket must not be admitted: {outcome:?}"
    );
    let leases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(leases, 0);
    let plans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifact_access_plans")
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(plans, 0);
}

/// One undecodable node-local media-dispatch ticket must not poison remote
/// acquisition for every worker that sees it (#982): it is skipped, never
/// leased, and left ready for the local executor's lease-free terminal
/// settlement (ADR 0149), while the valid sibling in the same snapshot is
/// still served.
#[tokio::test]
async fn remote_acquire_skips_undecodable_media_dispatch_ticket_and_serves_sibling() {
    let media = "synthetic.workflow.operation.verify_artifact";
    let fixture = remote_fixture(
        &[(media, vec!["shared_mount"]), (OP, vec!["shared_mount"])],
        &[media, OP],
        &[],
    )
    .await;
    let undecodable = fixture
        .cp
        .create_ticket(NewTicket {
            job_id: None,
            kind: ticket_op(media),
            priority: 100,
            payload: json!({"not": "a workflow ticket payload"}),
            max_attempts: 1,
            created_at: T0,
        })
        .await
        .unwrap();
    fixture
        .cp
        .mark_ready_if_unblocked(undecodable.id, T0)
        .await
        .unwrap();
    let valid = fixture.ready_ticket(OP).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("undecodable-media", "hash-undecodable-media"))
        .await
        .unwrap();

    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected the valid sibling to be served, got {outcome:?}");
    };
    assert_eq!(dispatch.ticket_id, valid);
    let skipped = fixture
        .cp
        .tickets()
        .get(undecodable.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skipped.state, TicketState::Ready);
    assert_eq!(skipped.attempt, 0);
    assert_eq!(count(&fixture.cp, EventKind::LeaseAcquired).await, 1);
}

#[tokio::test]
async fn remote_acquire_invalid_ttl_is_idempotent_and_does_not_lease() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let ticket_id = fixture.ready_ticket(OP).await;

    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input_with_ttl("bad-ttl", "hash-a", 0))
        .await
        .unwrap_err();
    let replay = fixture
        .cp
        .remote_acquire(fixture.acquire_input_with_ttl("bad-ttl", "hash-a", 0))
        .await
        .unwrap_err();
    let conflict = fixture
        .cp
        .remote_acquire(fixture.acquire_input_with_ttl("bad-ttl", "hash-b", 60))
        .await
        .unwrap_err();

    assert_eq!(first.error_code(), ErrorCode::ConfigInvalid);
    assert_eq!(replay.error_code(), ErrorCode::ConfigInvalid);
    assert_eq!(conflict.error_code(), ErrorCode::Conflict);
    assert_eq!(
        fixture
            .cp
            .tickets()
            .get(ticket_id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TicketState::Ready
    );
    assert_eq!(count(&fixture.cp, EventKind::LeaseAcquired).await, 0);
}

#[tokio::test]
async fn remote_complete_reuses_success_path_and_replays_same_idempotency_key() {
    let fixture = leased_fixture().await;
    let complete =
        fixture.complete_input(fixture_lease_id(&fixture).await, "complete-ok", "hash-1");

    let first = fixture.cp.remote_complete(complete.clone()).await.unwrap();
    let second = fixture.cp.remote_complete(complete).await.unwrap();

    assert_eq!(second, first);
    assert_eq!(count(&fixture.cp, EventKind::LeaseReleased).await, 1);
    assert_eq!(count(&fixture.cp, EventKind::TicketSucceeded).await, 1);

    let plan = fixture
        .cp
        .artifact_access_plans()
        .get_by_lease(first.lease_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.status, ArtifactAccessPlanStatus::Consumed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_same_key_remote_complete_mutates_once() {
    for contenders in [2_usize, 6] {
        let fixture = leased_fixture().await;
        let lease_id = fixture_lease_id(&fixture).await;
        let input = fixture.complete_input(
            lease_id,
            &format!("concurrent-complete-{contenders}"),
            &format!("hash-concurrent-complete-{contenders}"),
        );
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(contenders + 1));
        let mut handles = Vec::with_capacity(contenders);

        for _ in 0..contenders {
            let cp = fixture.cp.clone();
            let input = input.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                cp.remote_complete(input).await
            }));
        }
        barrier.wait().await;

        let mut completed = Vec::new();
        let mut in_progress_conflicts = 0_usize;
        let mut unexpected = Vec::new();
        for handle in handles {
            match handle.await {
                Ok(Ok(outcome)) => completed.push(outcome),
                Ok(Err(error))
                    if error.error_code() == ErrorCode::Conflict
                        && error
                            .to_string()
                            .contains("idempotency key is already in progress") =>
                {
                    in_progress_conflicts += 1;
                }
                Ok(Err(error)) => unexpected.push(format!("unexpected error: {error:?}")),
                Err(error) => unexpected.push(format!("contender task failed: {error:?}")),
            }
        }

        let (lease_state, released_at, ticket_id): (String, Option<String>, i64) =
            sqlx::query_as("SELECT state, released_at, ticket_id FROM leases WHERE id = ?")
                .bind(i64::try_from(lease_id.0).unwrap())
                .fetch_one(fixture.cp.pool_for_test())
                .await
                .unwrap();
        let ticket = fixture
            .cp
            .tickets()
            .get(TicketId(u64::try_from(ticket_id).unwrap()))
            .await
            .unwrap()
            .unwrap();

        let plan = fixture
            .cp
            .artifact_access_plans()
            .get_by_lease(lease_id)
            .await
            .unwrap()
            .unwrap();
        let lease_released_count = count(&fixture.cp, EventKind::LeaseReleased).await;
        let ticket_succeeded_count = count(&fixture.cp, EventKind::TicketSucceeded).await;

        assert!(unexpected.is_empty(), "{unexpected:?}");
        assert!(
            !completed.is_empty(),
            "at least one caller must receive the stored outcome"
        );
        assert_eq!(completed.len() + in_progress_conflicts, contenders);
        assert!(completed.iter().all(|outcome| outcome == &completed[0]));
        assert!(completed.iter().all(|outcome| outcome.lease_id == lease_id));
        assert_eq!(lease_state, "released");
        assert!(released_at.is_some());
        assert_eq!(ticket.state, TicketState::Succeeded);
        assert_eq!(plan.status, ArtifactAccessPlanStatus::Consumed);
        assert_eq!(lease_released_count, 1);
        assert_eq!(ticket_succeeded_count, 1);
    }
}

#[tokio::test]
async fn remote_complete_rejects_incomplete_or_mismatched_artifact_evidence() {
    // The plan proves absence of declared byte work (declaration-free ticket),
    // so an echo claiming any owner or evidence is a forgery.
    let claiming_owner = leased_fixture().await;
    let claiming_owner_lease = fixture_lease_id(&claiming_owner).await;
    let mut owner_input =
        claiming_owner.complete_input(claiming_owner_lease, "owner-forgery", "hash-owner");
    owner_input.result = json!({
        "ok": true,
        "artifact_access": {"validated": true, "owner_node_id": 1}
    });
    let err = claiming_owner
        .cp
        .remote_complete(owner_input)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(
        claiming_owner
            .cp
            .leases()
            .get(claiming_owner_lease)
            .await
            .unwrap()
            .unwrap()
            .released_at,
        None
    );

    let claiming_evidence = leased_fixture().await;
    let claiming_evidence_lease = fixture_lease_id(&claiming_evidence).await;
    let mut evidence_input = claiming_evidence.complete_input(
        claiming_evidence_lease,
        "evidence-forgery",
        "hash-evidence",
    );
    evidence_input.result = json!({
        "ok": true,
        "artifact_access": {"validated": true, "access_evidence": {"declaration": []}}
    });
    let err = claiming_evidence
        .cp
        .remote_complete(evidence_input)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(
        count(&claiming_evidence.cp, EventKind::TicketSucceeded).await,
        0
    );

    // A missing validation marker stays rejected regardless of plan shape.
    let unvalidated = leased_fixture().await;
    let unvalidated_lease_id = fixture_lease_id(&unvalidated).await;
    let mut missing_input =
        unvalidated.complete_input(unvalidated_lease_id, "missing-evidence", "hash-missing");
    missing_input.result = json!({"ok": true});
    let err = unvalidated
        .cp
        .remote_complete(missing_input)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
}

#[tokio::test]
async fn remote_heartbeat_rejects_stale_node_and_lease_heartbeat() {
    let fixture = leased_fixture().await;
    let lease_id = fixture_lease_id(&fixture).await;
    fixture
        .cp
        .mark_stale_nodes(T0 + Duration::seconds(61))
        .await
        .unwrap();

    let err = fixture
        .cp
        .remote_acquire(fixture.acquire_input("stale-acquire", "hash-stale-acquire"))
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);

    let heartbeat = fixture
        .cp
        .remote_node_heartbeat(fixture.node_heartbeat_input("node-heartbeat", "hash-node-hb"))
        .await
        .unwrap_err();
    assert_eq!(heartbeat.error_code(), ErrorCode::Conflict);

    let first = fixture
        .cp
        .remote_lease_heartbeat(fixture.lease_heartbeat_input(
            lease_id,
            "lease-heartbeat",
            "hash-lease-hb",
        ))
        .await
        .unwrap_err();
    let replay = fixture
        .cp
        .remote_lease_heartbeat(fixture.lease_heartbeat_input(
            lease_id,
            "lease-heartbeat",
            "hash-lease-hb",
        ))
        .await
        .unwrap_err();

    assert_eq!(first.error_code(), ErrorCode::Conflict);
    assert_eq!(replay.error_code(), ErrorCode::Conflict);
    assert_eq!(count(&fixture.cp, EventKind::LeaseReleased).await, 0);
}

#[tokio::test]
async fn remote_lease_heartbeat_invalid_ttl_is_idempotent_and_does_not_move_expiry() {
    let fixture = leased_fixture().await;
    let lease_id = fixture_lease_id(&fixture).await;
    let before = fixture.cp.leases().get(lease_id).await.unwrap().unwrap();

    let mut input = fixture.lease_heartbeat_input(lease_id, "bad-heartbeat-ttl", "hash-a");
    input.lease_ttl_seconds = 0;
    let first = fixture
        .cp
        .remote_lease_heartbeat(input.clone())
        .await
        .unwrap_err();
    let replay = fixture.cp.remote_lease_heartbeat(input).await.unwrap_err();
    let mut different = fixture.lease_heartbeat_input(lease_id, "bad-heartbeat-ttl", "hash-b");
    different.lease_ttl_seconds = 60;
    let conflict = fixture
        .cp
        .remote_lease_heartbeat(different)
        .await
        .unwrap_err();
    let after = fixture.cp.leases().get(lease_id).await.unwrap().unwrap();

    assert_eq!(first.error_code(), ErrorCode::ConfigInvalid);
    assert_eq!(replay.error_code(), ErrorCode::ConfigInvalid);
    assert_eq!(conflict.error_code(), ErrorCode::Conflict);
    assert_eq!(after.last_heartbeat_at, before.last_heartbeat_at);
    assert_eq!(after.expires_at, before.expires_at);
}

#[tokio::test]
async fn remote_complete_replay_is_fenced_after_node_retirement() {
    let fixture = leased_fixture().await;
    let complete = fixture.complete_input(
        fixture_lease_id(&fixture).await,
        "complete-before-retire",
        "hash-1",
    );

    fixture.cp.remote_complete(complete.clone()).await.unwrap();
    let node = fixture.cp.get_node(fixture.node_id).await.unwrap().unwrap();
    fixture
        .cp
        .retire_node(fixture.node_id, node.epoch, T0)
        .await
        .unwrap();

    let replay = fixture.cp.remote_complete(complete).await.unwrap_err();

    assert_eq!(replay.error_code(), ErrorCode::Conflict);
    assert_eq!(count(&fixture.cp, EventKind::LeaseReleased).await, 1);
}

#[tokio::test]
async fn remote_fail_marks_artifact_plan_and_replays_without_second_mutation() {
    let fixture = leased_fixture().await;
    let lease_id = fixture_lease_id(&fixture).await;
    let fail = fixture.fail_input(lease_id, "fail-artifact", "hash-fail");

    let first = fixture.cp.remote_fail(fail.clone()).await.unwrap();
    let replay = fixture.cp.remote_fail(fail).await.unwrap();

    assert_eq!(replay, first);
    assert_eq!(count(&fixture.cp, EventKind::LeaseReleased).await, 1);
    assert_eq!(count(&fixture.cp, EventKind::TicketFailedTerminal).await, 1);
    let plan = fixture
        .cp
        .artifact_access_plans()
        .get_by_lease(lease_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.status, ArtifactAccessPlanStatus::Rejected);
}

#[tokio::test]
async fn remote_fail_marks_timeouts_and_crashes_as_failed_even_with_artifact_reason() {
    let fixture = leased_fixture().await;
    let lease_id = fixture_lease_id(&fixture).await;

    fixture
        .cp
        .remote_fail(RemoteFailInput {
            node_id: fixture.node_id,
            token: fixture.token.clone(),
            incarnation_id: fixture.incarnation_id,
            worker_id: fixture.worker_id,
            lease_id,
            idempotency_key: "fail-timeout".to_owned(),
            request_hash: "hash-fail-timeout".to_owned(),
            reason: "artifact upload timed out".to_owned(),
            class: FailureClass::WorkerTimeout,
            evidence: json!({"timeout": true}),
        })
        .await
        .unwrap();

    let plan = fixture
        .cp
        .artifact_access_plans()
        .get_by_lease(lease_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.status, ArtifactAccessPlanStatus::Failed);
}

#[test]
fn a_worker_configuration_failure_rejects_the_artifact_plan() {
    assert_eq!(
        super::complete::artifact_failure_status(
            FailureClass::WorkerConfigInvalid,
            "no bound device",
        ),
        ArtifactAccessPlanStatus::Rejected
    );
}

#[tokio::test]
async fn remote_recover_marks_stale_nodes_and_expires_due_leases() {
    let fixture = leased_fixture().await;
    let lease_id = fixture_lease_id(&fixture).await;
    let running_root = create_remote_scan_root(&fixture, "heartbeat-running").await;
    let running = fixture
        .cp
        .request_scan_session(running_root, 300)
        .await
        .unwrap();
    fixture
        .cp
        .start_scan_session(RemoteScanStartInput {
            node_id: fixture.node_id,
            scan_session_id: running.id,
            incarnation_id: fixture.incarnation_id,
            token: fixture.token.clone(),
            idempotency_key: "heartbeat-scan-start".to_owned(),
            request_hash: "heartbeat-scan-start-body".to_owned(),
        })
        .await
        .unwrap();
    let requested_root = create_remote_scan_root(&fixture, "heartbeat-requested").await;
    let requested = fixture
        .cp
        .request_scan_session(requested_root, 30)
        .await
        .unwrap();

    let report = fixture
        .cp
        .remote_recover(T0 + Duration::seconds(61))
        .await
        .unwrap();

    assert_eq!(report.stale_nodes, vec![fixture.node_id]);
    assert_eq!(report.stale_scan_sessions, vec![requested.id]);
    assert_eq!(report.expired_leases, vec![lease_id]);
    assert!(!report.requeued_tickets.is_empty());
    assert_eq!(count(&fixture.cp, EventKind::LeaseExpired).await, 1);
    assert_eq!(
        count(&fixture.cp, EventKind::TicketRequeuedAfterLeaseExpiry).await,
        1
    );
    assert_eq!(
        fixture.cp.scan_session(running.id).await.unwrap().status,
        ScanSessionStatus::Stale
    );
    let recovery_order: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM events WHERE kind IN ('scan_session.stale', 'lease.expired') \
         ORDER BY event_id ASC",
    )
    .fetch_all(fixture.cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(
        recovery_order,
        vec!["scan_session.stale", "scan_session.stale", "lease.expired"]
    );
}

#[tokio::test]
async fn remote_recover_marks_scan_sessions_stale() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let root_id = create_remote_scan_root(&fixture, "timeout-running").await;
    let location_id = seed_scan_location(&fixture.cp, root_id, "old.mkv").await;
    let requested = fixture.cp.request_scan_session(root_id, 10).await.unwrap();
    fixture
        .cp
        .start_scan_session(RemoteScanStartInput {
            node_id: fixture.node_id,
            scan_session_id: requested.id,
            incarnation_id: fixture.incarnation_id,
            token: fixture.token.clone(),
            idempotency_key: "recover-scan-start".to_owned(),
            request_hash: "recover-scan-start-body".to_owned(),
        })
        .await
        .unwrap();
    fixture
        .cp
        .accept_scan_observation_batch(RemoteScanBatchInput {
            node_id: fixture.node_id,
            scan_session_id: requested.id,
            incarnation_id: fixture.incarnation_id,
            token: fixture.token.clone(),
            idempotency_key: "recover-scan-batch".to_owned(),
            request_hash: "a".repeat(64),
            sequence: 0,
            observations: vec![ScanObservation {
                provider_relative_locator: ProviderRelativeLocator::new("old.mkv".to_owned())
                    .unwrap(),
                provider_object_identity: "recover-object".to_owned(),
                size_bytes: 1,
                modified_at: T0,
                stability_started_at: T0,
                stability_confirmed_at: T0,
                evidence: None,
            }],
        })
        .await
        .unwrap();
    let requested_root = create_remote_scan_root(&fixture, "timeout-requested").await;
    let requested_only = fixture
        .cp
        .request_scan_session(requested_root, 10)
        .await
        .unwrap();

    let report = fixture
        .cp
        .remote_recover(T0 + Duration::seconds(10))
        .await
        .unwrap();

    assert_eq!(
        report.stale_scan_sessions,
        vec![requested.id, requested_only.id]
    );
    for id in [requested.id, requested_only.id] {
        assert_eq!(
            fixture.cp.scan_session(id).await.unwrap().status,
            ScanSessionStatus::Stale
        );
    }
    assert_eq!(
        scan_location_state(&fixture.cp, location_id).await,
        (None, 0, None)
    );
    assert_eq!(scan_root_pointer(&fixture.cp, root_id).await, None);
    let stale_events = count(&fixture.cp, EventKind::ScanSessionStale).await;
    let rerun = fixture
        .cp
        .remote_recover(T0 + Duration::seconds(10))
        .await
        .unwrap();
    assert!(rerun.stale_scan_sessions.is_empty());
    assert_eq!(
        count(&fixture.cp, EventKind::ScanSessionStale).await,
        stale_events
    );
}

#[tokio::test]
async fn remote_complete_same_key_different_body_rejects_without_second_mutation() {
    let fixture = leased_fixture().await;
    let lease_id = fixture_lease_id(&fixture).await;
    fixture
        .cp
        .remote_complete(fixture.complete_input(lease_id, "complete-conflict", "hash-1"))
        .await
        .unwrap();

    let err = fixture
        .cp
        .remote_complete(fixture.complete_input(lease_id, "complete-conflict", "hash-2"))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::Conflict);
    assert_eq!(count(&fixture.cp, EventKind::LeaseReleased).await, 1);
    assert_eq!(count(&fixture.cp, EventKind::TicketSucceeded).await, 1);
}

async fn leased_fixture() -> RemoteFixture {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    fixture.ready_ticket(OP).await;
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("leased-fixture", "hash-acquire"))
        .await
        .unwrap();
    assert!(matches!(outcome, RemoteAcquireOutcome::Leased(_)));
    fixture
}

async fn fixture_lease_id(fixture: &RemoteFixture) -> LeaseId {
    let leases = sqlx::query_scalar::<_, i64>("SELECT id FROM leases ORDER BY id DESC LIMIT 1")
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
    LeaseId(u64::try_from(leases).unwrap())
}

async fn seed_legacy_acquire_replay(
    fixture: &RemoteFixture,
    idempotency_key: &str,
    request_hash: &str,
    data: serde_json::Value,
) {
    let response = serde_json::to_string(&RemoteMutationReplay::Ok { data }).unwrap();
    sqlx::query(
        "INSERT INTO remote_idempotency_keys \
         (node_id, route_key, worker_scope_id, worker_id, idempotency_key, request_hash, \
          response_json, status, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'completed', '1970-01-01T00:00:00Z')",
    )
    .bind(i64::try_from(fixture.node_id.0).unwrap())
    .bind(ROUTE_ACQUIRE)
    .bind(i64::try_from(fixture.worker_id.0).unwrap())
    .bind(i64::try_from(fixture.worker_id.0).unwrap())
    .bind(incarnation_replay_key(
        fixture.incarnation_id,
        idempotency_key,
    ))
    .bind(request_hash)
    .bind(response)
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
}

async fn stored_replay(fixture: &RemoteFixture, key: &str) -> RemoteMutationReplay {
    let json: String = sqlx::query_scalar(
        "SELECT response_json FROM remote_idempotency_keys WHERE idempotency_key = ?",
    )
    .bind(incarnation_replay_key(fixture.incarnation_id, key))
    .fetch_one(fixture.cp.pool_for_test())
    .await
    .unwrap();
    serde_json::from_str(&json).unwrap()
}

async fn remote_fixture(
    capabilities: &[(&str, Vec<&str>)],
    can_execute: &[&str],
    denies: &[&str],
) -> RemoteFixture {
    fixture_with_options(
        NodeKind::Remote,
        WorkerKind::Remote,
        capabilities,
        can_execute,
        denies,
    )
    .await
}

async fn create_remote_scan_root(fixture: &RemoteFixture, suffix: &str) -> StorageRootId {
    let library = fixture
        .cp
        .create_library(NewLibrary {
            slug: format!("remote-recover-{suffix}"),
            display_name: format!("Remote recover {suffix}"),
            media_kind: LibraryMediaKind::Movie,
            description: None,
            enabled: true,
        })
        .await
        .unwrap();
    let root = fixture
        .cp
        .create_library_root(remote_scan_root_input(library.id, fixture.node_id, suffix))
        .await
        .unwrap();
    fixture
        .cp
        .activate_library_root(root.id, format!("remote-recover-{suffix}"))
        .await
        .unwrap();
    root.id
}

fn remote_scan_root_input(
    library_id: LibraryId,
    owner_node_id: NodeId,
    suffix: &str,
) -> NewLibraryRoot {
    NewLibraryRoot {
        library_id,
        owner_node_id,
        provider_kind: StorageProviderKind::LocalFilesystem,
        provider_locator: ProviderLocator::new(format!("/remote-recover/{suffix}")).unwrap(),
        display_locator: format!("/remote-recover/{suffix}"),
        include_globs: Vec::new(),
        exclude_globs: Vec::new(),
        extension_allowlist: Vec::new(),
        scan_mode: LibraryScanMode::ManualRecursive,
        symlink_policy: SymlinkPolicy::Reject,
        hidden_file_policy: HiddenFilePolicy::Ignore,
        max_depth: None,
        stability_seconds: 0,
        debounce_seconds: 0,
        default_output_root_id: None,
        default_staging_root_id: None,
        default_backup_root_id: None,
        enabled: true,
    }
}

async fn seed_scan_location(
    cp: &crate::ControlPlane,
    storage_root_id: StorageRootId,
    locator: &str,
) -> u64 {
    let asset_id = sqlx::query("INSERT INTO file_assets (created_at, epoch) VALUES (?, 0)")
        .bind("1970-01-01T00:00:00Z")
        .execute(cp.pool_for_test())
        .await
        .unwrap()
        .last_insert_rowid();
    let version_id = sqlx::query(
        "INSERT INTO file_versions (file_asset_id, content_hash, size_bytes, produced_by, \
         produced_from_version_id, created_at, retired_at, epoch) \
         VALUES (?, ?, 1, 'ingest', NULL, '1970-01-01T00:00:00Z', NULL, 0)",
    )
    .bind(asset_id)
    .bind(format!("remote-recover-{locator}"))
    .execute(cp.pool_for_test())
    .await
    .unwrap()
    .last_insert_rowid();
    let location_id = sqlx::query(
        "INSERT INTO file_locations (file_version_id, address_state, storage_root_id, \
         provider_relative_locator, observed_at, epoch) \
         VALUES (?, 'rooted', ?, ?, '1970-01-01T00:00:00Z', 0)",
    )
    .bind(version_id)
    .bind(i64::try_from(storage_root_id.0).unwrap())
    .bind(locator)
    .execute(cp.pool_for_test())
    .await
    .unwrap()
    .last_insert_rowid();
    u64::try_from(location_id).unwrap()
}

async fn scan_location_state(
    cp: &crate::ControlPlane,
    location_id: u64,
) -> (Option<String>, i64, Option<i64>) {
    sqlx::query_as(
        "SELECT retired_at, epoch, retired_by_scan_session_id \
         FROM file_locations WHERE id = ?",
    )
    .bind(i64::try_from(location_id).unwrap())
    .fetch_one(cp.pool_for_test())
    .await
    .unwrap()
}

async fn scan_root_pointer(cp: &crate::ControlPlane, root_id: StorageRootId) -> Option<i64> {
    sqlx::query_scalar("SELECT last_scan_session_id FROM library_roots WHERE id = ?")
        .bind(i64::try_from(root_id.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn fixture_with_options(
    node_kind: NodeKind,
    worker_kind: WorkerKind,
    capabilities: &[(&str, Vec<&str>)],
    can_execute: &[&str],
    denies: &[&str],
) -> RemoteFixture {
    let (cp, tmp) = cp_at(T0).await;
    let registered = cp
        .register_node(node_input("remote-node", node_kind))
        .await
        .unwrap();
    let worker = cp
        .register_worker_for_node(RegisterWorkerForNodeInput {
            node_id: registered.node.id,
            token: registered.token.clone(),
            name: "remote-worker".to_owned(),
            kind: worker_kind,
            capabilities: capabilities
                .iter()
                .map(|(operation, artifact_access)| NewWorkerCapabilityDraft {
                    operation: ticket_op(operation),
                    codecs: vec!["json".to_owned()],
                    hardware: Vec::new(),
                    artifact_access: artifact_access
                        .iter()
                        .map(|mode| (*mode).to_owned())
                        .collect(),
                    extra: json!({}),
                })
                .collect(),
            grants: vec![NewWorkerGrantDraft {
                can_execute: can_execute.iter().map(|op| ticket_op(op)).collect(),
                can_access_read: Vec::new(),
                can_access_write: Vec::new(),
                denies: denies.iter().map(|op| ticket_op(op)).collect(),
                max_parallel: json!({"*": 1}),
            }],
        })
        .await
        .unwrap();
    let incarnation_id: NodeIncarnationId = "0123456789abcdef0123456789abcdef".parse().unwrap();
    let mut tx = voom_store::test_support::begin_test_tx(cp.pool_for_test())
        .await
        .unwrap();
    cp.node_incarnations()
        .insert_in_tx(
            &mut tx,
            NewNodeIncarnation {
                id: incarnation_id,
                node_id: registered.node.id,
                started_at: T0,
            },
        )
        .await
        .unwrap();
    cp.nodes()
        .activate_incarnation_in_tx(&mut tx, registered.node.id, None, incarnation_id, T0)
        .await
        .unwrap();
    cp.workers()
        .bind_incarnation_in_tx(&mut tx, worker.id, registered.node.id, incarnation_id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    if node_kind == NodeKind::Remote && worker_kind == WorkerKind::Remote {
        cp.remote_worker_readiness(RemoteWorkerReadinessInput {
            node_id: registered.node.id,
            token: registered.token.clone(),
            incarnation_id,
            worker_id: worker.id,
            readiness: WorkerReadiness::Ready,
            quality_metrics: Vec::new(),
            scorers: Vec::new(),
        })
        .await
        .unwrap();
    }

    RemoteFixture {
        cp,
        _tmp: tmp,
        node_id: registered.node.id,
        token: registered.token,
        incarnation_id,
        worker_id: worker.id,
    }
}

async fn cp_at(now: OffsetDateTime) -> (crate::ControlPlane, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", tmp.path().display());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    let cp = crate::ControlPlane::open_with_pool_and_rng(
        pool.into(),
        std::sync::Arc::new(FrozenClock::new(now)),
        std::sync::Arc::new(std::sync::Mutex::new(
            voom_core::rng_test_support::FrozenRng::new(0x0808_0808),
        )),
    )
    .await
    .unwrap();
    (cp, tmp)
}

fn remote_node_input(name: &str) -> RegisterNodeInput {
    node_input(name, NodeKind::Remote)
}

fn node_input(name: &str, kind: NodeKind) -> RegisterNodeInput {
    RegisterNodeInput {
        name: name.to_owned(),
        kind,
        heartbeat_ttl_seconds: 60,
        metadata: json!({}),
    }
}

// --- Issue #478: atomic owner-local acquisition and changed-gate decisions ---

#[tokio::test]
async fn remote_acquire_leased_binds_one_lease_plan_and_decision_atomically() {
    let fixture = remote_fixture(
        &[
            (WF_OP, vec!["shared_mount"]),
            ("back_up_file", vec!["shared_mount"]),
        ],
        &[WF_OP, "back_up_file"],
        &[],
    )
    .await;
    let root = create_remote_scan_root(&fixture, "atomic-bind").await;
    let location = seed_scan_location(&fixture.cp, root, "atomic-bind.mkv").await;
    let ticket = ready_workflow_ticket(&fixture, 0, root.0, location).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("atomic-bind", "hash-atomic-bind"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected the owner-local ticket to lease: {outcome:?}");
    };
    assert_eq!(dispatch.ticket_id, ticket);
    // Criterion 4: the namespaced byte-work ticket dispatches under its bare
    // wire token, exactly like the canonical encoding.
    assert_eq!(dispatch.operation, "back_up_file");
    assert!(dispatch.artifact_access_plan.owner_node_id.is_some());
    assert!(dispatch.artifact_access_plan.access_evidence.is_some());

    let pool = fixture.cp.pool_for_test();
    // Criterion 3: exactly one lease, bound to the exact plan and decision.
    let lease_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(lease_count, 1);
    let plan: (i64, Option<i64>, String, i64, i64, i64, i64, Option<String>) = sqlx::query_as(
        "SELECT p.id, p.owner_node_id, p.access_evidence, p.lease_id, p.ticket_id, \
                p.worker_id, p.node_id, p.status \
         FROM artifact_access_plans p",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(plan.7.as_deref(), Some("selected"));
    assert_eq!(plan.3, i64::try_from(dispatch.lease_id.0).unwrap());
    assert_eq!(plan.4, i64::try_from(ticket.0).unwrap());
    assert_eq!(plan.5, i64::try_from(fixture.worker_id.0).unwrap());
    assert_eq!(plan.6, i64::try_from(fixture.node_id.0).unwrap());
    let owner_node_id = plan.1.unwrap();
    assert_ne!(owner_node_id, 0, "owner-local plan names its owner");
    assert_eq!(owner_node_id, i64::try_from(fixture.node_id.0).unwrap());
    let plan_evidence: serde_json::Value = serde_json::from_str(&plan.2).unwrap();

    let decision = fixture
        .cp
        .scheduler_decision(dispatch.scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.outcome, SchedulerDecisionOutcome::Selected);
    assert_eq!(
        decision.selected_lease_id,
        Some(dispatch.lease_id),
        "the selected decision names its lease at creation"
    );
    assert_eq!(decision.ticket_id, Some(ticket));
    assert_eq!(decision.selected_worker_id, Some(fixture.worker_id));
    assert_eq!(decision.selected_node_id, Some(fixture.node_id));
    let voom_store::repo::execution::scheduler_decisions::SchedulerDecision {
        access_evidence: decision_evidence,
        ..
    } = decision;
    let Some(voom_core::owner_access_evidence::DecisionAccessEvidence::Owner(evidence)) =
        decision_evidence
    else {
        panic!("selected byte-work decision carries owner evidence");
    };
    // Plan and decision carry the same canonical access evidence.
    assert_eq!(
        serde_json::to_value(&evidence).unwrap(),
        plan_evidence,
        "plan and decision bind the identical canonical evidence"
    );
}

#[tokio::test]
async fn remote_acquire_missing_capability_decides_without_leasing() {
    // A grant discovers the operation, but cannot replace its missing capability.
    let fixture = remote_fixture(&[], &[WF_OP], &[]).await;
    let root = create_remote_scan_root(&fixture, "changed-gate").await;
    let location = seed_scan_location(&fixture.cp, root, "changed-gate.mkv").await;
    let ticket = ready_workflow_ticket(&fixture, 0, root.0, location).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("changed-gate", "hash-changed-gate"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::NoCandidate {
        worker_id: _,
        scheduler_decision_id,
    } = outcome
    else {
        panic!("expected the missing capability to reject without leasing: {outcome:?}");
    };

    let decision = fixture
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        decision.outcome,
        SchedulerDecisionOutcome::NoEligibleCandidate
    );
    assert_eq!(decision.reason_code, SchedulerReasonCode::MissingCapability);
    assert_eq!(decision.ticket_id, None);
    assert_eq!(decision.candidate_count, 1);
    let key = decision.suppression_key.unwrap();
    assert!(
        !key.is_empty(),
        "missing-capability decisions are suppressed"
    );
    assert!(
        key.contains("reason:missing_capability"),
        "suppression key carries the documented stable reason: {key}"
    );
    let explanation = decision.explanation;
    assert_eq!(explanation["candidates"][0]["ticket_id"], ticket.0);
    assert!(
        explanation["candidates"][0]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("missing_capability"))
    );
    assert_eq!(explanation["operation"], WF_OP);

    let pool = fixture.cp.pool_for_test();
    let lease_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(lease_count, 0, "a missing capability never leases");
    let plan_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifact_access_plans")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        plan_count, 0,
        "a missing capability never binds an access plan"
    );
    let selected_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scheduler_decisions WHERE outcome = 'selected'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        selected_count, 0,
        "a missing capability never leaves a selection"
    );
    // The rejected ticket stays ready for a correctly-configured worker.
    let state: String = sqlx::query_scalar("SELECT state FROM tickets WHERE id = ?")
        .bind(i64::try_from(ticket.0).unwrap())
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(state, "ready");
}

#[tokio::test]
async fn remote_acquire_missing_grant_decides_without_leasing() {
    // A capability discovers the operation, but cannot replace its missing grant.
    let fixture = remote_fixture(&[(WF_OP, vec!["shared_mount"])], &[], &[]).await;
    let root = create_remote_scan_root(&fixture, "changed-grant").await;
    let location = seed_scan_location(&fixture.cp, root, "changed-grant.mkv").await;
    let _ticket = ready_workflow_ticket(&fixture, 0, root.0, location).await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("changed-grant", "hash-changed-grant"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::NoCandidate {
        scheduler_decision_id,
        ..
    } = outcome
    else {
        panic!("expected the missing grant to decide: {outcome:?}");
    };
    let decision = fixture
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.reason_code, SchedulerReasonCode::MissingGrant);
    assert_eq!(decision.ticket_id, None);
    let pool = fixture.cp.pool_for_test();
    let lease_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(lease_count, 0);
}

#[tokio::test]
async fn remote_acquire_dispatches_custom_local_operations_under_their_exact_token() {
    let fixture = remote_fixture(&[("disk.test", vec!["shared_mount"])], &["disk.test"], &[]).await;
    fixture.ready_ticket("disk.test").await;

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("custom-local", "hash-custom-local"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected the custom local ticket to lease: {outcome:?}");
    };
    // Criterion 4: an exact custom local operation keeps its exact token.
    assert_eq!(dispatch.operation, "disk.test");
    // No declared byte work: the plan proves absence with the NULL pair.
    assert_eq!(dispatch.artifact_access_plan.owner_node_id, None);
    assert_eq!(dispatch.artifact_access_plan.access_evidence, None);
}

#[test]
fn changed_gate_outcomes_map_to_the_documented_stable_reasons() {
    use super::acquire::{changed_gate_explanation, outcome_reason_code};
    use voom_store::repo::execution::leases::{
        LeaseAcquireOutcome, LeaseIneligibilityReason, WorkerCapacitySaturation,
    };

    let cases: [(LeaseAcquireOutcome, SchedulerReasonCode); 6] = [
        (
            LeaseAcquireOutcome::TicketNotReady {
                ticket_id: TicketId(1),
            },
            SchedulerReasonCode::NoReadyTicket,
        ),
        (
            LeaseAcquireOutcome::WorkerIneligible {
                worker_id: WorkerId(2),
                operation: ticket_op("probe_file"),
                reason: LeaseIneligibilityReason::WorkerStale,
            },
            SchedulerReasonCode::WorkerNotExecutable,
        ),
        (
            LeaseAcquireOutcome::WorkerIneligible {
                worker_id: WorkerId(2),
                operation: ticket_op("probe_file"),
                reason: LeaseIneligibilityReason::WorkerRetired,
            },
            SchedulerReasonCode::WorkerNotExecutable,
        ),
        (
            LeaseAcquireOutcome::WorkerIneligible {
                worker_id: WorkerId(2),
                operation: ticket_op("probe_file"),
                reason: LeaseIneligibilityReason::OperationDenied,
            },
            SchedulerReasonCode::OperationDenied,
        ),
        (
            LeaseAcquireOutcome::WorkerIneligible {
                worker_id: WorkerId(2),
                operation: ticket_op("probe_file"),
                reason: LeaseIneligibilityReason::MissingCapability,
            },
            SchedulerReasonCode::MissingCapability,
        ),
        (
            LeaseAcquireOutcome::CapacityFull(WorkerCapacitySaturation {
                worker_id: WorkerId(2),
                operation: ticket_op("probe_file"),
                active_leases: 1,
                max_parallel: 1,
            }),
            SchedulerReasonCode::WorkerCapacityFull,
        ),
    ];
    for (outcome, expected) in cases {
        assert_eq!(outcome_reason_code(&outcome), expected, "{outcome:?}");
        let explanation = changed_gate_explanation(&outcome, expected);
        assert_eq!(explanation["reason"], expected.as_str());
        assert_eq!(explanation["outcome"], "no_eligible_candidate");
        assert!(explanation.get("scoring_version").is_some());
    }
}

// ---- #479: terminal-safe owner-local acquisition replay ----

fn leased_dispatch(outcome: &RemoteAcquireOutcome) -> &RemoteLeaseDispatch {
    let RemoteAcquireOutcome::Leased(dispatch) = outcome else {
        panic!("expected a leased acquire outcome, got {outcome:?}");
    };
    dispatch
}

async fn evidence_counts(fixture: &RemoteFixture) -> (i64, i64, i64, i64) {
    let pool = fixture.cp.pool_for_test();
    let leases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(pool)
        .await
        .unwrap();
    let plans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifact_access_plans")
        .fetch_one(pool)
        .await
        .unwrap();
    let decisions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scheduler_decisions")
        .fetch_one(pool)
        .await
        .unwrap();
    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events")
        .fetch_one(pool)
        .await
        .unwrap();
    (leases, plans, decisions, events)
}

/// The stored `data` payload of a completed acquire replay row.
async fn stored_acquire_data(fixture: &RemoteFixture, key: &str) -> serde_json::Value {
    let json: String = sqlx::query_scalar(
        "SELECT response_json FROM remote_idempotency_keys WHERE idempotency_key = ?",
    )
    .bind(incarnation_replay_key(fixture.incarnation_id, key))
    .fetch_one(fixture.cp.pool_for_test())
    .await
    .unwrap();
    let mut envelope: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(envelope["status"], json!("ok"));
    envelope.get_mut("data").unwrap().take()
}

async fn overwrite_acquire_data(fixture: &RemoteFixture, key: &str, data: serde_json::Value) {
    let json: String = sqlx::query_scalar(
        "SELECT response_json FROM remote_idempotency_keys WHERE idempotency_key = ?",
    )
    .bind(incarnation_replay_key(fixture.incarnation_id, key))
    .fetch_one(fixture.cp.pool_for_test())
    .await
    .unwrap();
    let mut envelope: serde_json::Value = serde_json::from_str(&json).unwrap();
    envelope["data"] = data;
    sqlx::query("UPDATE remote_idempotency_keys SET response_json = ? WHERE idempotency_key = ?")
        .bind(envelope.to_string())
        .bind(incarnation_replay_key(fixture.incarnation_id, key))
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();
}

/// A byte-work fixture: live root owned by the acquiring node plus one rooted
/// location, so the declared declaration resolves owner-local (the control-plane
/// twin of the API route's owner-local seeding).
async fn byte_work_fixture() -> (RemoteFixture, StorageRootId, u64) {
    let namespaced = "synthetic.workflow.operation.back_up_file";
    let fixture = remote_fixture(
        &[
            (namespaced, vec!["shared_mount"]),
            ("back_up_file", vec!["shared_mount"]),
        ],
        &[namespaced, "back_up_file"],
        &[],
    )
    .await;
    let library = fixture
        .cp
        .create_library(NewLibrary {
            slug: "owner-local-replay".to_owned(),
            display_name: "Owner local replay".to_owned(),
            media_kind: LibraryMediaKind::Movie,
            description: None,
            enabled: true,
        })
        .await
        .unwrap();
    let root = fixture
        .cp
        .create_library_root(NewLibraryRoot {
            library_id: library.id,
            owner_node_id: fixture.node_id,
            provider_kind: StorageProviderKind::LocalFilesystem,
            provider_locator: ProviderLocator::new("/owner-local-replay".to_owned()).unwrap(),
            display_locator: "/owner-local-replay".to_owned(),
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            extension_allowlist: Vec::new(),
            scan_mode: LibraryScanMode::ManualRecursive,
            symlink_policy: SymlinkPolicy::Reject,
            hidden_file_policy: HiddenFilePolicy::Ignore,
            max_depth: None,
            stability_seconds: 0,
            debounce_seconds: 0,
            default_output_root_id: None,
            default_staging_root_id: None,
            default_backup_root_id: None,
            enabled: true,
        })
        .await
        .unwrap();
    fixture
        .cp
        .activate_library_root(root.id, "owner-local-replay".to_owned())
        .await
        .unwrap();
    let pool = fixture.cp.pool_for_test();
    let asset_id = sqlx::query("INSERT INTO file_assets (created_at, epoch) VALUES (?, 0)")
        .bind("1970-01-01T00:00:00Z")
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
    let version_id = sqlx::query(
        "INSERT INTO file_versions (file_asset_id, content_hash, size_bytes, produced_by, \
         produced_from_version_id, created_at, retired_at, epoch) \
         VALUES (?, ?, 1, 'ingest', NULL, '1970-01-01T00:00:00Z', NULL, 0)",
    )
    .bind(asset_id)
    .bind("owner-local-replay")
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let location_id = sqlx::query(
        "INSERT INTO file_locations (file_version_id, address_state, storage_root_id, \
         provider_relative_locator, observed_at, epoch) \
         VALUES (?, 'rooted', ?, ?, '1970-01-01T00:00:00Z', 0)",
    )
    .bind(version_id)
    .bind(i64::try_from(root.id.0).unwrap())
    .bind("movie.mkv")
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    ready_byte_work_ticket(&fixture, root.id, u64::try_from(location_id).unwrap()).await;
    (fixture, root.id, u64::try_from(location_id).unwrap())
}

/// Create and ready one owner-local byte-work ticket against the fixture's
/// rooted location.
async fn ready_byte_work_ticket(fixture: &RemoteFixture, root_id: StorageRootId, location_id: u64) {
    let namespaced = "synthetic.workflow.operation.back_up_file";
    let payload = json!({
        "workflow_id": "wf-replay",
        "plan_id": "plan-replay",
        "node_id": "node-replay",
        "branch_id": "branch-replay",
        "operation": "back_up_file",
        "rendered_payload": {
            "operation": "back_up_file",
            "source_storage_root_id": root_id.0,
            "source_location_id": location_id,
            "destination_storage_root_id": root_id.0,
            "media_dispatch": backup_envelope(root_id.0),
        },
        "timing": {"duration_ms": 25, "progress_interval_ms": 10},
        "declared_artifact_access": [
            {"target": {"kind": "storage_root", "storage_root_id": root_id.0}, "rights": ["write"]},
            {"target": {"kind": "file_location", "storage_root_id": root_id.0,
                        "file_location_id": location_id}, "rights": ["read"]}
        ],
    });
    let ticket = fixture
        .cp
        .create_ticket(NewTicket {
            job_id: None,
            kind: ticket_op(namespaced),
            priority: 0,
            payload,
            max_attempts: 2,
            created_at: T0,
        })
        .await
        .unwrap();
    fixture
        .cp
        .mark_ready_if_unblocked(ticket.id, T0)
        .await
        .unwrap();
}

#[tokio::test]
async fn remote_acquire_leased_replay_proves_evidence_and_creates_nothing() {
    let (fixture, _root, _location) = byte_work_fixture().await;
    let key = "replay-proves-evidence";
    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input(key, "hash-rpe"))
        .await
        .unwrap();
    let dispatch = leased_dispatch(&first).clone();
    assert!(dispatch.artifact_access_plan.owner_node_id.is_some());
    assert!(dispatch.artifact_access_plan.access_evidence.is_some());

    let before = evidence_counts(&fixture).await;
    let replay = fixture
        .cp
        .remote_acquire(fixture.acquire_input(key, "hash-rpe"))
        .await
        .unwrap();
    assert_eq!(replay, first);
    assert_eq!(evidence_counts(&fixture).await, before);
}

#[tokio::test]
async fn remote_acquire_leased_replay_survives_completion_and_failure() {
    // Replay after normal completion.
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    fixture.ready_ticket(OP).await;
    let complete_key = "replay-after-complete";
    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input(complete_key, "hash-rac"))
        .await
        .unwrap();
    let lease_id = leased_dispatch(&first).lease_id;
    fixture
        .cp
        .remote_complete(fixture.complete_input(lease_id, "complete-rac", "hash-cr"))
        .await
        .unwrap();
    let replay = fixture
        .cp
        .remote_acquire(fixture.acquire_input(complete_key, "hash-rac"))
        .await
        .unwrap();
    assert_eq!(replay, first);

    // Replay after failure.
    let failed = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    failed.ready_ticket(OP).await;
    let fail_key = "replay-after-fail";
    let failed_first = failed
        .cp
        .remote_acquire(failed.acquire_input(fail_key, "hash-raf"))
        .await
        .unwrap();
    let failed_lease = leased_dispatch(&failed_first).lease_id;
    failed
        .cp
        .remote_fail(failed.fail_input(failed_lease, "fail-raf", "hash-fr"))
        .await
        .unwrap();
    let failed_replay = failed
        .cp
        .remote_acquire(failed.acquire_input(fail_key, "hash-raf"))
        .await
        .unwrap();
    assert_eq!(failed_replay, failed_first);
}

#[tokio::test]
async fn remote_acquire_replay_rejects_semantic_corruption_as_database_error() {
    fn zero(field: &str) -> impl Fn(&mut serde_json::Value) {
        move |d: &mut serde_json::Value| d[field] = json!(0)
    }
    type CorruptFn = Box<dyn Fn(&mut serde_json::Value)>;
    let cases: Vec<(&str, CorruptFn)> = vec![
        ("zero-lease-id", Box::new(zero("lease_id"))),
        (
            "zero-scheduler-decision-id",
            Box::new(zero("scheduler_decision_id")),
        ),
        ("zero-ticket-id", Box::new(zero("ticket_id"))),
        ("zero-worker-id", Box::new(zero("worker_id"))),
        (
            "zero-plan-id",
            Box::new(|d| d["artifact_access_plan"]["id"] = json!(0)),
        ),
        (
            "wrong-owner",
            Box::new(|d: &mut serde_json::Value| {
                d["artifact_access_plan"]["owner_node_id"] = json!(987_654);
            }),
        ),
        (
            "evidence-mismatch",
            Box::new(|d: &mut serde_json::Value| {
                let epoch = u64::try_from(
                    d["artifact_access_plan"]["access_evidence"]["root_epochs"][0]["root_epoch"]
                        .as_i64()
                        .unwrap(),
                )
                .unwrap();
                d["artifact_access_plan"]["access_evidence"]["root_epochs"][0]["root_epoch"] =
                    json!(epoch + 1);
            }),
        ),
        (
            "altered-operation",
            Box::new(|d: &mut serde_json::Value| d["operation"] = json!("remux")),
        ),
        (
            "altered-payload",
            Box::new(|d: &mut serde_json::Value| {
                d["dispatch_payload"] = json!({"tampered": true});
            }),
        ),
    ];

    for (name, mutate) in cases {
        let (fixture, _root, _location) = byte_work_fixture().await;
        let key = format!("corrupt-{name}");
        let hash = format!("hash-{name}");
        let first = fixture
            .cp
            .remote_acquire(fixture.acquire_input(&key, &hash))
            .await
            .unwrap();
        assert!(
            matches!(first, RemoteAcquireOutcome::Leased(_),),
            "{name}: fixture must lease"
        );
        let mut data = stored_acquire_data(&fixture, &key).await;
        mutate(&mut data);
        overwrite_acquire_data(&fixture, &key, data).await;

        let before = evidence_counts(&fixture).await;
        let err = fixture
            .cp
            .remote_acquire(fixture.acquire_input(&key, &hash))
            .await
            .unwrap_err();
        assert_eq!(
            err.error_code(),
            ErrorCode::DbUnreachable,
            "{name}: semantic corruption must be a database error, got {err:?}"
        );
        assert_eq!(
            evidence_counts(&fixture).await,
            before,
            "{name}: replay created nothing"
        );
        // Semantic corruption never repoints the stored response.
        let stored = stored_acquire_data(&fixture, &key).await;
        assert!(
            !stored.to_string().contains("\"status\":\"error\""),
            "{name}: stored response must be retained"
        );
    }
}

#[tokio::test]
async fn remote_acquire_replay_rejects_row_drift_as_database_error() {
    // Row-level drift the response cannot see: every mutation keeps the
    // schema's own constraints but breaks one identity the replay must prove.
    for name in [
        "plan-deleted",
        "plan-evidence-tampered",
        "decision-deleted",
        "ticket-kind-drift",
        "ticket-payload-drift",
    ] {
        let (fixture, _root, _location) = byte_work_fixture().await;
        let key = format!("drift-{name}");
        let hash = format!("hash-{name}");
        let first = fixture
            .cp
            .remote_acquire(fixture.acquire_input(&key, &hash))
            .await
            .unwrap();
        let dispatch = leased_dispatch(&first).clone();
        let pool = fixture.cp.pool_for_test();
        match name {
            "plan-deleted" => {
                sqlx::query("DELETE FROM artifact_access_plans WHERE lease_id = ?")
                    .bind(i64::try_from(dispatch.lease_id.0).unwrap())
                    .execute(pool)
                    .await
                    .unwrap();
            }
            "plan-evidence-tampered" => {
                sqlx::query(
                    "UPDATE artifact_access_plans SET access_evidence = ? WHERE lease_id = ?",
                )
                .bind(json!({"declaration": [], "root_epochs": []}).to_string())
                .bind(i64::try_from(dispatch.lease_id.0).unwrap())
                .execute(pool)
                .await
                .unwrap();
            }
            "decision-deleted" => {
                sqlx::query("DELETE FROM scheduler_decisions WHERE id = ?")
                    .bind(i64::try_from(dispatch.scheduler_decision_id).unwrap())
                    .execute(pool)
                    .await
                    .unwrap();
            }
            "ticket-kind-drift" => {
                sqlx::query(
                    "UPDATE tickets SET kind = 'synthetic.workflow.operation.remux' WHERE id = ?",
                )
                .bind(i64::try_from(dispatch.ticket_id.0).unwrap())
                .execute(pool)
                .await
                .unwrap();
            }
            _ => {
                sqlx::query("UPDATE tickets SET payload = ? WHERE id = ?")
                    .bind(json!({"tampered": true}).to_string())
                    .bind(i64::try_from(dispatch.ticket_id.0).unwrap())
                    .execute(pool)
                    .await
                    .unwrap();
            }
        }

        let err = fixture
            .cp
            .remote_acquire(fixture.acquire_input(&key, &hash))
            .await
            .unwrap_err();
        assert_eq!(
            err.error_code(),
            ErrorCode::DbUnreachable,
            "{name}: got {err:?}"
        );
    }
}

#[tokio::test]
async fn remote_acquire_idle_replay_rejects_corrupt_decision_reference() {
    let fixture = remote_fixture(&[(OP, vec!["shared_mount"])], &[OP], &[]).await;
    let key = "idle-corrupt";
    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input(key, "hash-idc"))
        .await
        .unwrap();
    let RemoteAcquireOutcome::Idle {
        scheduler_decision_id,
        ..
    } = first
    else {
        panic!("expected idle outcome");
    };
    assert!(scheduler_decision_id > 0);

    for bad in [json!(0), json!(987_654)] {
        let mut data = stored_acquire_data(&fixture, key).await;
        data["scheduler_decision_id"] = bad.clone();
        overwrite_acquire_data(&fixture, key, data).await;
        let err = fixture
            .cp
            .remote_acquire(fixture.acquire_input(key, "hash-idc"))
            .await
            .unwrap_err();
        assert_eq!(
            err.error_code(),
            ErrorCode::DbUnreachable,
            "decision id {bad}: got {err:?}"
        );
        // restore a valid row for the next iteration
        let mut restored = stored_acquire_data(&fixture, key).await;
        restored["scheduler_decision_id"] = json!(scheduler_decision_id);
        overwrite_acquire_data(&fixture, key, restored).await;
    }
}

#[tokio::test]
async fn remote_complete_requires_exact_typed_consumption_evidence() {
    // Declaration-free plan: the only valid echo is exactly {"validated": true}.
    let fixture = leased_fixture().await;
    let lease_id = fixture_lease_id(&fixture).await;
    for (name, echo) in [
        (
            "legacy-shape",
            json!({"validated": true, "mode": "shared_mount"}),
        ),
        (
            "unknown-field",
            json!({"validated": true, "inputs_consumed": ["handle:input"]}),
        ),
        ("unvalidated", json!({"validated": false})),
        ("missing-marker", json!({})),
    ] {
        let mut input = fixture.complete_input(lease_id, &format!("exact-{name}"), "hash-x");
        input.result = json!({"ok": true, "artifact_access": echo});
        let err = fixture.cp.remote_complete(input).await.unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::Conflict, "{name}: got {err:?}");
        assert_eq!(
            count(&fixture.cp, EventKind::TicketSucceeded).await,
            0,
            "{name}: no terminal mutation"
        );
    }

    // The exact shape completes and stores the typed echo as consumption evidence.
    let mut ok = fixture.complete_input(lease_id, "exact-ok", "hash-ok");
    ok.result = json!({"ok": true, "artifact_access": {"validated": true}});
    let outcome = fixture.cp.remote_complete(ok).await.unwrap();
    let plan = fixture
        .cp
        .artifact_access_plans()
        .get_by_lease(outcome.lease_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.status, ArtifactAccessPlanStatus::Consumed);
    assert_eq!(plan.evidence, json!({"validated": true}));
}

#[tokio::test]
async fn remote_complete_byte_work_requires_matching_owner_and_evidence_echo() {
    let (fixture, _root, _location) = byte_work_fixture().await;
    let key = "byte-work-complete";
    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input(key, "hash-bwc"))
        .await
        .unwrap();
    let dispatch = leased_dispatch(&first).clone();
    let owner = dispatch.artifact_access_plan.owner_node_id.unwrap();
    let evidence = dispatch.artifact_access_plan.access_evidence.clone();

    // Wrong evidence value: conflict, nothing consumed.
    let mut forged = evidence.clone();
    if let Some(first_epoch) = forged.as_mut().and_then(|e| e.root_epochs.first_mut()) {
        first_epoch.root_epoch += 1;
    }
    for (name, echo) in [
        (
            "wrong-owner",
            json!({
                "validated": true,
                "owner_node_id": owner + 1,
                "access_evidence": serde_json::to_value(&evidence).unwrap()
            }),
        ),
        (
            "wrong-evidence",
            json!({
                "validated": true,
                "owner_node_id": owner,
                "access_evidence": serde_json::to_value(&forged).unwrap()
            }),
        ),
        (
            "missing-evidence",
            json!({"validated": true, "owner_node_id": owner}),
        ),
    ] {
        let mut input = fixture.complete_input(dispatch.lease_id, &format!("bwc-{name}"), "hash-b");
        input.result = json!({"ok": true, "artifact_access": echo});
        let err = fixture.cp.remote_complete(input).await.unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::Conflict, "{name}: got {err:?}");
        let plan = fixture
            .cp
            .artifact_access_plans()
            .get_by_lease(dispatch.lease_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            plan.status,
            ArtifactAccessPlanStatus::Selected,
            "{name}: consumption not claimed"
        );
    }

    // The exact typed echo consumes.
    let mut ok = fixture.complete_input(dispatch.lease_id, "bwc-ok", "hash-bok");
    ok.result = json!({
        "ok": true,
        "artifact_access": {
            "validated": true,
            "owner_node_id": owner,
            "access_evidence": serde_json::to_value(&evidence).unwrap()
        }
    });
    let outcome = fixture.cp.remote_complete(ok).await.unwrap();
    let plan = fixture
        .cp
        .artifact_access_plans()
        .get_by_lease(outcome.lease_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.status, ArtifactAccessPlanStatus::Consumed);
}

#[tokio::test]
async fn remote_fail_never_claims_consumption() {
    let (fixture, _root, _location) = byte_work_fixture().await;
    let first = fixture
        .cp
        .remote_acquire(fixture.acquire_input("fail-bw", "hash-fbw"))
        .await
        .unwrap();
    let lease_id = leased_dispatch(&first).lease_id;
    let mut input = fixture.fail_input(lease_id, "fail-key", "hash-ff");
    input.evidence = json!({"consumed": true});
    fixture.cp.remote_fail(input).await.unwrap();
    let plan = fixture
        .cp
        .artifact_access_plans()
        .get_by_lease(lease_id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(plan.status, ArtifactAccessPlanStatus::Consumed);
    assert_ne!(plan.status, ArtifactAccessPlanStatus::Selected);
}

// --- Issue #578: exclusivity when several nodes race one ready ticket ---

/// One registered node with its own token, incarnation, and ready remote worker.
struct RacingNode {
    node_id: NodeId,
    token: secrecy::SecretString,
    incarnation_id: NodeIncarnationId,
    worker_id: voom_core::WorkerId,
}

/// Several independent nodes against one control plane.
///
/// `fixture_with_options` registers exactly one node and hardcodes a single
/// incarnation id, so it cannot express a race between nodes.
struct MultiNodeFixture {
    cp: crate::ControlPlane,
    _tmp: voom_test_support::TempDatabase,
    nodes: Vec<RacingNode>,
}

impl MultiNodeFixture {
    /// A ready ticket every node's worker is eligible for.
    ///
    /// This repeats `RemoteFixture::ready_ticket_with_priority` rather than
    /// sharing it: two copies is not yet the third repetition that earns a
    /// helper, and extracting one would edit a method twenty-odd existing
    /// tests depend on. It takes `max_attempts` because this test's precondition
    /// is a value the other fixture hardcodes.
    ///
    /// **The payload shape is load-bearing: it must not parse as a
    /// `WorkflowTicketPayload`.** `parse_ticket` requires `operation` and
    /// `rendered_payload.operation` (`workflow/plan/ticket_payload.rs:118-152`),
    /// which this payload deliberately omits, so
    /// `resolve_ticket_owner_locality_in_tx` classifies the ticket
    /// `NoDeclaration` (`acquire.rs:643-653`) and the owner-local gate lets every
    /// node through. Add an `operation`/`rendered_payload` pair here and five of
    /// six claimers are eliminated at that gate instead of at ticket readiness —
    /// the decision-count assertion catches it, but the race is gone.
    async fn ready_ticket(&self, kind: &str, max_attempts: u32) -> TicketId {
        let ticket = self
            .cp
            .create_ticket(NewTicket {
                job_id: None,
                kind: ticket_op(kind),
                priority: 0,
                payload: json!({
                    "dispatch": {"kind": kind},
                    "artifact_access": {
                        "inputs": ["handle:input:test"],
                        "outputs": ["handle:output:test"]
                    }
                }),
                max_attempts,
                created_at: T0,
            })
            .await
            .unwrap();
        self.cp
            .mark_ready_if_unblocked(ticket.id, T0)
            .await
            .unwrap();
        ticket.id
    }

    fn acquire_input(
        &self,
        index: usize,
        idempotency_key: &str,
        request_hash: &str,
    ) -> RemoteAcquireInput {
        let node = &self.nodes[index];
        RemoteAcquireInput {
            node_id: node.node_id,
            token: node.token.clone(),
            incarnation_id: node.incarnation_id,
            worker_id: node.worker_id,
            idempotency_key: idempotency_key.to_owned(),
            request_hash: request_hash.to_owned(),
            lease_ttl_seconds: 60,
        }
    }
}

async fn multi_node_remote_fixture(node_count: usize, operation: &str) -> MultiNodeFixture {
    let (cp, tmp) = cp_at(T0).await;
    let mut nodes = Vec::with_capacity(node_count);

    for index in 0..node_count {
        let registered = cp
            .register_node(node_input(
                &format!("racing-node-{index}"),
                NodeKind::Remote,
            ))
            .await
            .unwrap();
        let worker = cp
            .register_worker_for_node(RegisterWorkerForNodeInput {
                node_id: registered.node.id,
                token: registered.token.clone(),
                name: format!("racing-worker-{index}"),
                kind: WorkerKind::Remote,
                capabilities: vec![NewWorkerCapabilityDraft {
                    operation: ticket_op(operation),
                    codecs: vec!["json".to_owned()],
                    hardware: Vec::new(),
                    artifact_access: vec!["shared_mount".to_owned()],
                    extra: json!({}),
                }],
                grants: vec![NewWorkerGrantDraft {
                    can_execute: vec![ticket_op(operation)],
                    can_access_read: Vec::new(),
                    can_access_write: Vec::new(),
                    denies: Vec::new(),
                    max_parallel: json!({"*": 1}),
                }],
            })
            .await
            .unwrap();

        // Exactly 32 lowercase hex characters, distinct per node and
        // deterministic across runs.
        let incarnation_id: NodeIncarnationId =
            format!("{:032x}", 0x0123_4567_89ab_cdef_u128 + index as u128)
                .parse()
                .unwrap();

        let mut tx = voom_store::test_support::begin_test_tx(cp.pool_for_test())
            .await
            .unwrap();
        cp.node_incarnations()
            .insert_in_tx(
                &mut tx,
                NewNodeIncarnation {
                    id: incarnation_id,
                    node_id: registered.node.id,
                    started_at: T0,
                },
            )
            .await
            .unwrap();
        cp.nodes()
            .activate_incarnation_in_tx(&mut tx, registered.node.id, None, incarnation_id, T0)
            .await
            .unwrap();
        cp.workers()
            .bind_incarnation_in_tx(&mut tx, worker.id, registered.node.id, incarnation_id)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        cp.remote_worker_readiness(RemoteWorkerReadinessInput {
            node_id: registered.node.id,
            token: registered.token.clone(),
            incarnation_id,
            worker_id: worker.id,
            readiness: WorkerReadiness::Ready,
            quality_metrics: Vec::new(),
            scorers: Vec::new(),
        })
        .await
        .unwrap();

        nodes.push(RacingNode {
            node_id: registered.node.id,
            token: registered.token,
            incarnation_id,
            worker_id: worker.id,
        });
    }

    MultiNodeFixture {
        cp,
        _tmp: tmp,
        nodes,
    }
}

/// What every claimer in a race returned, classified but not yet judged.
struct RaceOutcomes {
    leased: Vec<RemoteLeaseDispatch>,
    idle_decisions: Vec<u64>,
    no_candidate_decisions: Vec<u64>,
    errors: Vec<VoomError>,
}

/// Release `claimers` remote acquires at once and classify what came back.
///
/// Nothing is asserted here. A Rust test aborts at its first failed assertion,
/// so the bite arms this fixture is verified against need every observation
/// gathered before any of them is judged — "a loser reached the CAS *while*
/// exactly one lease was still held" is a conclusion that needs both halves.
async fn race_remote_acquire(fixture: &MultiNodeFixture, claimers: usize) -> RaceOutcomes {
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(claimers));
    let mut handles = Vec::with_capacity(claimers);
    for index in 0..claimers {
        let cp = fixture.cp.clone();
        let barrier = barrier.clone();
        let input = fixture.acquire_input(
            index,
            &format!("one-ticket-{index}"),
            &format!("hash-one-ticket-{index}"),
        );
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            cp.remote_acquire(input).await
        }));
    }

    let mut outcomes = RaceOutcomes {
        leased: Vec::new(),
        idle_decisions: Vec::new(),
        no_candidate_decisions: Vec::new(),
        errors: Vec::new(),
    };
    for handle in handles {
        match handle.await.unwrap() {
            Ok(RemoteAcquireOutcome::Leased(dispatch)) => outcomes.leased.push(dispatch),
            Ok(RemoteAcquireOutcome::Idle {
                scheduler_decision_id,
                ..
            }) => outcomes.idle_decisions.push(scheduler_decision_id),
            Ok(RemoteAcquireOutcome::NoCandidate {
                scheduler_decision_id,
                ..
            }) => outcomes.no_candidate_decisions.push(scheduler_decision_id),
            Err(error) => outcomes.errors.push(error),
        }
    }
    outcomes
}

/// Assert every loser was eliminated on ticket readiness, not on eligibility.
///
/// `decision_kind = Idle` alone is not enough: it means only that the candidate
/// set came back empty, and three different things empty it. A worker with no
/// candidate operations short-circuits the snapshot query outright
/// (`ready_for_operations_in_tx` returns early on an empty operation list,
/// tickets.rs:1110), so misconfigured claimers would produce exactly the
/// one-Leased/rest-Idle shape the caller asserts while nothing ever contended.
/// The idle branch stamps the worker's own operation set into the decision's
/// explanation (acquire.rs:221), so that is what separates "the ticket was
/// taken" from "this worker could never have taken it".
async fn assert_losers_lost_on_readiness(
    cp: &crate::ControlPlane,
    decision_ids: &[u64],
    operation: &str,
    observed: &str,
) {
    for decision_id in decision_ids {
        let decision = cp
            .scheduler_decision_repo()
            .get(*decision_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            decision.decision_kind,
            SchedulerDecisionKind::Idle,
            "loser decision {decision_id} is not an idle elimination; {observed}"
        );
        // Redundant with the kind today — the `ScoreOutcome::Idle` arm is the only
        // producer of an Idle decision and its reason comes from scoring an empty
        // candidate slice, which is unconditionally `NoReadyTicket`
        // (scheduler/mod.rs:178-183). That redundancy is control-flow
        // dependent, and this half of the outcome is what #578 and #577 were told
        // the remote path produces, so it gets its own guard.
        assert_eq!(
            decision.reason_code,
            SchedulerReasonCode::NoReadyTicket,
            "loser decision {decision_id} did not lose on ticket readiness; {observed}"
        );
        let operations = decision
            .explanation
            .get("operation_set")
            .and_then(serde_json::Value::as_array)
            .unwrap_or_else(|| {
                panic!("loser decision {decision_id} carries no operation_set; {observed}")
            });
        assert!(
            operations
                .iter()
                .any(|candidate| candidate.as_str() == Some(operation)),
            "loser decision {decision_id} shows the worker was never eligible for \
             {operation}, so it did not lose a race: {operations:?}; {observed}"
        );
    }
}

/// Six workers on six different nodes race one ready ticket.
///
/// Per ADR 0085 this proves multi-node exclusivity, not the CAS: the
/// ready-ticket snapshot and the CAS carry the same predicates inside one
/// `BEGIN IMMEDIATE` transaction, so a loser is eliminated at the snapshot and
/// returns `Idle` without reaching the CAS. Verified 2026-08-26: deleting
/// `state = 'ready'` from the CAS alone leaves this test green while it reddens
/// the node-local sibling in `leases_test.rs`; deleting it from the snapshot
/// reddens the loser assertion below with one lease still held.
// Not the default `#[tokio::test]` on purpose: the multi-threaded runtime makes
// the six submissions genuinely concurrent, and matches the two existing
// contention tests in this crate. Per ADR 0085 the claimers serialize on
// SQLite's single write lock either way, so this is about submitting
// concurrently, not about what the assertions prove.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_remote_acquire_across_nodes_at_one_ticket_leases_exactly_once() {
    const CLAIMERS: usize = 6;
    // A race needs someone to lose. Every assertion below is satisfied by a
    // single-claimer run that never contends, so trimming this count — the
    // obvious response to wall-clock pressure — would leave both tests green
    // and vacuous. Compile-time, so it fires where the trim would be made.
    const _: () = assert!(CLAIMERS >= 2, "a race needs at least two claimers");

    let fixture = multi_node_remote_fixture(CLAIMERS, OP).await;
    let ticket_id = fixture.ready_ticket(OP, 2).await;
    let before = fixture.cp.tickets().get(ticket_id).await.unwrap().unwrap();

    // See the identical assertion in the node-local sibling and ADR 0085: with
    // max_attempts = 1 every loser's snapshot is emptied by the attempt budget
    // instead of by `state = 'ready'`, and the loser assertion below stops
    // detecting a snapshot regression.
    assert!(
        before.max_attempts >= 2,
        "raced ticket needs max_attempts >= 2, got {}",
        before.max_attempts
    );

    let outcomes = race_remote_acquire(&fixture, CLAIMERS).await;

    let held: Vec<(i64, i64)> =
        sqlx::query_as("SELECT id, worker_id FROM leases WHERE state = 'held'")
            .fetch_all(fixture.cp.pool_for_test())
            .await
            .unwrap();
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
    // The third way to empty the candidate set is an owner-local gate that
    // rejects every ready ticket, which leaves one `UnsupportedArtifactAccess`
    // decision per rejected ticket behind (acquire.rs:200-210). Exactly one
    // decision per claimer means no such rejection happened.
    let decisions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scheduler_decisions")
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
    let after = fixture.cp.tickets().get(ticket_id).await.unwrap().unwrap();
    let observed = format!(
        "leased={} idle={} no_candidate={} errors={} held={} leases={total} \
         decisions={decisions} state={:?} attempt={}->{} epoch={}->{}",
        outcomes.leased.len(),
        outcomes.idle_decisions.len(),
        outcomes.no_candidate_decisions.len(),
        outcomes.errors.len(),
        held.len(),
        after.state,
        before.attempt,
        after.attempt,
        before.epoch,
        after.epoch,
    );

    assert!(
        outcomes.errors.is_empty(),
        "no claimer may error under contention: {:?}; {observed}",
        outcomes.errors
    );
    assert!(
        outcomes.no_candidate_decisions.is_empty(),
        "a loser reached the post-selection gate: either the ready-ticket snapshot \
         admitted a ticket the CAS then refused (acquire.rs:529), or scoring \
         eliminated it on capacity or grant before the CAS ran (acquire.rs:243) — \
         fetch the decision's reason_code to tell them apart: {:?}; {observed}",
        outcomes.no_candidate_decisions
    );
    assert_eq!(
        outcomes.leased.len(),
        1,
        "exactly one claimer may acquire; {observed}"
    );
    assert_eq!(
        outcomes.idle_decisions.len(),
        CLAIMERS - 1,
        "every loser must settle idle; {observed}"
    );
    assert_eq!(
        outcomes.leased[0].ticket_id, ticket_id,
        "the winner leased a different ticket; {observed}"
    );

    assert_eq!(held.len(), 1, "exactly one held lease expected; {observed}");
    assert_eq!(
        u64::try_from(held[0].0).unwrap(),
        outcomes.leased[0].lease_id.0,
        "the held lease is not the one the winner was handed; {observed}"
    );
    assert_eq!(
        u64::try_from(held[0].1).unwrap(),
        outcomes.leased[0].worker_id.0,
        "the held lease belongs to a different worker than the winner; {observed}"
    );
    assert_eq!(
        total, 1,
        "a rejected claimer must leave no lease row behind; {observed}"
    );
    assert_eq!(
        decisions,
        i64::try_from(CLAIMERS).unwrap(),
        "expected exactly one scheduler decision per claimer. This counts the whole \
         table, so a higher count means something wrote an extra decision. The \
         expected cause is the owner-local gate, which writes a rejection of its own \
         before the idle one — check whether the raced payload now parses as a \
         WorkflowTicketPayload. It is not the only cause: any path the fixture \
         exercises that starts emitting decisions lands here too; {observed}"
    );

    assert_eq!(after.state, TicketState::Leased, "{observed}");
    assert_eq!(
        after.attempt,
        before.attempt + 1,
        "the ticket transition must have happened exactly once; {observed}"
    );

    assert_losers_lost_on_readiness(&fixture.cp, &outcomes.idle_decisions, OP, &observed).await;
}

#[tokio::test]
async fn standalone_audio_dispatch_does_not_enter_workflow_operation_admission() {
    let operation = "transcode_audio";
    let fixture = remote_fixture(&[(operation, vec!["shared_mount"])], &[operation], &[]).await;
    let ticket = fixture.cp.create_ticket(NewTicket {
        job_id: None, kind: ticket_op(operation), priority: 0,
        payload: json!({"rendered_payload": {"media_dispatch": {
            "operation": "transcode_audio", "schema": voom_core::PROTOCOL_VERSION,
            "source": {"storage_root_id": 1, "provider_relative_locator": "source.mkv"},
            "expected": {"size_bytes": 1, "content_hash": "hash", "modified_at": null, "local_file_key": null},
            "output_container": "mkv", "output": {"storage_root_id": 1, "provider_relative_locator": "output.mkv", "overwrite": false},
            "selection": {"selected_streams": [{"snapshot_stream_id": "stream-1", "provider_stream_index": 1}]},
            "settings": {"target_codec": "opus", "profile": "default"}
        }}}), max_attempts: 1, created_at: T0,
    }).await.unwrap();
    fixture
        .cp
        .mark_ready_if_unblocked(ticket.id, T0)
        .await
        .unwrap();
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("standalone-audio", "standalone-audio-hash"))
        .await
        .unwrap();
    assert!(
        matches!(outcome, RemoteAcquireOutcome::Leased(dispatch) if dispatch.ticket_id == ticket.id)
    );
    let operations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audio_synthesis_operations")
        .fetch_one(fixture.cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(
        operations, 0,
        "standalone work has no workflow semantic-operation authority"
    );
}

const TRANSCODE_WF_OP: &str = "synthetic.workflow.operation.transcode_video";
const GPU_A: &str = "GPU-aaaaaaaa-0000-0000-0000-000000000001";
const GPU_B: &str = "GPU-bbbbbbbb-0000-0000-0000-000000000002";

fn nvidia_accelerator(uuid: &str, decoders: &[&str]) -> serde_json::Value {
    json!({
        "backend": "nvidia",
        "hardware_token": format!("nvidia:{uuid}"),
        "device_uuid": uuid,
        "device_name": "Test GPU",
        "driver_version": "595.80",
        "encoders": ["hevc_nvenc"],
        "decoders": decoders,
        "max_sessions": 1
    })
}

fn nvidia_assignment(uuid: &str) -> serde_json::Value {
    json!({
        "backend": "nvidia",
        "hardware_token": format!("nvidia:{uuid}"),
        "device_uuid": uuid
    })
}

/// Replace a worker's transcode capability with one bound to `accelerator`,
/// or with an unbound one.
async fn declare_transcode_device(
    fixture: &RemoteFixture,
    worker_id: voom_core::WorkerId,
    accelerator: Option<serde_json::Value>,
) {
    let (hardware, extra) = accelerator.map_or_else(
        || (json!([]), json!({})),
        |device| {
            // A VAAPI descriptor carries no token; it is derived from the address.
            let token = device["pci_address"].as_str().map_or_else(
                || device["hardware_token"].clone(),
                |address| json!(format!("vaapi:pci-{address}")),
            );
            (json!([token]), json!({"accelerator": device}))
        },
    );
    let updated = sqlx::query(
        "UPDATE worker_capabilities SET hardware = ?, extra = ? \
         WHERE worker_id = ? AND operation = 'transcode_video'",
    )
    .bind(hardware.to_string())
    .bind(extra.to_string())
    .bind(i64::try_from(worker_id.0).unwrap())
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(
        updated, 1,
        "fixture worker must declare transcode_video once"
    );
}

/// One transcode worker on a node that owns a rooted source file.
async fn transcode_fixture(
    accelerator: Option<serde_json::Value>,
) -> (RemoteFixture, StorageRootId, u64) {
    let fixture = remote_fixture(
        &[("transcode_video", vec!["shared_mount"])],
        &["transcode_video"],
        &[],
    )
    .await;
    declare_transcode_device(&fixture, fixture.worker_id, accelerator).await;
    let root = create_remote_scan_root(&fixture, "transcode").await;
    let location = seed_scan_location(&fixture.cp, root, "movie.mkv").await;
    (fixture, root, location)
}

fn nvenc_profile(decode: &str) -> serde_json::Value {
    let mut profile = json!({
        "name": "hevc-nvenc", "target_codec": "hevc", "encoder": "hevc_nvenc", "preset": "p5", "cq": 24
    });
    if decode != "software" {
        profile["decode"] = json!({"backend": decode});
    }
    profile
}

fn software_profile() -> serde_json::Value {
    json!({"name": "hevc-software", "target_codec": "hevc", "encoder": "libx265",
        "preset": "medium", "crf": 24})
}

async fn ready_transcode_ticket(
    fixture: &RemoteFixture,
    root: StorageRootId,
    location: u64,
    priority: i64,
    profile: serde_json::Value,
) -> TicketId {
    let payload = WorkflowTicketPayload::new_for_test(
        "wf-transcode",
        "plan-transcode",
        "node-transcode",
        &format!("branch-transcode-{priority}"),
        OperationKind::TranscodeVideo,
        json!({
            "operation": "transcode_video",
            "source_storage_root_id": root.0,
            "source_location_id": location,
            "destination_storage_root_id": root.0,
            "resolved_profile": profile,
            "source_video_codec": "h264",
            "media_dispatch": {
                "operation": "transcode_video",
                "source": {"storage_root_id": root.0,
                           "provider_relative_locator": "movie.mkv"},
                "output": {"storage_root_id": root.0,
                           "provider_relative_locator": "out/movie.mkv", "overwrite": false}
            },
        }),
    )
    .to_ticket_payload()
    .unwrap();
    let ticket = fixture
        .cp
        .create_ticket(NewTicket {
            job_id: None,
            kind: ticket_op(TRANSCODE_WF_OP),
            priority,
            payload,
            max_attempts: 2,
            created_at: T0,
        })
        .await
        .unwrap();
    fixture
        .cp
        .mark_ready_if_unblocked(ticket.id, T0)
        .await
        .unwrap();
    ticket.id
}

async fn raise_node_limit(fixture: &RemoteFixture, max_parallel_jobs: u32) {
    let mut tx = voom_store::test_support::begin_test_tx(fixture.cp.pool_for_test())
        .await
        .unwrap();
    fixture
        .cp
        .scheduler_node_limits()
        .set_node_limit_in_tx(&mut tx, fixture.node_id, max_parallel_jobs, T0)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// A second ready transcode worker on the fixture's node.
async fn add_transcode_worker(
    fixture: &RemoteFixture,
    accelerator: Option<serde_json::Value>,
) -> voom_core::WorkerId {
    let worker = fixture
        .cp
        .register_worker_for_node(RegisterWorkerForNodeInput {
            node_id: fixture.node_id,
            token: fixture.token.clone(),
            name: "second-transcode-worker".to_owned(),
            kind: WorkerKind::Remote,
            capabilities: vec![NewWorkerCapabilityDraft {
                operation: ticket_op("transcode_video"),
                codecs: Vec::new(),
                hardware: Vec::new(),
                artifact_access: vec!["shared_mount".to_owned()],
                extra: json!({}),
            }],
            grants: vec![NewWorkerGrantDraft {
                can_execute: vec![ticket_op("transcode_video")],
                can_access_read: Vec::new(),
                can_access_write: Vec::new(),
                denies: Vec::new(),
                max_parallel: json!({"*": 1}),
            }],
        })
        .await
        .unwrap();
    let mut tx = voom_store::test_support::begin_test_tx(fixture.cp.pool_for_test())
        .await
        .unwrap();
    fixture
        .cp
        .workers()
        .bind_incarnation_in_tx(&mut tx, worker.id, fixture.node_id, fixture.incarnation_id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    fixture
        .cp
        .remote_worker_readiness(RemoteWorkerReadinessInput {
            node_id: fixture.node_id,
            token: fixture.token.clone(),
            incarnation_id: fixture.incarnation_id,
            worker_id: worker.id,
            readiness: WorkerReadiness::Ready,
            quality_metrics: Vec::new(),
            scorers: Vec::new(),
        })
        .await
        .unwrap();
    declare_transcode_device(fixture, worker.id, accelerator).await;
    worker.id
}

fn dispatched_assignment(dispatch: &RemoteLeaseDispatch) -> Option<&serde_json::Value> {
    dispatch
        .dispatch_payload
        .pointer("/rendered_payload/media_dispatch/hardware_assignment")
}

async fn assert_missing_capability(fixture: &RemoteFixture, key: &str) {
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input(key, key))
        .await
        .unwrap();
    let RemoteAcquireOutcome::NoCandidate {
        scheduler_decision_id,
        ..
    } = outcome
    else {
        panic!("{key}: expected no candidate, got {outcome:?}");
    };
    let decision = fixture
        .cp
        .scheduler_decision(scheduler_decision_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        decision.reason_code,
        SchedulerReasonCode::MissingCapability,
        "{key}"
    );
    assert_eq!(evidence_counts(fixture).await.0, 0, "{key}: no lease");
}

#[tokio::test]
async fn owner_node_nvenc_dispatch_names_the_leasing_workers_device() {
    let (fixture, root, location) = transcode_fixture(Some(nvidia_accelerator(GPU_A, &[]))).await;
    let ticket =
        ready_transcode_ticket(&fixture, root, location, 0, nvenc_profile("software")).await;
    let before = fixture.cp.tickets().get(ticket).await.unwrap().unwrap();

    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("nvenc", "nvenc"))
        .await
        .unwrap();

    let dispatch = leased_dispatch(&outcome);
    assert_eq!(
        dispatched_assignment(dispatch),
        Some(&nvidia_assignment(GPU_A))
    );
    let after = fixture.cp.tickets().get(ticket).await.unwrap().unwrap();
    assert_eq!(
        after.payload, before.payload,
        "a retry may use another device"
    );
}

#[tokio::test]
async fn owner_node_transcode_is_not_leased_to_a_worker_that_cannot_run_it() {
    for (name, accelerator, profile) in [
        ("nvenc-on-software-worker", None, nvenc_profile("software")),
        (
            "missing-decoder",
            Some(nvidia_accelerator(GPU_A, &["hevc_cuvid"])),
            nvenc_profile("nvidia"),
        ),
        (
            "software-on-bound-worker",
            Some(nvidia_accelerator(GPU_A, &[])),
            software_profile(),
        ),
    ] {
        let (fixture, root, location) = transcode_fixture(accelerator).await;
        ready_transcode_ticket(&fixture, root, location, 0, profile).await;
        assert_missing_capability(&fixture, name).await;
    }
}

#[tokio::test]
async fn owner_node_transcode_with_a_quality_target_needs_a_worker_with_its_metric() {
    let mut profile = software_profile();
    profile.as_object_mut().unwrap().remove("crf");
    profile["quality_target"] = json!({
        "metric": "vmaf", "average": 94, "on_conflict": "keep_original"
    });
    for (name, extra, leased) in [
        (
            "proven",
            json!({"quality_metrics": ["xpsnr", "vmaf"]}),
            true,
        ),
        (
            "another-metric",
            json!({"quality_metrics": ["xpsnr"]}),
            false,
        ),
        ("none", json!({"quality_metrics": []}), false),
        ("not-reported", json!({}), false),
    ] {
        let (fixture, root, location) = transcode_fixture(None).await;
        sqlx::query("UPDATE worker_capabilities SET extra = ? WHERE operation = 'transcode_video'")
            .bind(extra.to_string())
            .execute(fixture.cp.pool_for_test())
            .await
            .unwrap();
        ready_transcode_ticket(&fixture, root, location, 0, profile.clone()).await;
        if leased {
            let outcome = fixture
                .cp
                .remote_acquire(fixture.acquire_input(name, name))
                .await
                .unwrap();
            leased_dispatch(&outcome);
        } else {
            assert_missing_capability(&fixture, name).await;
        }
    }
}

#[tokio::test]
async fn owner_node_software_transcode_carries_no_assignment() {
    let (fixture, root, location) = transcode_fixture(None).await;
    ready_transcode_ticket(&fixture, root, location, 0, software_profile()).await;
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("software", "software"))
        .await
        .unwrap();
    assert_eq!(dispatched_assignment(leased_dispatch(&outcome)), None);
}

/// ADR 0049 §7: completion repeats the assignment that was dispatched. The node agent
/// turns the conflict into a `MalformedWorkerResult` failure of the ticket.
#[tokio::test]
async fn owner_node_transcode_completes_only_with_the_assignment_it_was_sent() {
    let nvidia = || {
        (
            Some(nvidia_accelerator(GPU_A, &[])),
            nvenc_profile("software"),
        )
    };
    let vaapi = || {
        (
            Some(vaapi_accelerator(PCI_8BIT, &["nv12"], &[])),
            vaapi_profile("nv12", "software"),
        )
    };
    let software = || (None, software_profile());
    // (name, device with its profile, reported assignment, whether it is accepted)
    for (name, (device, profile), reported, accepted) in [
        (
            "nvidia-match",
            nvidia(),
            Some(nvidia_assignment(GPU_A)),
            true,
        ),
        (
            "nvidia-other",
            nvidia(),
            Some(nvidia_assignment(GPU_B)),
            false,
        ),
        ("nvidia-missing", nvidia(), None, false),
        ("nvidia-unreadable", nvidia(), Some(json!("gpu")), false),
        (
            "vaapi-match",
            vaapi(),
            Some(vaapi_assignment(PCI_8BIT)),
            true,
        ),
        (
            "vaapi-other",
            vaapi(),
            Some(vaapi_assignment(PCI_10BIT)),
            false,
        ),
        ("software-match", software(), None, true),
        (
            "software-null",
            software(),
            Some(serde_json::Value::Null),
            true,
        ),
        (
            "software-on-gpu",
            software(),
            Some(nvidia_assignment(GPU_A)),
            false,
        ),
    ] {
        let (fixture, root, location) = transcode_fixture(device).await;
        ready_transcode_ticket(&fixture, root, location, 0, profile).await;
        let outcome = fixture
            .cp
            .remote_acquire(fixture.acquire_input(name, name))
            .await
            .unwrap();
        let dispatch = leased_dispatch(&outcome);
        let plan = &dispatch.artifact_access_plan;
        let mut input = fixture.complete_input(dispatch.lease_id, name, name);
        input.result = json!({"artifact_access": {
            "validated": true,
            "owner_node_id": plan.owner_node_id,
            "access_evidence": plan.access_evidence,
        }});
        if let Some(reported) = reported {
            input.result["hardware_assignment"] = reported;
        }
        let mut tx = voom_store::test_support::begin_test_tx(fixture.cp.pool_for_test())
            .await
            .unwrap();
        let checked = fixture
            .cp
            .remote_complete_preflight_in_tx(&mut tx, &input)
            .await
            .map(|_| ());
        drop(tx);
        if accepted {
            checked.unwrap_or_else(|error| panic!("{name}: {error}"));
            continue;
        }
        let error = fixture.cp.remote_complete(input).await.unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::Conflict, "{name}: {error}");
        assert!(
            error.to_string().contains("hardware assignment"),
            "{name}: {error}"
        );
        assert_eq!(
            count(&fixture.cp, EventKind::TicketSucceeded).await,
            0,
            "{name}"
        );
    }
}

#[tokio::test]
async fn owner_node_transcode_with_an_underivable_requirement_reaches_the_worker() {
    // NVIDIA decode of a codec no decoder exists for: skipping it would leave the
    // ticket ready forever, so the worker takes it and reports the failure.
    let (fixture, root, location) = transcode_fixture(Some(nvidia_accelerator(GPU_A, &[]))).await;
    let ticket = ready_transcode_ticket(&fixture, root, location, 0, nvenc_profile("nvidia")).await;
    sqlx::query(
        "UPDATE tickets SET payload = \
         json_set(payload, '$.rendered_payload.source_video_codec', 'prores') WHERE id = ?",
    )
    .bind(i64::try_from(ticket.0).unwrap())
    .execute(fixture.cp.pool_for_test())
    .await
    .unwrap();
    let input = fixture.acquire_input("underivable", "underivable");
    let outcome = fixture.cp.remote_acquire(input.clone()).await.unwrap();
    assert_eq!(dispatched_assignment(leased_dispatch(&outcome)), None);
    assert_eq!(fixture.cp.remote_acquire(input).await.unwrap(), outcome);
}

#[tokio::test]
async fn an_incompatible_transcode_does_not_block_an_eligible_one() {
    let (fixture, root, location) = transcode_fixture(Some(nvidia_accelerator(GPU_A, &[]))).await;
    ready_transcode_ticket(&fixture, root, location, 10, software_profile()).await;
    let nvenc =
        ready_transcode_ticket(&fixture, root, location, 0, nvenc_profile("software")).await;
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("skip", "skip"))
        .await
        .unwrap();
    assert_eq!(leased_dispatch(&outcome).ticket_id, nvenc);
}

#[tokio::test]
async fn owner_node_devices_each_take_their_own_work_within_their_session_limit() {
    let (fixture, root, location) = transcode_fixture(Some(nvidia_accelerator(GPU_A, &[]))).await;
    let second = add_transcode_worker(&fixture, Some(nvidia_accelerator(GPU_B, &[]))).await;
    // The node default admits one lease; this test is about device limits.
    raise_node_limit(&fixture, 8).await;
    for priority in 0..3 {
        ready_transcode_ticket(
            &fixture,
            root,
            location,
            priority,
            nvenc_profile("software"),
        )
        .await;
    }
    for (key, worker_id, uuid) in [
        ("device-a", fixture.worker_id, GPU_A),
        ("device-b", second, GPU_B),
    ] {
        let mut input = fixture.acquire_input(key, key);
        input.worker_id = worker_id;
        let outcome = fixture.cp.remote_acquire(input).await.unwrap();
        assert_eq!(
            dispatched_assignment(leased_dispatch(&outcome)),
            Some(&nvidia_assignment(uuid)),
            "{key}"
        );
    }
    let full = fixture
        .cp
        .remote_acquire(fixture.acquire_input("device-a-full", "device-a-full"))
        .await
        .unwrap();
    assert!(
        matches!(full, RemoteAcquireOutcome::NoCandidate { .. }),
        "one session per device: {full:?}"
    );
}

#[tokio::test]
async fn a_conversion_is_handed_out_with_a_tag_that_the_ticket_does_not_hold() {
    let (fixture, root, location) = transcode_fixture(None).await;
    let ticket_id = ready_transcode_ticket(&fixture, root, location, 0, software_profile()).await;
    let input = fixture.acquire_input("tag", "tag");

    let first = fixture.cp.remote_acquire(input.clone()).await.unwrap();

    let tag = &leased_dispatch(&first).dispatch_payload["conversion_tag"];
    assert_eq!(tag["record"], json!(ticket_id));
    let ticket = fixture.cp.tickets().get(ticket_id).await.unwrap().unwrap();
    assert!(ticket.payload.get("conversion_tag").is_none());
    assert_eq!(
        fixture.cp.remote_acquire(input.clone()).await.unwrap(),
        first
    );

    let mut data = stored_acquire_data(&fixture, "tag").await;
    data["dispatch_payload"]["conversion_tag"]["record"] = json!(ticket_id.0 + 1);
    overwrite_acquire_data(&fixture, "tag", data).await;
    let error = fixture.cp.remote_acquire(input).await.unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::DbUnreachable);
}

#[tokio::test]
async fn owner_node_replay_returns_only_the_original_assignment() {
    let nvidia = || {
        let device = nvidia_accelerator(GPU_A, &[]);
        (device, nvenc_profile("software"), nvidia_assignment(GPU_A))
    };
    let vaapi = || {
        let device = vaapi_accelerator(PCI_10BIT, &["nv12", "p010"], &["h264"]);
        (
            device,
            vaapi_profile("nv12", "vaapi"),
            vaapi_assignment(PCI_10BIT),
        )
    };
    // (name, device with its profile and assignment, assignment that replaces the stored one)
    let cases = [
        ("nvidia-intact", nvidia(), None),
        (
            "nvidia-other-token",
            nvidia(),
            Some(json!({"backend": "nvidia", "device_uuid": GPU_A,
                "hardware_token": format!("nvidia:{GPU_B}")})),
        ),
        (
            "nvidia-other-uuid",
            nvidia(),
            Some(json!({"backend": "nvidia", "device_uuid": GPU_B,
                "hardware_token": format!("nvidia:{GPU_A}")})),
        ),
        ("nvidia-removed", nvidia(), Some(serde_json::Value::Null)),
        ("vaapi-intact", vaapi(), None),
        (
            "vaapi-other-device",
            vaapi(),
            Some(vaapi_assignment(PCI_8BIT)),
        ),
        ("vaapi-removed", vaapi(), Some(serde_json::Value::Null)),
    ];
    for (name, (device, profile, expected), replacement) in cases {
        let (fixture, root, location) = transcode_fixture(Some(device)).await;
        ready_transcode_ticket(&fixture, root, location, 0, profile).await;
        let input = fixture.acquire_input(name, name);
        let first = fixture.cp.remote_acquire(input.clone()).await.unwrap();
        let assigned = dispatched_assignment(leased_dispatch(&first));
        assert_eq!(assigned, Some(&expected), "{name}");
        let Some(replacement) = replacement else {
            assert_eq!(fixture.cp.remote_acquire(input).await.unwrap(), first);
            continue;
        };
        let mut data = stored_acquire_data(&fixture, name).await;
        let envelope = data
            .pointer_mut("/dispatch_payload/rendered_payload/media_dispatch")
            .unwrap()
            .as_object_mut()
            .unwrap();
        envelope.insert("hardware_assignment".to_owned(), replacement);
        envelope.retain(|_, value| !value.is_null());
        overwrite_acquire_data(&fixture, name, data).await;
        let error = fixture.cp.remote_acquire(input).await.unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{name}");
    }
}

const PCI_8BIT: &str = "0000:03:00.0";
const PCI_10BIT: &str = "0000:f4:00.0";

fn vaapi_accelerator(address: &str, formats: &[&str], decoders: &[&str]) -> serde_json::Value {
    let mut device = json!({
        "backend": "vaapi",
        "pci_address": address,
        "device_name": "Test GPU",
        "driver_version": "Mesa Gallium 26.1.5 radeonsi",
        "encoders": ["hevc_vaapi"],
        "decoders": decoders,
        "max_sessions": 1
    });
    // A real 8-bit-only row omits the key (ADR 0158).
    if formats != ["nv12"] {
        device["encode_pixel_formats"] = json!(formats);
    }
    device
}

fn vaapi_assignment(address: &str) -> serde_json::Value {
    json!({
        "backend": "vaapi",
        "hardware_token": format!("vaapi:pci-{address}"),
        "pci_address": address
    })
}

fn vaapi_profile(pixel_format: &str, decode: &str) -> serde_json::Value {
    let codec_profile = if pixel_format == "p010" {
        "main10"
    } else {
        "main"
    };
    json!({"name": "hevc-vaapi", "target_codec": "hevc", "encoder": "hevc_vaapi", "qp": 24,
        "codec_profile": codec_profile, "pixel_format": pixel_format,
        "decode": {"backend": decode}})
}

#[tokio::test]
async fn owner_node_vaapi_work_goes_only_to_a_device_that_supports_it() {
    // The basic device takes only the last ticket; the other two need the full one.
    let (fixture, root, location) =
        transcode_fixture(Some(vaapi_accelerator(PCI_8BIT, &["nv12"], &[]))).await;
    let full = vaapi_accelerator(PCI_10BIT, &["nv12", "p010"], &["h264"]);
    let second = add_transcode_worker(&fixture, Some(full)).await;
    raise_node_limit(&fixture, 8).await;
    let mut tickets = Vec::new();
    for (priority, profile) in [
        (2, vaapi_profile("p010", "software")),
        (1, vaapi_profile("nv12", "vaapi")),
        (0, vaapi_profile("nv12", "software")),
    ] {
        tickets.push(ready_transcode_ticket(&fixture, root, location, priority, profile).await);
    }
    for (key, worker_id, ticket, address) in [
        ("basic", fixture.worker_id, tickets[2], PCI_8BIT),
        ("full", second, tickets[0], PCI_10BIT),
    ] {
        let mut input = fixture.acquire_input(key, key);
        input.worker_id = worker_id;
        let outcome = fixture.cp.remote_acquire(input).await.unwrap();
        let dispatch = leased_dispatch(&outcome);
        assert_eq!(dispatch.ticket_id, ticket, "{key}");
        assert_eq!(
            dispatched_assignment(dispatch),
            Some(&vaapi_assignment(address)),
            "{key}"
        );
    }
}

#[tokio::test]
async fn owner_node_vaapi_transcode_is_not_leased_to_a_worker_that_cannot_run_it() {
    let basic = || Some(vaapi_accelerator(PCI_8BIT, &["nv12"], &["hevc"]));
    for (name, accelerator, profile) in [
        (
            "ten-bit-on-8-bit-device",
            basic(),
            vaapi_profile("p010", "software"),
        ),
        (
            "missing-decode-codec",
            basic(),
            vaapi_profile("nv12", "vaapi"),
        ),
        (
            "vaapi-on-software-worker",
            None,
            vaapi_profile("nv12", "software"),
        ),
        (
            "vaapi-on-nvidia-device",
            Some(nvidia_accelerator(GPU_A, &[])),
            vaapi_profile("nv12", "software"),
        ),
        ("nvenc-on-vaapi-device", basic(), nvenc_profile("software")),
        ("software-on-vaapi-device", basic(), software_profile()),
    ] {
        let (fixture, root, location) = transcode_fixture(accelerator).await;
        ready_transcode_ticket(&fixture, root, location, 0, profile).await;
        assert_missing_capability(&fixture, name).await;
    }
}

const SCORERS: &str = "scorers";

fn listed_scorer(name: &str) -> serde_json::Value {
    json!({"name": name, "version": "1", "measures": [
        {"name": "average", "better": "higher", "min": 0, "max": 100, "meaning": "m"}
    ]})
}

async fn list_scorers(fixture: &RemoteFixture, names: &[&str]) {
    let listed: Vec<_> = names.iter().map(|name| listed_scorer(name)).collect();
    sqlx::query("UPDATE worker_capabilities SET extra = ? WHERE operation = 'score_quality'")
        .bind(json!({SCORERS: listed}).to_string())
        .execute(fixture.cp.pool_for_test())
        .await
        .unwrap();
}

/// A check with two scorers of a converted file. The only worker has both of them.
async fn scoring_fixture() -> (RemoteFixture, u64) {
    let fixture = remote_fixture(
        &[("score_quality", vec!["shared_mount"])],
        &["score_quality"],
        &[],
    )
    .await;
    let cp = &fixture.cp;
    let root = create_remote_scan_root(&fixture, "score").await;
    for locator in ["film.avi", "film.mkv"] {
        seed_scan_location(cp, root, locator).await;
    }
    for sql in [
        "UPDATE file_versions SET produced_by = 'transcode', \
             produced_from_version_id = (SELECT MIN(id) FROM file_versions), \
             file_asset_id = (SELECT MIN(file_asset_id) FROM file_versions) \
         WHERE id = (SELECT MAX(id) FROM file_versions)",
        "INSERT INTO media_snapshots (file_version_id, probed_at, payload) \
         SELECT id, '1970-01-01T00:00:00Z', \
             '{\"streams\": [{\"kind\": \"video\", \"width\": 64, \"height\": 64}]}' \
         FROM file_versions",
    ] {
        sqlx::query(sql).execute(cp.pool_for_test()).await.unwrap();
    }
    list_scorers(&fixture, &["vmaf", "acme.faces"]).await;
    let path = "/remote-recover/score/film.mkv";
    let check = cp.request_quality_check(path, None, &[]).await.unwrap();
    (fixture, check)
}

#[tokio::test]
async fn a_worker_without_one_of_the_scorers_does_not_get_the_check() {
    let (fixture, _) = scoring_fixture().await;
    list_scorers(&fixture, &["vmaf"]).await;
    assert_missing_capability(&fixture, "one-scorer").await;
    list_scorers(&fixture, &["acme.faces", "banding", "vmaf"]).await;
    let outcome = fixture
        .cp
        .remote_acquire(fixture.acquire_input("all-scorers", "all-scorers"))
        .await
        .unwrap();
    leased_dispatch(&outcome);
}

#[tokio::test]
async fn only_scores_that_fit_the_listed_scorers_are_stored() {
    let (fixture, check) = scoring_fixture().await;
    let cp = &fixture.cp;
    require_vmaf(cp).await;
    let outcome = cp
        .remote_acquire(fixture.acquire_input("score", "score"))
        .await
        .unwrap();
    let dispatch = leased_dispatch(&outcome);
    let plan = &dispatch.artifact_access_plan;
    let access = json!({"validated": true, "owner_node_id": fixture.node_id.0,
        "access_evidence": plan.access_evidence});
    let result = |value: i64| {
        let scores = |name| json!({"scorer": name, "version": "1", "values": {"average": value}});
        json!({"scores": [scores("vmaf"), scores("acme.faces")], "artifact_access": access})
    };
    let complete = async |key: &str, result| {
        let input = fixture.complete_input(dispatch.lease_id, key, key);
        cp.remote_complete(RemoteCompleteInput { result, ..input })
            .await
    };
    let values = async || {
        let shown = serde_json::to_value(cp.quality_check(check).await.unwrap()).unwrap();
        let scorers = shown["scorers"].as_array().unwrap().iter();
        scorers
            .map(|scorer| scorer["measures"][0]["value"].clone())
            .collect::<Vec<_>>()
    };

    let error = complete("impossible", result(10_001)).await.unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::Conflict);
    let reason = "the scores were refused: `vmaf.average` is 100.01";
    assert!(error.to_string().contains(reason), "{error}");
    assert_eq!(values().await, [json!(null), json!(null)]);
    complete("possible", result(9_412)).await.unwrap();
    assert_eq!(values().await, [json!(94.12), json!(94.12)]);
    let verdict = cp.quality_check(check).await.unwrap().verdict;
    assert_eq!(verdict, Some(QualityVerdict::Passed));
}

async fn require_vmaf(cp: &ControlPlane) {
    sqlx::query("UPDATE quality_checks SET limits = '[\"vmaf.average >= 93\"]'")
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_check_whose_worker_gives_up_gets_its_verdict() {
    let (fixture, check) = scoring_fixture().await;
    let cp = &fixture.cp;
    require_vmaf(cp).await;
    let outcome = cp
        .remote_acquire(fixture.acquire_input("score", "score"))
        .await
        .unwrap();
    let lease = leased_dispatch(&outcome).lease_id;

    cp.remote_fail(RemoteFailInput {
        class: FailureClass::MalformedMedia,
        ..fixture.fail_input(lease, "fail", "fail")
    })
    .await
    .unwrap();

    let verdict = cp.quality_check(check).await.unwrap().verdict;
    assert_eq!(verdict, Some(QualityVerdict::NotScored));
}
