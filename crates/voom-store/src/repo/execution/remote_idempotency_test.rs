use serde_json::json;
use time::OffsetDateTime;
use voom_core::{NodeId, WorkerId};

use super::*;

#[test]
fn replay_envelope_rejects_unknown_fields() {
    let ok = json!({"status": "ok", "data": {"outcome": "idle"}});
    let ok_replay = RemoteMutationReplay::Ok {
        data: json!({"outcome": "idle"}),
    };
    assert_eq!(serde_json::to_value(&ok_replay).unwrap(), ok);
    assert!(serde_json::from_value::<RemoteMutationReplay>(ok.clone()).is_ok());
    let mut unknown_ok = ok;
    unknown_ok["unexpected"] = json!(true);
    assert!(serde_json::from_value::<RemoteMutationReplay>(unknown_ok).is_err());

    let error = json!({"status": "error", "code": "CONFLICT", "message": "busy"});
    let error_replay = RemoteMutationReplay::Error {
        code: "CONFLICT".to_owned(),
        message: "busy".to_owned(),
    };
    assert_eq!(serde_json::to_value(&error_replay).unwrap(), error);
    assert!(serde_json::from_value::<RemoteMutationReplay>(error.clone()).is_ok());
    let mut unknown_error = error;
    unknown_error["unexpected"] = json!(true);
    assert!(serde_json::from_value::<RemoteMutationReplay>(unknown_error).is_err());
}

struct Fixture {
    pool: sqlx::SqlitePool,
    repo: SqliteRemoteIdempotencyRepo,
    node_id: NodeId,
    worker_id: WorkerId,
    _tmp: voom_test_support::TempDatabase,
}

async fn fixture() -> Fixture {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap();
    let repo = SqliteRemoteIdempotencyRepo::new(pool.clone().into());

    let node_id = NodeId(
        sqlx::query(
            "INSERT INTO nodes \
             (name, kind, status, registered_at, last_seen_at, heartbeat_ttl_seconds, \
              auth_token_hash, auth_token_hint, metadata) \
             VALUES ('node-1', 'synthetic', 'registered', '1970-01-01T00:00:00Z', \
                     '1970-01-01T00:00:00Z', 60, 'token-hash', 'hint', '{}')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );
    let worker_id = WorkerId(
        sqlx::query(
            "INSERT INTO workers (name, kind, status, node_id, registered_at, last_seen_at) \
             VALUES ('worker-1', 'remote', 'registered', ?, \
                     '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
        )
        .bind(i64::try_from(node_id.0).unwrap())
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );

    Fixture {
        pool,
        repo,
        node_id,
        worker_id,
        _tmp: tmp,
    }
}

#[tokio::test]
async fn same_scope_key_and_hash_replays_stored_response() {
    let fixture = fixture().await;
    let repo = &fixture.repo;
    let node_id = fixture.node_id;
    let worker_id = fixture.worker_id;
    let now = OffsetDateTime::UNIX_EPOCH;

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let first = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: "POST /v1/execution/lease/acquire".to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: "same-key".to_owned(),
                request_hash: "hash-a".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(first, IdempotencyOutcome::Reserved);

    repo.complete_in_tx(
        &mut tx,
        node_id,
        "POST /v1/execution/lease/acquire",
        Some(worker_id),
        "same-key",
        RemoteMutationReplay::Ok {
            data: json!({"lease_id":1}),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let replay = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: "POST /v1/execution/lease/acquire".to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: "same-key".to_owned(),
                request_hash: "hash-a".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        replay,
        IdempotencyOutcome::Replay(RemoteMutationReplay::Ok {
            data: json!({"lease_id":1}),
        })
    );
}

#[tokio::test]
async fn same_scope_key_and_hash_replays_stored_error_response() {
    let fixture = fixture().await;
    let repo = &fixture.repo;
    let node_id = fixture.node_id;
    let worker_id = fixture.worker_id;
    let now = OffsetDateTime::UNIX_EPOCH;

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let first = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: "POST /v1/execution/lease/1/reject".to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: "error-key".to_owned(),
                request_hash: "hash-error".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(first, IdempotencyOutcome::Reserved);

    repo.complete_in_tx(
        &mut tx,
        node_id,
        "POST /v1/execution/lease/1/reject",
        Some(worker_id),
        "error-key",
        RemoteMutationReplay::Error {
            code: "WORKER_REJECTED".to_owned(),
            message: "worker rejected lease completion".to_owned(),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let replay = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: "POST /v1/execution/lease/1/reject".to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: "error-key".to_owned(),
                request_hash: "hash-error".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        replay,
        IdempotencyOutcome::Replay(RemoteMutationReplay::Error {
            code: "WORKER_REJECTED".to_owned(),
            message: "worker rejected lease completion".to_owned(),
        })
    );
}

#[tokio::test]
async fn completed_row_with_malformed_replay_payload_is_database_error() {
    let fixture = fixture().await;
    let repo = &fixture.repo;
    let node_id = fixture.node_id;
    let worker_id = fixture.worker_id;
    let now = OffsetDateTime::UNIX_EPOCH;
    let route_key = "POST /v1/execution/lease/1/malformed";
    let idempotency_key = "malformed-key";

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let first = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: route_key.to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: idempotency_key.to_owned(),
                request_hash: "hash-malformed".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(first, IdempotencyOutcome::Reserved);

    sqlx::query(
        "UPDATE remote_idempotency_keys \
         SET status = 'completed', response_json = ? \
         WHERE node_id = ? AND route_key = ? AND worker_scope_id = ? AND idempotency_key = ?",
    )
    .bind(r#"{"status":"ok"}"#)
    .bind(i64::try_from(node_id.0).unwrap())
    .bind(route_key)
    .bind(i64::try_from(worker_id.0).unwrap())
    .bind(idempotency_key)
    .execute(&mut **tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let err = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: route_key.to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: idempotency_key.to_owned(),
                request_hash: "hash-malformed".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "DB_UNREACHABLE");
    assert!(err.to_string().contains("response_json"));
}

#[tokio::test]
async fn same_scope_key_with_different_hash_is_conflict() {
    let fixture = fixture().await;
    let repo = &fixture.repo;
    let node_id = fixture.node_id;
    let worker_id = fixture.worker_id;
    let now = OffsetDateTime::UNIX_EPOCH;

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    repo.reserve_or_replay_in_tx(
        &mut tx,
        RemoteIdempotencyInput {
            node_id,
            route_key: "POST /v1/execution/lease/1/complete".to_owned(),
            worker_id: Some(worker_id),
            idempotency_key: "complete-key".to_owned(),
            request_hash: "hash-a".to_owned(),
            created_at: now,
        },
    )
    .await
    .unwrap();
    repo.complete_in_tx(
        &mut tx,
        node_id,
        "POST /v1/execution/lease/1/complete",
        Some(worker_id),
        "complete-key",
        RemoteMutationReplay::Ok {
            data: json!({"lease_id":1}),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let err = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: "POST /v1/execution/lease/1/complete".to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: "complete-key".to_owned(),
                request_hash: "hash-b".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "CONFLICT");
    assert!(
        err.to_string()
            .contains("idempotency key reused with different request body")
    );
}

#[tokio::test]
async fn same_scope_key_and_hash_while_in_progress_is_conflict() {
    let fixture = fixture().await;
    let repo = &fixture.repo;
    let node_id = fixture.node_id;
    let worker_id = fixture.worker_id;
    let now = OffsetDateTime::UNIX_EPOCH;

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let first = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: "POST /v1/execution/lease/1/renew".to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: "renew-key".to_owned(),
                request_hash: "hash-a".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(first, IdempotencyOutcome::Reserved);
    tx.commit().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let err = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: "POST /v1/execution/lease/1/renew".to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: "renew-key".to_owned(),
                request_hash: "hash-a".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap_err();

    assert_eq!(err.code(), "CONFLICT");
    assert!(
        err.to_string()
            .contains("idempotency key is already in progress")
    );
}

#[tokio::test]
async fn unscoped_key_uses_zero_scope_and_does_not_collide_with_worker_scope() {
    let fixture = fixture().await;
    let repo = &fixture.repo;
    let node_id = fixture.node_id;
    let worker_id = fixture.worker_id;
    let now = OffsetDateTime::UNIX_EPOCH;
    let route_key = "POST /v1/execution/node-action";
    let idempotency_key = "scope-key";

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let unscoped = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: route_key.to_owned(),
                worker_id: None,
                idempotency_key: idempotency_key.to_owned(),
                request_hash: "node-hash".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(unscoped, IdempotencyOutcome::Reserved);

    let worker_scoped = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: route_key.to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: idempotency_key.to_owned(),
                request_hash: "worker-hash".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(worker_scoped, IdempotencyOutcome::Reserved);
    tx.commit().await.unwrap();

    let rows = sqlx::query(
        "SELECT worker_scope_id, worker_id FROM remote_idempotency_keys \
         WHERE node_id = ? AND route_key = ? AND idempotency_key = ? \
         ORDER BY worker_scope_id",
    )
    .bind(i64::try_from(node_id.0).unwrap())
    .bind(route_key)
    .bind(idempotency_key)
    .fetch_all(&fixture.pool)
    .await
    .unwrap();

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<i64, _>("worker_scope_id"), 0);
    assert!(rows[0].get::<Option<i64>, _>("worker_id").is_none());
    assert_eq!(
        rows[1].get::<i64, _>("worker_scope_id"),
        i64::try_from(worker_id.0).unwrap()
    );
    assert_eq!(
        rows[1].get::<Option<i64>, _>("worker_id"),
        Some(i64::try_from(worker_id.0).unwrap())
    );
}

#[tokio::test]
async fn repoint_completed_replay_overwrites_stored_response() {
    let fixture = fixture().await;
    let repo = &fixture.repo;
    let node_id = fixture.node_id;
    let worker_id = fixture.worker_id;
    let now = OffsetDateTime::UNIX_EPOCH;
    let route = "POST /v1/execution/lease/acquire";

    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    repo.reserve_or_replay_in_tx(
        &mut tx,
        RemoteIdempotencyInput {
            node_id,
            route_key: route.to_owned(),
            worker_id: Some(worker_id),
            idempotency_key: "poison".to_owned(),
            request_hash: "hash-a".to_owned(),
            created_at: now,
        },
    )
    .await
    .unwrap();
    repo.complete_in_tx(
        &mut tx,
        node_id,
        route,
        Some(worker_id),
        "poison",
        RemoteMutationReplay::Ok {
            data: json!({"unreadable": true}),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Repoint the completed row to a terminal Error.
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    repo.repoint_completed_replay_in_tx(
        &mut tx,
        node_id,
        route,
        Some(worker_id),
        "poison",
        RemoteMutationReplay::Error {
            code: "INTERNAL".to_owned(),
            message: "replay result unreadable".to_owned(),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // A subsequent replay returns the terminal Error, not the original Ok.
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let replay = repo
        .reserve_or_replay_in_tx(
            &mut tx,
            RemoteIdempotencyInput {
                node_id,
                route_key: route.to_owned(),
                worker_id: Some(worker_id),
                idempotency_key: "poison".to_owned(),
                request_hash: "hash-a".to_owned(),
                created_at: now,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        replay,
        IdempotencyOutcome::Replay(RemoteMutationReplay::Error {
            code: "INTERNAL".to_owned(),
            message: "replay result unreadable".to_owned(),
        })
    );
}

#[tokio::test]
async fn repoint_completed_replay_rejects_unknown_or_in_progress_key() {
    let fixture = fixture().await;
    let repo = &fixture.repo;
    let node_id = fixture.node_id;
    let worker_id = fixture.worker_id;
    let now = OffsetDateTime::UNIX_EPOCH;
    let route = "POST /v1/execution/lease/acquire";

    // Reserve only (status stays 'in_progress', never completed).
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    repo.reserve_or_replay_in_tx(
        &mut tx,
        RemoteIdempotencyInput {
            node_id,
            route_key: route.to_owned(),
            worker_id: Some(worker_id),
            idempotency_key: "in-progress".to_owned(),
            request_hash: "hash-a".to_owned(),
            created_at: now,
        },
    )
    .await
    .unwrap();

    let err = repo
        .repoint_completed_replay_in_tx(
            &mut tx,
            node_id,
            route,
            Some(worker_id),
            "in-progress",
            RemoteMutationReplay::Error {
                code: "INTERNAL".to_owned(),
                message: "should not apply".to_owned(),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}

#[tokio::test]
async fn lookup_replay_does_not_reserve_and_preserves_exact_response() {
    let f = fixture().await;
    let mut tx = crate::test_support::begin_test_tx(&f.pool).await.unwrap();
    let input = RemoteIdempotencyInput {
        node_id: f.node_id,
        worker_id: Some(f.worker_id),
        route_key: "publication-test".to_owned(),
        idempotency_key: "exact-key".to_owned(),
        request_hash: "exact-hash".to_owned(),
        created_at: OffsetDateTime::UNIX_EPOCH,
    };
    assert_eq!(
        f.repo.lookup_replay_in_tx(&mut tx, &input).await.unwrap(),
        None
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM remote_idempotency_keys")
        .fetch_one(&mut **tx)
        .await
        .unwrap();
    assert_eq!(
        count, 0,
        "waiting publication must not persist an in-progress reservation"
    );
    f.repo
        .reserve_or_replay_in_tx(&mut tx, input.clone())
        .await
        .unwrap();
    assert!(matches!(
        f.repo.lookup_replay_in_tx(&mut tx, &input).await,
        Err(VoomError::Conflict(_))
    ));
    let response = RemoteMutationReplay::Ok {
        data: json!({"published": 7}),
    };
    f.repo
        .complete_in_tx(
            &mut tx,
            input.node_id,
            &input.route_key,
            input.worker_id,
            &input.idempotency_key,
            response.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        f.repo.lookup_replay_in_tx(&mut tx, &input).await.unwrap(),
        Some(response)
    );
    let changed = RemoteIdempotencyInput {
        request_hash: "other".to_owned(),
        ..input
    };
    assert!(matches!(
        f.repo.lookup_replay_in_tx(&mut tx, &changed).await,
        Err(VoomError::Conflict(_))
    ));
}

#[tokio::test]
async fn lookup_replay_decodes_corrupt_response_before_request_conflict() {
    let fixture = fixture().await;
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let mut input = RemoteIdempotencyInput {
        node_id: fixture.node_id,
        worker_id: Some(fixture.worker_id),
        route_key: "publication-corruption".to_owned(),
        idempotency_key: "key".to_owned(),
        request_hash: "original".to_owned(),
        created_at: OffsetDateTime::UNIX_EPOCH,
    };
    fixture
        .repo
        .reserve_or_replay_in_tx(&mut tx, input.clone())
        .await
        .unwrap();
    sqlx::query("UPDATE remote_idempotency_keys SET status = 'completed', response_json = ?")
        .bind(r#"{"status":"ok","data":{},"unknown":true}"#)
        .execute(&mut **tx)
        .await
        .unwrap();
    input.request_hash = "different".to_owned();
    let error = fixture
        .repo
        .lookup_replay_in_tx(&mut tx, &input)
        .await
        .unwrap_err();
    assert!(
        matches!(error, VoomError::Database { .. }),
        "corrupt persisted response must not be reported as a request conflict: {error:?}"
    );
}
