use super::*;

use std::sync::Arc;
use voom_store::StorePool;

use time::{Duration as TDuration, OffsetDateTime};
use voom_core::{FailureClass, TicketOperation, VoomError, WorkerKind};
use voom_events::EventKind;
use voom_store::repo::audit::events::{EventFilter, EventPage, EventRepo, Page};
use voom_store::repo::execution::jobs::NewJob;
use voom_store::repo::execution::leases::NewLease;
use voom_store::repo::execution::tickets::TicketState;
use voom_store::repo::execution::workers::{NewCapability, NewGrant};

use crate::cases::workers::RegisterWorkerInput;
use crate::cases::{cp, issue_link_targets, terminal_failure_issues};
use voom_store::tx::begin_write_first;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;

fn ticket_with_max_attempts(kind: &str, max_attempts: u32) -> NewTicket {
    NewTicket {
        job_id: None,
        kind: TicketOperation::new(kind).unwrap(),
        priority: 0,
        payload: serde_json::json!({}),
        max_attempts,
        created_at: T0,
    }
}

fn ticket(kind: &str) -> NewTicket {
    ticket_with_max_attempts(kind, 1)
}

fn worker(name: &str) -> RegisterWorkerInput {
    RegisterWorkerInput {
        name: name.to_owned(),
        kind: WorkerKind::Synthetic,
    }
}

#[tokio::test]
async fn create_ticket_emits_ticket_created() {
    let (cp, _tmp) = cp().await;
    let t = cp.create_ticket(ticket("test.noop")).await.unwrap();
    let page = cp
        .events()
        .list(
            EventFilter {
                kind: Some(EventKind::TicketCreated),
                ..EventFilter::default()
            },
            Page {
                limit: 10,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].envelope.subject_id, Some(t.id.0));
}

#[tokio::test]
async fn mark_ready_emits_one_ticket_ready_per_promoted() {
    let (cp, _tmp) = cp().await;
    let t = cp.create_ticket(ticket("test.noop")).await.unwrap();
    let promoted = cp
        .mark_ready_if_unblocked(t.id, OffsetDateTime::UNIX_EPOCH)
        .await
        .unwrap();
    assert_eq!(promoted.len(), 1);
    let page = cp
        .events()
        .list(
            EventFilter {
                kind: Some(EventKind::TicketReady),
                ..EventFilter::default()
            },
            Page {
                limit: 10,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
}

#[tokio::test]
async fn mark_ready_emits_nothing_when_not_eligible() {
    let (cp, _tmp) = cp().await;
    let parent = cp.create_ticket(ticket("parent")).await.unwrap();
    let child = cp.create_ticket(ticket("child")).await.unwrap();
    cp.tickets()
        .add_dependency(child.id, parent.id)
        .await
        .unwrap();
    let promoted = cp
        .mark_ready_if_unblocked(child.id, OffsetDateTime::UNIX_EPOCH)
        .await
        .unwrap();
    assert!(promoted.is_empty());
    let page = cp
        .events()
        .list(
            EventFilter {
                kind: Some(EventKind::TicketReady),
                ..EventFilter::default()
            },
            Page {
                limit: 10,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert!(page.items.is_empty());
}

#[tokio::test]
async fn mark_ready_reserves_writer_lock_before_repository_reads() {
    let (cp, _tmp) = cp().await;
    let ticket = cp.create_ticket(ticket("writer-lock")).await.unwrap();
    let observer = Arc::new(MarkReadyTransactionObserver::default());
    let operation_cp = cp.clone();
    let operation_observer = Arc::clone(&observer);
    let mut operation = tokio::spawn(async move {
        operation_cp
            .mark_ready_if_unblocked_observed(ticket.id, T0, Some(operation_observer.as_ref()))
            .await
    });

    tokio::select! {
        () = observer.begun.notified() => {}
        result = &mut operation => {
            panic!("ticket readiness ended before acquiring its transaction: {result:?}");
        }
    }
    let mut contender = cp.pool_for_test().acquire().await.unwrap();
    sqlx::query("PRAGMA busy_timeout = 0")
        .execute(&mut *contender)
        .await
        .unwrap();
    let contender_begin = sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *contender)
        .await;
    let contention_failure = match contender_begin {
        Ok(_) => {
            sqlx::query("ROLLBACK")
                .execute(&mut *contender)
                .await
                .unwrap();
            Some("competing writer acquired the lock".to_owned())
        }
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("5") => None,
        Err(error) => Some(format!(
            "competing writer returned an unexpected error: {error}"
        )),
    };

    observer.release.notify_one();
    let promoted = operation.await.unwrap().unwrap();

    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].state, TicketState::Ready);
    assert_eq!(event_count(&cp, EventKind::TicketReady).await, 1);
    assert!(
        contention_failure.is_none(),
        "ticket readiness must reserve SQLite's writer lock before repository reads: {}",
        contention_failure.unwrap_or_default()
    );
}

#[tokio::test]
async fn ticket_lifecycle_in_tx_commits_multiple_ready_roots_and_events() {
    let (cp, _tmp) = cp().await;
    let mut tx = begin_write_first(
        &StorePool::wrap(&cp.pool),
        "tickets_test: ticket_lifecycle_commits",
    )
    .await
    .unwrap();
    let mut created = Vec::new();

    for kind in ["root.one", "root.two"] {
        let ticket = cp.create_ticket_in_tx(&mut tx, ticket(kind)).await.unwrap();
        let promoted = cp
            .mark_ready_if_unblocked_in_tx(&mut tx, ticket.id, T0)
            .await
            .unwrap();
        assert_eq!(promoted.len(), 1);
        created.push(ticket.id);
    }
    commit_tx(tx).await.unwrap();

    for ticket_id in created {
        let ticket = cp.tickets().get(ticket_id).await.unwrap().unwrap();
        assert_eq!(ticket.state, TicketState::Ready);
    }
    assert_eq!(event_count(&cp, EventKind::TicketCreated).await, 2);
    assert_eq!(event_count(&cp, EventKind::TicketReady).await, 2);
}

#[tokio::test]
async fn ticket_lifecycle_in_tx_rolls_back_rows_and_events_together() {
    let (cp, _tmp) = cp().await;
    let mut tx = begin_write_first(
        &StorePool::wrap(&cp.pool),
        "tickets_test: ticket_lifecycle_rolls_back",
    )
    .await
    .unwrap();
    let ticket = cp
        .create_ticket_in_tx(&mut tx, ticket("root.rollback"))
        .await
        .unwrap();
    cp.mark_ready_if_unblocked_in_tx(&mut tx, ticket.id, T0)
        .await
        .unwrap();
    tx.rollback().await.unwrap();

    assert_eq!(ticket_count(&cp).await, 0);
    assert_eq!(event_count(&cp, EventKind::TicketCreated).await, 0);
    assert_eq!(event_count(&cp, EventKind::TicketReady).await, 0);
}

#[tokio::test]
async fn pre_lease_no_eligible_worker_requeues_without_creating_lease() {
    let (cp, _tmp) = cp().await;
    let t = cp
        .create_ticket(ticket_with_max_attempts("test.noop", 3))
        .await
        .unwrap();
    cp.mark_ready_if_unblocked(t.id, T0).await.unwrap();

    let now = T0 + TDuration::seconds(5);
    let (ticket, terminal) = recorded(
        cp.record_pre_lease_ticket_failure(t.id, FailureClass::NoEligibleWorker, now)
            .await
            .unwrap(),
    );

    assert!(!terminal);
    assert_eq!(ticket.state, TicketState::Ready);
    assert_eq!(ticket.attempt, 1);
    assert!(ticket.next_eligible_at >= now);
    assert!(ticket.next_eligible_at <= now + TDuration::seconds(10));
    assert_eq!(lease_count(&cp).await, 0);
    assert_eq!(event_count(&cp, EventKind::LeaseAcquired).await, 0);
    assert_eq!(event_count(&cp, EventKind::LeaseReleased).await, 0);

    let page = events(&cp, EventKind::TicketFailedRetriable).await;
    assert_eq!(page.items.len(), 1);
    let voom_events::Event::TicketFailedRetriable(payload) = &page.items[0].envelope.payload else {
        panic!("expected TicketFailedRetriable payload");
    };
    assert_eq!(payload.ticket_id, t.id);
    assert_eq!(payload.attempt, 1);
    assert_eq!(payload.max_attempts, 3);
    assert_eq!(payload.class, FailureClass::NoEligibleWorker);
    assert_eq!(
        payload.reason,
        "no eligible worker before lease acquisition"
    );
    assert_eq!(payload.next_eligible_at, ticket.next_eligible_at);
    assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 0);
}

#[tokio::test]
async fn pre_lease_no_eligible_worker_rejects_retry_before_next_eligible_at() {
    let (cp, _tmp) = cp().await;
    let t = cp
        .create_ticket(ticket_with_max_attempts("test.noop", 3))
        .await
        .unwrap();
    cp.mark_ready_if_unblocked(t.id, T0).await.unwrap();

    let now = T0 + TDuration::seconds(5);
    let (first, _) = recorded(
        cp.record_pre_lease_ticket_failure(t.id, FailureClass::NoEligibleWorker, now)
            .await
            .unwrap(),
    );

    let err = cp
        .record_pre_lease_ticket_failure(t.id, FailureClass::NoEligibleWorker, now)
        .await
        .unwrap_err();

    assert!(matches!(err, VoomError::Conflict(_)));
    let unchanged = cp.tickets().get(t.id).await.unwrap().unwrap();
    assert_eq!(unchanged.attempt, first.attempt);
    assert_eq!(unchanged.state, TicketState::Ready);
    assert_eq!(unchanged.next_eligible_at, first.next_eligible_at);
    assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 1);
    assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 0);
}

#[tokio::test]
async fn pre_lease_ambiguous_worker_selection_terminal_fails_immediately() {
    let (cp, _tmp) = cp().await;
    let t = cp
        .create_ticket(ticket_with_max_attempts("test.noop", 3))
        .await
        .unwrap();
    cp.mark_ready_if_unblocked(t.id, T0).await.unwrap();

    let (ticket, terminal) = recorded(
        cp.record_pre_lease_ticket_failure(
            t.id,
            FailureClass::AmbiguousWorkerSelection,
            T0 + TDuration::seconds(5),
        )
        .await
        .unwrap(),
    );

    assert!(terminal);
    assert_eq!(ticket.state, TicketState::Failed);
    assert_eq!(ticket.attempt, 1);
    assert_eq!(lease_count(&cp).await, 0);
    assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 0);

    let page = events(&cp, EventKind::TicketFailedTerminal).await;
    assert_eq!(page.items.len(), 1);
    let voom_events::Event::TicketFailedTerminal(payload) = &page.items[0].envelope.payload else {
        panic!("expected TicketFailedTerminal payload");
    };
    assert_eq!(payload.ticket_id, t.id);
    assert_eq!(payload.attempt, 1);
    assert_eq!(payload.max_attempts, 3);
    assert_eq!(payload.class, FailureClass::AmbiguousWorkerSelection);
    assert_eq!(
        payload.reason,
        "ambiguous worker selection before lease acquisition"
    );

    // The terminal transition opens exactly one operator-required
    // terminal_failure issue, linked to the ticket only (no lease exists on
    // the pre-lease path), and stamps its id on the payload.
    let issues = terminal_failure_issues(&cp).await;
    assert_eq!(issues.len(), 1);
    let issue = &issues[0];
    assert_eq!(
        payload.issue_id,
        Some(voom_core::IssueId(u64::try_from(issue.id).unwrap()))
    );
    assert_eq!(issue.severity, "high");
    assert_eq!(issue.priority, "high");
    assert_eq!(issue.priority_source, "system");
    assert_eq!(issue.status, "open");
    assert_eq!(
        issue.dedupe_key.as_deref(),
        Some(format!("terminal_failure:ticket:{}", t.id.0).as_str())
    );
    assert_eq!(
        issue_link_targets(&cp, issue.id).await,
        vec![("ticket".to_owned(), i64::try_from(t.id.0).unwrap())]
    );
}

#[tokio::test]
async fn pre_lease_no_eligible_worker_terminal_fails_when_attempts_exhausted() {
    let (cp, _tmp) = cp().await;
    let t = cp
        .create_ticket(ticket_with_max_attempts("test.noop", 1))
        .await
        .unwrap();
    cp.mark_ready_if_unblocked(t.id, T0).await.unwrap();

    let (ticket, terminal) = recorded(
        cp.record_pre_lease_ticket_failure(
            t.id,
            FailureClass::NoEligibleWorker,
            T0 + TDuration::seconds(5),
        )
        .await
        .unwrap(),
    );

    assert!(terminal);
    assert_eq!(ticket.state, TicketState::Failed);
    assert_eq!(ticket.attempt, 1);
    assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 0);

    let page = events(&cp, EventKind::TicketFailedTerminal).await;
    assert_eq!(page.items.len(), 1);
    let voom_events::Event::TicketFailedTerminal(payload) = &page.items[0].envelope.payload else {
        panic!("expected TicketFailedTerminal payload");
    };
    assert_eq!(payload.ticket_id, t.id);
    assert_eq!(payload.attempt, 1);
    assert_eq!(payload.max_attempts, 1);
    assert_eq!(payload.class, FailureClass::NoEligibleWorker);
}

#[tokio::test]
async fn pre_lease_failure_rejects_non_ready_ticket_without_mutation() {
    let (cp, _tmp) = cp().await;
    let t = cp
        .create_ticket(ticket_with_max_attempts("test.noop", 3))
        .await
        .unwrap();

    let err = cp
        .record_pre_lease_ticket_failure(
            t.id,
            FailureClass::NoEligibleWorker,
            T0 + TDuration::seconds(5),
        )
        .await
        .unwrap_err();

    assert!(matches!(err, VoomError::Conflict(_)));
    let unchanged = cp.tickets().get(t.id).await.unwrap().unwrap();
    assert_eq!(unchanged.state, TicketState::Pending);
    assert_eq!(unchanged.attempt, 0);
    assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 0);
    assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 0);
}

#[tokio::test]
async fn pre_lease_failure_rejects_ticket_with_active_lease() {
    let (cp, _tmp) = cp().await;
    let t = cp
        .create_ticket(ticket_with_max_attempts("test.noop", 3))
        .await
        .unwrap();
    cp.mark_ready_if_unblocked(t.id, T0).await.unwrap();
    let w = cp.register_worker(worker("alpha")).await.unwrap();
    cp.record_capability(NewCapability {
        worker_id: w.id,
        operation: t.kind.clone(),
        codecs: Vec::new(),
        hardware: Vec::new(),
        artifact_access: Vec::new(),
        extra: serde_json::json!({}),
    })
    .await
    .unwrap();
    cp.record_grant(NewGrant {
        worker_id: w.id,
        can_execute: vec![t.kind.clone()],
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: Vec::new(),
        max_parallel: serde_json::json!({}),
    })
    .await
    .unwrap();
    cp.acquire_lease(NewLease {
        ticket_id: t.id,
        worker_id: w.id,
        ttl: TDuration::seconds(60),
        now: T0,
    })
    .await
    .unwrap();

    let err = cp
        .record_pre_lease_ticket_failure(
            t.id,
            FailureClass::NoEligibleWorker,
            T0 + TDuration::seconds(5),
        )
        .await
        .unwrap_err();

    assert!(matches!(err, VoomError::Conflict(_)));
    assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 0);
    assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 0);
}

#[tokio::test]
async fn pre_lease_failure_rejects_unsupported_failure_class_without_mutation() {
    let (cp, _tmp) = cp().await;
    let t = cp
        .create_ticket(ticket_with_max_attempts("test.noop", 3))
        .await
        .unwrap();
    cp.mark_ready_if_unblocked(t.id, T0).await.unwrap();

    let err = cp
        .record_pre_lease_ticket_failure(
            t.id,
            FailureClass::WorkerTimeout,
            T0 + TDuration::seconds(5),
        )
        .await
        .unwrap_err();

    assert!(matches!(err, VoomError::Config(_)));
    let unchanged = cp.tickets().get(t.id).await.unwrap().unwrap();
    assert_eq!(unchanged.state, TicketState::Ready);
    assert_eq!(unchanged.attempt, 0);
    assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 0);
    assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 0);
}

/// The executor selects a worker outside any transaction and records the
/// selection failure afterwards (issue #937). When the parent job's
/// cancellation commits in that window, recording the failure would consume an
/// attempt and rewrite the ticket's history after the operator stopped the job,
/// so the writer must leave every trace of the ticket exactly as cancellation
/// found it.
#[tokio::test]
async fn pre_lease_failure_after_job_cancellation_preserves_ticket_history() {
    for class in [
        FailureClass::NoEligibleWorker,
        FailureClass::AmbiguousWorkerSelection,
    ] {
        let (cp, _tmp) = cp().await;
        let t = ready_job_ticket(&cp).await;
        let job_id = t.job_id.unwrap();
        cp.cancel_job(job_id, "operator cancelled".to_owned(), T0)
            .await
            .unwrap();

        let outcome = cp
            .record_pre_lease_ticket_failure(t.id, class, T0 + TDuration::seconds(5))
            .await
            .unwrap();

        let PreLeaseFailureOutcome::JobCancelled { ticket } = outcome else {
            panic!("{class:?}: a cancelled job's ticket must not record a failure");
        };
        assert_eq!(ticket.id, t.id);
        let stored = cp.tickets().get(t.id).await.unwrap().unwrap();
        assert_eq!(stored.state, TicketState::Ready, "{class:?}");
        assert_eq!(stored.attempt, 0, "{class:?}");
        assert_eq!(stored.next_eligible_at, t.next_eligible_at, "{class:?}");
        assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 0);
        assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 0);
        assert!(terminal_failure_issues(&cp).await.is_empty(), "{class:?}");
    }
}

/// The guard reads the parent job, so an open job must still take the existing
/// retry path rather than being mistaken for a cancelled one.
#[tokio::test]
async fn pre_lease_failure_for_an_open_job_still_records() {
    let (cp, _tmp) = cp().await;
    let t = ready_job_ticket(&cp).await;

    let (ticket, terminal) = recorded(
        cp.record_pre_lease_ticket_failure(
            t.id,
            FailureClass::NoEligibleWorker,
            T0 + TDuration::seconds(5),
        )
        .await
        .unwrap(),
    );

    assert!(!terminal);
    assert_eq!(ticket.state, TicketState::Ready);
    assert_eq!(ticket.attempt, 1);
    assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 1);
}

async fn ready_job_ticket(cp: &crate::ControlPlane) -> Ticket {
    let job = cp
        .open_job(NewJob {
            kind: "workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    let mut input = ticket_with_max_attempts("test.noop", 3);
    input.job_id = Some(job.id);
    let t = cp.create_ticket(input).await.unwrap();
    cp.mark_ready_if_unblocked(t.id, T0).await.unwrap();
    cp.tickets().get(t.id).await.unwrap().unwrap()
}

fn recorded(outcome: PreLeaseFailureOutcome) -> (Ticket, bool) {
    match outcome {
        PreLeaseFailureOutcome::Recorded { ticket, terminal } => (ticket, terminal),
        PreLeaseFailureOutcome::JobCancelled { ticket } => {
            panic!("ticket {} unexpectedly reported a cancelled job", ticket.id)
        }
    }
}

async fn events(cp: &crate::ControlPlane, kind: EventKind) -> EventPage {
    cp.events()
        .list(
            EventFilter {
                kind: Some(kind),
                ..EventFilter::default()
            },
            Page {
                limit: 10,
                cursor: None,
            },
        )
        .await
        .unwrap()
}

async fn event_count(cp: &crate::ControlPlane, kind: EventKind) -> usize {
    events(cp, kind).await.items.len()
}

async fn lease_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM leases")
        .fetch_one(&cp.pool)
        .await
        .unwrap()
}

async fn ticket_count(cp: &crate::ControlPlane) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM tickets")
        .fetch_one(&cp.pool)
        .await
        .unwrap()
}
