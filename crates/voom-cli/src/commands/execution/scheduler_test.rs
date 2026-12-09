use serde_json::json;
use time::OffsetDateTime;
use voom_core::{NodeId, TicketId, WorkerId};
use voom_store::repo::execution::scheduler_decisions::{
    NewSchedulerDecision, SchedulerDecisionKind, SchedulerDecisionOutcome, SchedulerReasonCode,
    SchedulerRequestSource,
};

use super::*;

#[tokio::test]
async fn decision_data_maps_full_record() {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let url = voom_store::test_support::sqlite_url_for(tmp.path());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    seed_refs(&pool).await;
    let repo = voom_store::repo::execution::scheduler_decisions::SqliteSchedulerDecisionRepo::new(
        pool.into(),
    );
    let created = repo
        .create(NewSchedulerDecision {
            decision_kind: SchedulerDecisionKind::LeaseAcquire,
            request_source: SchedulerRequestSource::RemoteAcquire,
            idempotency_key: Some("idem".to_owned()),
            request_node_id: Some(NodeId(1)),
            request_worker_id: Some(WorkerId(2)),
            ticket_id: Some(TicketId(3)),
            selected_worker_id: Some(WorkerId(2)),
            selected_node_id: Some(NodeId(1)),
            selected_lease_id: Some(voom_core::LeaseId(4)),
            outcome: SchedulerDecisionOutcome::Selected,
            reason_code: SchedulerReasonCode::Selected,
            summary: "selected".to_owned(),
            candidate_count: 1,
            selected_score: Some(100),
            suppression_key: None,
            access_evidence: None,
            explanation: json!({"scoring_version":1}),
            now: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();

    let summary = DecisionSummaryData::from(created.clone());
    let data = DecisionData::from(created);

    assert_eq!(summary.id, 1);
    assert_eq!(summary.created_at, "1970-01-01 0:00:00.0 +00:00:00");
    assert_eq!(summary.outcome, "selected");
    assert_eq!(summary.reason_code, "selected");
    assert_eq!(summary.summary, "selected");
    assert_eq!(summary.request_worker_id, Some(2));
    assert_eq!(summary.request_node_id, Some(1));
    assert_eq!(summary.ticket_id, Some(3));
    assert_eq!(summary.selected_worker_id, Some(2));
    assert_eq!(summary.selected_node_id, Some(1));
    assert_eq!(summary.selected_lease_id, Some(4));
    assert_eq!(summary.candidate_count, 1);
    assert_eq!(summary.selected_score, Some(100));
    assert_eq!(summary.suppressed_count, 0);

    assert_eq!(data.created_at, summary.created_at);
    assert_eq!(data.updated_at, "1970-01-01 0:00:00.0 +00:00:00");
    assert_eq!(data.reason_code, summary.reason_code);
    assert_eq!(data.summary, summary.summary);
    assert_eq!(data.request_worker_id, summary.request_worker_id);
    assert_eq!(data.request_node_id, summary.request_node_id);
    assert_eq!(data.ticket_id, summary.ticket_id);
    assert_eq!(data.selected_worker_id, summary.selected_worker_id);
    assert_eq!(data.selected_node_id, summary.selected_node_id);
    assert_eq!(data.selected_lease_id, summary.selected_lease_id);
    assert_eq!(data.candidate_count, summary.candidate_count);
    assert_eq!(data.selected_score, summary.selected_score);
    assert_eq!(data.suppressed_count, summary.suppressed_count);
    assert_eq!(data.explanation_json, json!({"scoring_version":1}));
}

async fn seed_refs(pool: &sqlx::SqlitePool) {
    sqlx::query(
        "INSERT INTO nodes \
         (id, name, kind, status, registered_at, last_seen_at, heartbeat_ttl_seconds, \
          auth_token_hash, auth_token_hint, metadata) \
         VALUES (1, 'node-1', 'remote', 'active', '1970-01-01T00:00:00Z', \
                 '1970-01-01T00:00:00Z', 60, 'hash', 'hint', '{}')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workers (id, name, kind, status, node_id, registered_at, last_seen_at) \
         VALUES (2, 'worker-2', 'remote', 'active', 1, \
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tickets \
         (id, job_id, kind, state, priority, payload, attempt, max_attempts, \
          next_eligible_at, created_at, state_changed_at) \
         VALUES (3, NULL, 'probe_file', 'ready', 0, '{}', 0, 3, \
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', \
                 '1970-01-01T00:00:00Z')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO leases \
         (id, ticket_id, worker_id, state, acquired_at, expires_at, last_heartbeat_at, ttl_seconds) \
         VALUES (4, 3, 2, 'held', '1970-01-01T00:00:00Z', '1970-01-01T00:01:00Z', \
                 '1970-01-01T00:00:00Z', 60)",
    )
    .execute(pool)
    .await
    .unwrap();
}
