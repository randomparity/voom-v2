use super::*;

use time::Duration as TDuration;
use voom_core::{OperationKind, TicketOperation, WorkerId, WorkerKind};
use voom_events::payload::{TicketFailedRetriablePayload, TicketFailedTerminalPayload};
use voom_events::{EventEnvelope, EventKind, SubjectType};
use voom_store::repo::audit::events::{EventFilter, EventRepo, Page};
use voom_store::repo::execution::jobs::NewJob;
use voom_store::repo::execution::leases::NewLease;
use voom_store::repo::execution::tickets::NewTicket;
use voom_store::repo::execution::workers::{NewCapability, NewGrant};

use crate::cases::workers::RegisterWorkerInput;
use crate::cases::{cp, issue_link_targets, terminal_failure_issues};
use crate::workflow::WorkflowTicketPayload;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
const KIND: &str = "synthetic.workflow.operation.transcode_audio";
const WORKFLOW: &str = "wf";

fn now() -> OffsetDateTime {
    T0 + TDuration::seconds(5)
}

async fn open_job(cp: &ControlPlane) -> JobId {
    cp.open_job(NewJob {
        kind: "workflow".to_owned(),
        priority: 0,
        created_at: T0,
    })
    .await
    .unwrap()
    .id
}

/// A workflow-scoped ticket whose payload names the workflow but is missing
/// every other field `WorkflowTicketPayload` requires, so it never decodes.
async fn ticket_with(
    cp: &ControlPlane,
    job_id: JobId,
    payload: serde_json::Value,
    ready: bool,
) -> Ticket {
    let ticket = cp
        .create_ticket(NewTicket {
            job_id: Some(job_id),
            kind: TicketOperation::new(KIND).unwrap(),
            priority: 0,
            payload,
            max_attempts: 3,
            created_at: T0,
        })
        .await
        .unwrap();
    if ready {
        cp.mark_ready_if_unblocked(ticket.id, T0).await.unwrap();
    }
    cp.tickets().get(ticket.id).await.unwrap().unwrap()
}

async fn undecodable(cp: &ControlPlane) -> Ticket {
    let job_id = open_job(cp).await;
    ticket_with(
        cp,
        job_id,
        serde_json::json!({ "workflow_id": WORKFLOW }),
        true,
    )
    .await
}

fn decodable_payload() -> serde_json::Value {
    WorkflowTicketPayload::new_for_test(
        WORKFLOW,
        "plan",
        "audio",
        "file-000",
        OperationKind::TranscodeAudio,
        serde_json::json!({
            "operation": "transcode_audio",
            "path": "/library/file-000.mkv"
        }),
    )
    .to_ticket_payload()
    .unwrap()
}

async fn fail(cp: &ControlPlane, ticket: &Ticket) -> Result<UndecodableTicketOutcome, VoomError> {
    cp.fail_undecodable_workflow_ticket(ticket.job_id.unwrap(), WORKFLOW, ticket.id, now())
        .await
}

async fn failed(cp: &ControlPlane, ticket: &Ticket) -> (Ticket, IssueId) {
    match fail(cp, ticket).await.unwrap() {
        UndecodableTicketOutcome::Failed { ticket, issue_id } => (ticket, issue_id),
        other => panic!("expected Failed, got {other:?}"),
    }
}

async fn event_count(cp: &ControlPlane, kind: EventKind) -> usize {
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
        .items
        .len()
}

async fn count(cp: &ControlPlane, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn append(cp: &ControlPlane, ticket: &Ticket, payload: Event) {
    let mut tx = voom_store::test_support::begin_test_tx(cp.pool_for_test())
        .await
        .unwrap();
    cp.events()
        .append_in_tx(
            &mut tx,
            EventEnvelope {
                occurred_at: T0,
                subject_type: SubjectType::Ticket,
                subject_id: Some(ticket.id.0),
                trace_id: None,
                payload,
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

fn terminal_event(ticket: &Ticket, issue_id: Option<IssueId>) -> Event {
    Event::TicketFailedTerminal(TicketFailedTerminalPayload {
        ticket_id: ticket.id,
        attempt: 1,
        max_attempts: 3,
        reason: "seeded".to_owned(),
        class: FailureClass::MalformedTicketPayload,
        issue_id,
    })
}

async fn force_failed(cp: &ControlPlane, ticket: &Ticket) {
    sqlx::query("UPDATE tickets SET state = 'failed' WHERE id = ?")
        .bind(i64::try_from(ticket.id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();
}

async fn eligible_worker(cp: &ControlPlane, ticket: &Ticket) -> WorkerId {
    let worker = cp
        .register_worker(RegisterWorkerInput {
            name: "alpha".to_owned(),
            kind: WorkerKind::Synthetic,
        })
        .await
        .unwrap();
    cp.record_capability(NewCapability {
        worker_id: worker.id,
        operation: ticket.kind.clone(),
        codecs: Vec::new(),
        hardware: Vec::new(),
        artifact_access: Vec::new(),
        extra: serde_json::json!({}),
    })
    .await
    .unwrap();
    cp.record_grant(NewGrant {
        worker_id: worker.id,
        can_execute: vec![ticket.kind.clone()],
        can_access_read: Vec::new(),
        can_access_write: Vec::new(),
        denies: Vec::new(),
        max_parallel: serde_json::json!({}),
    })
    .await
    .unwrap();
    worker.id
}

async fn insert_success_lease(cp: &ControlPlane, ticket: &Ticket) {
    let worker = eligible_worker(cp, ticket).await;
    sqlx::query(
        "INSERT INTO leases (ticket_id, worker_id, state, acquired_at, expires_at, \
         last_heartbeat_at, ttl_seconds, release_reason, released_at) \
         VALUES (?, ?, 'released', '1970-01-01T00:00:00Z', '1970-01-01T00:01:00Z', \
                 '1970-01-01T00:00:00Z', 60, 'released', '1970-01-01T00:00:30Z')",
    )
    .bind(i64::try_from(ticket.id.0).unwrap())
    .bind(i64::try_from(worker.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

/// The undecodable row leaves `ready` for `failed` without ever leasing, with
/// the ADR 0018 issue linked to the ticket alone, while a decodable sibling in
/// the same workflow is untouched — the property #957 needs to keep
/// dispatching the rest of a mixed batch.
#[tokio::test]
async fn fails_an_undecodable_ticket_terminally_without_a_lease() {
    let (cp, _tmp) = cp().await;
    let bad = undecodable(&cp).await;
    let sibling = ticket_with(&cp, bad.job_id.unwrap(), decodable_payload(), true).await;

    let (ticket, issue_id) = failed(&cp, &bad).await;

    assert_eq!(ticket.state, TicketState::Failed);
    assert_eq!(ticket.attempt, 1);
    assert_eq!(count(&cp, "SELECT COUNT(*) FROM leases").await, 0);
    let stored_sibling = cp.tickets().get(sibling.id).await.unwrap().unwrap();
    assert_eq!(stored_sibling.state, TicketState::Ready);
    assert_eq!(stored_sibling.attempt, 0);

    let event = cp
        .events()
        .latest_ticket_failure(bad.id)
        .await
        .unwrap()
        .unwrap();
    let Event::TicketFailedTerminal(payload) = event.payload else {
        panic!("expected a terminal failure event");
    };
    assert_eq!(payload.class, FailureClass::MalformedTicketPayload);
    assert_eq!(payload.issue_id, Some(issue_id));
    assert_eq!(payload.attempt, 1);
    assert!(
        payload
            .reason
            .starts_with("workflow ticket payload could not be decoded before lease acquisition: "),
        "{}",
        payload.reason
    );
    assert_eq!(event_count(&cp, EventKind::TicketFailedRetriable).await, 0);

    let issues = terminal_failure_issues(&cp).await;
    assert_eq!(issues.len(), 1);
    assert_eq!(
        IssueId(u64::try_from(issues[0].id).unwrap()),
        issue_id,
        "the event names the issue it opened"
    );
    assert_eq!(issues[0].severity, "high");
    assert_eq!(
        issue_link_targets(&cp, issues[0].id).await,
        vec![("ticket".to_owned(), i64::try_from(bad.id.0).unwrap())]
    );
}

/// A second executor pass over the same row must see success, not a conflict,
/// and must not open a second issue or append a second event.
#[tokio::test]
async fn replay_returns_already_failed_and_writes_nothing() {
    let (cp, _tmp) = cp().await;
    let bad = undecodable(&cp).await;
    let (_, issue_id) = failed(&cp, &bad).await;

    let outcome = fail(&cp, &bad).await.unwrap();

    let UndecodableTicketOutcome::AlreadyFailed {
        ticket,
        issue_id: replayed,
    } = outcome
    else {
        panic!("expected AlreadyFailed, got {outcome:?}");
    };
    assert_eq!(ticket.id, bad.id);
    assert_eq!(replayed, issue_id);
    assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 1);
    assert_eq!(terminal_failure_issues(&cp).await.len(), 1);
}

/// #937's guard: when the operator's cancellation commits first, the ticket
/// keeps its `ready` state and history instead of being failed underneath it.
#[tokio::test]
async fn cancelled_job_leaves_the_ticket_unchanged() {
    let (cp, _tmp) = cp().await;
    let bad = undecodable(&cp).await;
    cp.cancel_job(bad.job_id.unwrap(), "operator cancelled".to_owned(), T0)
        .await
        .unwrap();

    let outcome = fail(&cp, &bad).await.unwrap();

    let UndecodableTicketOutcome::JobCancelled { ticket } = outcome else {
        panic!("expected JobCancelled, got {outcome:?}");
    };
    assert_eq!(ticket.id, bad.id);
    let stored = cp.tickets().get(bad.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TicketState::Ready);
    assert_eq!(stored.attempt, 0);
    assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 0);
    assert!(terminal_failure_issues(&cp).await.is_empty());
}

/// The writer is guarded: it never trusts the caller's claim that a row is
/// undecodable, never fails a row outside the named workflow, and never
/// fails one that is leased, not yet eligible, or not ready. Each refusal
/// leaves the row exactly as it was.
#[tokio::test]
async fn refuses_without_mutation() {
    let (cp, _tmp) = cp().await;
    let job_id = open_job(&cp).await;
    let other_job = open_job(&cp).await;
    let good = ticket_with(&cp, job_id, decodable_payload(), true).await;
    let bad = ticket_with(
        &cp,
        job_id,
        serde_json::json!({ "workflow_id": WORKFLOW }),
        true,
    )
    .await;
    let other = ticket_with(
        &cp,
        job_id,
        serde_json::json!({ "workflow_id": "other" }),
        true,
    )
    .await;
    let pending = ticket_with(
        &cp,
        job_id,
        serde_json::json!({ "workflow_id": WORKFLOW }),
        false,
    )
    .await;
    let leased = ticket_with(
        &cp,
        job_id,
        serde_json::json!({ "workflow_id": WORKFLOW }),
        true,
    )
    .await;
    let worker = eligible_worker(&cp, &leased).await;
    cp.acquire_lease(NewLease {
        ticket_id: leased.id,
        worker_id: worker,
        ttl: TDuration::seconds(60),
        now: T0,
    })
    .await
    .unwrap();
    // Acquiring moved the row to `leased`; put it back to `ready` under its
    // still-held lease so the case reaches the held-lease guard rather than
    // the generic not-ready refusal.
    sqlx::query("UPDATE tickets SET state = 'ready' WHERE id = ?")
        .bind(i64::try_from(leased.id.0).unwrap())
        .execute(cp.pool_for_test())
        .await
        .unwrap();

    let cases = [
        ("decodable payload", job_id, good.id, now()),
        ("wrong job", other_job, bad.id, now()),
        ("wrong workflow", job_id, other.id, now()),
        ("held lease", job_id, leased.id, now()),
        (
            "not yet eligible",
            job_id,
            bad.id,
            T0 - TDuration::seconds(1),
        ),
        ("pending", job_id, pending.id, now()),
    ];
    for (label, job, ticket_id, at) in cases {
        let before = cp.tickets().get(ticket_id).await.unwrap().unwrap();

        let err = cp
            .fail_undecodable_workflow_ticket(job, WORKFLOW, ticket_id, at)
            .await
            .unwrap_err();

        assert!(matches!(err, VoomError::Conflict(_)), "{label}: {err:?}");
        if label == "held lease" {
            assert!(err.to_string().contains("active lease"), "{err}");
        }
        let after = cp.tickets().get(ticket_id).await.unwrap().unwrap();
        assert_eq!(after.state, before.state, "{label}");
        assert_eq!(after.epoch, before.epoch, "{label}");
    }
    assert_eq!(event_count(&cp, EventKind::TicketFailedTerminal).await, 0);
    assert!(terminal_failure_issues(&cp).await.is_empty());
}

/// A ready row cannot carry a lease that concluded it; that history is
/// corrupt storage, reported as such rather than overwritten.
#[tokio::test]
async fn ready_ticket_with_concluded_lease_is_database_error() {
    let (cp, _tmp) = cp().await;
    let bad = undecodable(&cp).await;
    insert_success_lease(&cp, &bad).await;

    let err = fail(&cp, &bad).await.unwrap_err();

    assert!(matches!(err, VoomError::Database { .. }), "{err:?}");
    let stored = cp.tickets().get(bad.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TicketState::Ready);
    assert!(terminal_failure_issues(&cp).await.is_empty());
}

/// A replay proves the earlier containment from durable evidence. Each kind
/// of missing or contradictory evidence is corruption, never a domain
/// absence the caller could mistake for success.
#[tokio::test]
async fn failed_ticket_without_contained_evidence_is_database_error() {
    async fn assert_corrupt(cp: &ControlPlane, ticket: &Ticket, label: &str) {
        let err = fail(cp, ticket).await.unwrap_err();
        assert!(
            matches!(err, VoomError::Database { .. }),
            "{label}: {err:?}"
        );
    }

    let (cp, _tmp) = cp().await;
    let no_event = undecodable(&cp).await;
    force_failed(&cp, &no_event).await;
    assert_corrupt(&cp, &no_event, "no failure event").await;

    let retriable = undecodable(&cp).await;
    force_failed(&cp, &retriable).await;
    let retriable_event = Event::TicketFailedRetriable(TicketFailedRetriablePayload {
        ticket_id: retriable.id,
        attempt: 1,
        max_attempts: 3,
        reason: "seeded".to_owned(),
        class: FailureClass::MalformedTicketPayload,
        next_eligible_at: T0,
    });
    append(&cp, &retriable, retriable_event).await;
    assert_corrupt(&cp, &retriable, "latest event retriable").await;

    let no_issue_id = undecodable(&cp).await;
    force_failed(&cp, &no_issue_id).await;
    append(&cp, &no_issue_id, terminal_event(&no_issue_id, None)).await;
    assert_corrupt(&cp, &no_issue_id, "event without issue id").await;

    let missing_issue = undecodable(&cp).await;
    force_failed(&cp, &missing_issue).await;
    append(
        &cp,
        &missing_issue,
        terminal_event(&missing_issue, Some(IssueId(999))),
    )
    .await;
    assert_corrupt(&cp, &missing_issue, "issue missing").await;

    let mismatched = undecodable(&cp).await;
    let (_, issue_id) = failed(&cp, &mismatched).await;
    append(
        &cp,
        &mismatched,
        terminal_event(&mismatched, Some(IssueId(issue_id.0 + 1000))),
    )
    .await;
    assert_corrupt(&cp, &mismatched, "issue id mismatch").await;

    let lease_linked = undecodable(&cp).await;
    let (_, issue_id) = failed(&cp, &lease_linked).await;
    sqlx::query(
        "INSERT INTO issue_links (issue_id, link_type, target_type, target_id, created_at) \
         VALUES (?, 'lease', 'lease', 42, '1970-01-01T00:00:00Z')",
    )
    .bind(i64::try_from(issue_id.0).unwrap())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
    assert_corrupt(&cp, &lease_linked, "lease-linked issue").await;

    let concluded = undecodable(&cp).await;
    failed(&cp, &concluded).await;
    insert_success_lease(&cp, &concluded).await;
    assert_corrupt(&cp, &concluded, "concluded lease").await;
}

/// A row that failed through another path is terminal but not this writer's
/// to claim: the caller learns that from a conflict, not a fake success.
#[tokio::test]
async fn failed_by_another_class_is_conflict() {
    let (cp, _tmp) = cp().await;
    let bad = undecodable(&cp).await;
    cp.record_pre_lease_ticket_failure(bad.id, FailureClass::AmbiguousWorkerSelection, now())
        .await
        .unwrap();

    let err = fail(&cp, &bad).await.unwrap_err();

    assert!(matches!(err, VoomError::Conflict(_)), "{err:?}");
}

#[tokio::test]
async fn missing_ticket_is_not_found() {
    let (cp, _tmp) = cp().await;
    let job_id = open_job(&cp).await;

    let err = cp
        .fail_undecodable_workflow_ticket(job_id, WORKFLOW, TicketId(404), now())
        .await
        .unwrap_err();

    assert!(matches!(err, VoomError::NotFound(_)), "{err:?}");
}
