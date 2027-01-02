use voom_core::{
    NodeId, ProviderRelativeLocator, ScanSessionId, ScanSessionStatus, ScanTerminalReason,
    StorageRootId, VoomError,
};

use super::{
    CompleteScanSessionInput, MAX_SCAN_SESSION_OBSERVATIONS, NewScanObservationBatch,
    NewScanSession, ScanObservation, ScanReconciliationQuery, ScanSessionListQuery,
    SqliteScanSessionRepo,
};
use crate::test_support::{
    T0, fresh_initialized_pool_at, seed_test_storage_root, with_check_constraints_disabled,
};

pub(super) async fn fresh_pool() -> (sqlx::SqlitePool, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = fresh_initialized_pool_at(tmp.path()).await.unwrap();
    (pool, tmp)
}

#[tokio::test]
async fn scan_session_capacity_accepts_the_limit_replays_and_rejects_crossing_atomically() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "abababababababababababababababab").await;
    remove_batch_parent_frontier_guard(&pool).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "abababababababababababababababab".parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    sqlx::query(
        "WITH RECURSIVE numbers(value) AS (\
             SELECT 0 UNION ALL SELECT value + 1 FROM numbers WHERE value < 99\
         )\
         INSERT INTO scan_observation_batches (scan_session_id, sequence, previous_sequence, \
             request_hash, observation_count, accepted_at, cumulative_observation_count)\
         SELECT ?, value, CASE WHEN value = 0 THEN NULL ELSE value - 1 END, \
             printf('%064x', value), CASE WHEN value < 99 THEN 1000 ELSE 999 END, \
             '1970-01-01T00:00:00Z', \
             CASE WHEN value < 99 THEN (value + 1) * 1000 ELSE 99999 END \
         FROM numbers ORDER BY value ASC",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .execute(&mut **tx)
    .await
    .unwrap();
    sqlx::query(
        "WITH RECURSIVE numbers(value) AS (\
             SELECT 0 UNION ALL SELECT value + 1 FROM numbers WHERE value < 99998\
         )\
         INSERT INTO scan_observations (scan_session_id, batch_sequence, ordinal, \
             provider_relative_locator, provider_object_identity, size_bytes, modified_at, \
             stability_started_at, stability_confirmed_at)\
         SELECT ?, value / 1000, value % 1000, 'capacity/' || value, 'object-' || value, 1, \
             '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', \
             '1970-01-01T00:00:00Z' FROM numbers ORDER BY value ASC",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .execute(&mut **tx)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 100, batch_count = 100, \
         observation_count = ? WHERE id = ?",
    )
    .bind(i64::try_from(MAX_SCAN_SESSION_OBSERVATIONS - 1).unwrap())
    .bind(i64::try_from(session.id.0).unwrap())
    .execute(&mut **tx)
    .await
    .unwrap();
    let at_limit = batch(session.id, 100, 'a', vec![observation("capacity/last.mkv")]);
    let accepted = repo
        .accepted_batch_in_tx(&mut tx, at_limit.clone())
        .await
        .unwrap();
    assert_eq!(
        accepted.cumulative_observation_count,
        MAX_SCAN_SESSION_OBSERVATIONS
    );
    assert_eq!(
        repo.accepted_batch_in_tx(&mut tx, at_limit).await.unwrap(),
        accepted
    );

    let crossing = batch(
        session.id,
        101,
        'b',
        vec![observation("capacity/private.mkv")],
    );
    let before: (i64, i64, i64, String) = sqlx::query_as(
        "SELECT next_sequence, batch_count, observation_count, progress_deadline_at \
         FROM scan_sessions WHERE id = ?",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .fetch_one(&mut **tx)
    .await
    .unwrap();
    let error = repo
        .accepted_batch_in_tx(&mut tx, crossing)
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Conflict(_)));
    let message = error.to_string();
    assert!(message.contains("maximum 100000"));
    assert!(message.contains("current 100000"));
    assert!(message.contains("incoming 1"));
    let after: (i64, i64, i64, String) = sqlx::query_as(
        "SELECT next_sequence, batch_count, observation_count, progress_deadline_at \
         FROM scan_sessions WHERE id = ?",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .fetch_one(&mut **tx)
    .await
    .unwrap();
    assert_eq!(after, before);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM scan_observation_batches WHERE scan_session_id = ?), \
                (SELECT COUNT(*) FROM scan_observations WHERE scan_session_id = ?)",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .bind(i64::try_from(session.id.0).unwrap())
    .fetch_one(&mut **tx)
    .await
    .unwrap();
    assert_eq!(counts, (101, 100_000));
}

#[tokio::test]
async fn scan_session_capacity_typed_read_rejects_coherent_over_cap_counters() {
    let (pool, _tmp) = fresh_pool().await;
    let id = insert_requested_session(&pool).await;
    with_check_constraints_disabled(&pool, move |connection| {
        Box::pin(async move {
            sqlx::query(
                "UPDATE scan_sessions SET next_sequence = 101, batch_count = 101, \
                 observation_count = 100001 WHERE id = ?",
            )
            .bind(id)
            .execute(connection)
            .await
        })
    })
    .await
    .unwrap();
    let error = SqliteScanSessionRepo::new(pool.into())
        .get(ScanSessionId(u64::try_from(id).unwrap()))
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    assert!(
        error
            .to_string()
            .contains("observation_count 100001 exceeds maximum 100000")
    );
}

pub(super) async fn insert_requested_session(pool: &sqlx::SqlitePool) -> i64 {
    sqlx::query(
        "INSERT INTO scan_sessions (\
             storage_root_id, root_epoch, owner_node_id, status, idle_timeout_seconds, \
             progress_deadline_at, requested_at\
         ) VALUES (9000001, 1, 9000001, 'requested', 300, \
                   '1970-01-01T00:05:00Z', '1970-01-01T00:00:00Z')",
    )
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

#[tokio::test]
async fn scan_session_row_decoder_preserves_typed_ids_and_rejects_corruption() {
    let (pool, _tmp) = fresh_pool().await;
    let id = insert_requested_session(&pool).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let decoded = repo
        .get(ScanSessionId(u64::try_from(id).unwrap()))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(decoded.id.0, u64::try_from(id).unwrap());
    assert_eq!(decoded.storage_root_id.0, 9_000_001);
    assert_eq!(decoded.owner_node_id.0, 9_000_001);
    assert_eq!(decoded.next_sequence, 0);

    with_check_constraints_disabled(&pool, |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE scan_sessions SET next_sequence = -1 WHERE id = ?")
                .bind(id)
                .execute(connection)
                .await
        })
    })
    .await
    .unwrap();
    let error = repo
        .get(ScanSessionId(u64::try_from(id).unwrap()))
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
}

#[tokio::test]
async fn scan_session_row_decoder_rejects_isolated_persisted_corruption() {
    let (pool, _tmp) = fresh_pool().await;
    for (name, sql) in [
        (
            "negative sequence",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'requested' AS status, -1 AS next_sequence, 0 AS batch_count, \
             0 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             NULL AS terminal_at, NULL AS terminal_reason, 0 AS retired_location_count",
        ),
        (
            "unknown status",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'unknown' AS status, 0 AS next_sequence, 0 AS batch_count, \
             0 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             NULL AS terminal_at, NULL AS terminal_reason, 0 AS retired_location_count",
        ),
        (
            "invalid requested timestamp",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'requested' AS status, 0 AS next_sequence, 0 AS batch_count, \
             0 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, 'not-a-time' AS requested_at, NULL AS started_at, \
             NULL AS terminal_at, NULL AS terminal_reason, 0 AS retired_location_count",
        ),
        (
            "blank terminal reason",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'failed' AS status, 0 AS next_sequence, 0 AS batch_count, \
             0 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             '1970-01-01T00:01:00Z' AS terminal_at, '   ' AS terminal_reason, 0 AS retired_location_count",
        ),
        (
            "invalid terminal timestamp",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'failed' AS status, 0 AS next_sequence, 0 AS batch_count, \
             0 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             'not-a-time' AS terminal_at, 'operator failed' AS terminal_reason, 0 AS retired_location_count",
        ),
        (
            "invalid terminal lifecycle shape",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'failed' AS status, 0 AS next_sequence, 0 AS batch_count, \
             0 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             NULL AS terminal_at, 'operator failed' AS terminal_reason, 0 AS retired_location_count",
        ),
        (
            "retired locations on non-succeeded session",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'requested' AS status, 0 AS next_sequence, 0 AS batch_count, \
             0 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             NULL AS terminal_at, NULL AS terminal_reason, 1 AS retired_location_count",
        ),
        (
            "batch count differs from next sequence",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'requested' AS status, 1 AS next_sequence, 0 AS batch_count, \
             0 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             NULL AS terminal_at, NULL AS terminal_reason, 0 AS retired_location_count",
        ),
        (
            "fewer observations than non-empty batches",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'requested' AS status, 2 AS next_sequence, 2 AS batch_count, \
             1 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             NULL AS terminal_at, NULL AS terminal_reason, 0 AS retired_location_count",
        ),
        (
            "more observations than bounded batches can contain",
            "SELECT 1 AS id, 9000001 AS storage_root_id, 1 AS root_epoch, 9000001 AS owner_node_id, \
             NULL AS owner_incarnation_id, 'requested' AS status, 1 AS next_sequence, 1 AS batch_count, \
             1001 AS observation_count, 300 AS idle_timeout_seconds, '1970-01-01T00:05:00Z' AS progress_deadline_at, \
             NULL AS location_high_watermark_id, '1970-01-01T00:00:00Z' AS requested_at, NULL AS started_at, \
             NULL AS terminal_at, NULL AS terminal_reason, 0 AS retired_location_count",
        ),
    ] {
        let row = sqlx::query(sql).fetch_one(&pool).await.unwrap();
        let error = super::row_to_scan_session(&row).unwrap_err();
        assert!(
            matches!(error, VoomError::Database { .. }),
            "{name}: {error:?}"
        );
    }
}

struct ObservationFixture<'a> {
    locator: &'a str,
    object_identity: &'a str,
    size_bytes: i64,
    modified_at: &'a str,
    stability_started_at: &'a str,
    stability_confirmed_at: &'a str,
}

const VALID_OBSERVATION: ObservationFixture<'static> = ObservationFixture {
    locator: "valid/locator",
    object_identity: "object",
    size_bytes: 1,
    modified_at: "1970-01-01T00:00:00Z",
    stability_started_at: "1970-01-01T00:00:00Z",
    stability_confirmed_at: "1970-01-01T00:00:00Z",
};

async fn observation_row(
    pool: &sqlx::SqlitePool,
    fixture: &ObservationFixture<'_>,
) -> sqlx::sqlite::SqliteRow {
    sqlx::query(
        "SELECT ? AS provider_relative_locator, ? AS provider_object_identity, ? AS size_bytes, \
         ? AS modified_at, ? AS stability_started_at, ? AS stability_confirmed_at",
    )
    .bind(fixture.locator)
    .bind(fixture.object_identity)
    .bind(fixture.size_bytes)
    .bind(fixture.modified_at)
    .bind(fixture.stability_started_at)
    .bind(fixture.stability_confirmed_at)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn assert_observation_decoder_rejects(
    pool: &sqlx::SqlitePool,
    fixture: ObservationFixture<'_>,
    name: &str,
) {
    let row = observation_row(pool, &fixture).await;
    let error = super::decode_observation_row(&row).unwrap_err();
    assert!(
        matches!(error, VoomError::Database { .. }),
        "{name}: {error:?}"
    );
}

#[tokio::test]
async fn scan_observation_row_decoder_rejects_locator_identity_and_size_corruption() {
    let (pool, _tmp) = fresh_pool().await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            locator: "bad//locator",
            ..VALID_OBSERVATION
        },
        "invalid locator",
    )
    .await;
    let oversize_object_identity = "o".repeat(4_097);
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            object_identity: &oversize_object_identity,
            ..VALID_OBSERVATION
        },
        "oversize object identity",
    )
    .await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            locator: "single\\backslash",
            ..VALID_OBSERVATION
        },
        "backslash locator",
    )
    .await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            object_identity: "",
            ..VALID_OBSERVATION
        },
        "empty object identity",
    )
    .await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            object_identity: "object\0identity",
            ..VALID_OBSERVATION
        },
        "NUL object identity",
    )
    .await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            size_bytes: -1,
            ..VALID_OBSERVATION
        },
        "negative size",
    )
    .await;
}

#[tokio::test]
async fn scan_observation_row_decoder_rejects_timestamp_and_combined_corruption() {
    let (pool, _tmp) = fresh_pool().await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            modified_at: "not-a-time",
            ..VALID_OBSERVATION
        },
        "invalid modified timestamp",
    )
    .await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            stability_started_at: "not-a-time",
            ..VALID_OBSERVATION
        },
        "invalid stability start timestamp",
    )
    .await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            stability_confirmed_at: "not-a-time",
            ..VALID_OBSERVATION
        },
        "invalid stability confirmation timestamp",
    )
    .await;
    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            stability_started_at: "1970-01-01T00:01:00Z",
            ..VALID_OBSERVATION
        },
        "reversed stability timestamps",
    )
    .await;

    assert_observation_decoder_rejects(
        &pool,
        ObservationFixture {
            locator: "bad//locator",
            object_identity: "",
            size_bytes: -1,
            modified_at: "not-a-time",
            stability_started_at: "not-a-time",
            stability_confirmed_at: "not-a-time",
        },
        "combined corruption",
    )
    .await;
}

fn new_session(storage_root_id: StorageRootId) -> NewScanSession {
    NewScanSession {
        storage_root_id,
        root_epoch: 1,
        owner_node_id: NodeId(9_000_001),
        idle_timeout_seconds: 300,
        progress_deadline_at: T0 + time::Duration::minutes(5),
        requested_at: T0,
    }
}

async fn seed_incarnation(pool: &sqlx::SqlitePool, incarnation: &str) {
    sqlx::query(
        "INSERT OR IGNORE INTO node_incarnations \
         (incarnation_id, node_id, status, started_at, last_seen_at) \
         VALUES (?, 9000001, 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .bind(incarnation)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_other_node_incarnation(pool: &sqlx::SqlitePool, incarnation: &str) {
    seed_scan_owner(pool, NodeId(9_000_002), incarnation).await;
}

async fn seed_scan_owner(pool: &sqlx::SqlitePool, owner: NodeId, incarnation: &str) {
    let owner = i64::try_from(owner.0).unwrap();
    sqlx::query(
        "INSERT INTO nodes (id, name, kind, status, registered_at, last_seen_at, retired_at, \
         heartbeat_ttl_seconds, auth_token_hash, auth_token_hint, metadata, epoch) \
         VALUES (?, 'other-scan-owner', 'local', 'active', '1970-01-01T00:00:00Z', \
         '1970-01-01T00:00:00Z', NULL, 60, 'other-hash', 'other-hint', '{}', 0)",
    )
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_incarnations \
         (incarnation_id, node_id, status, started_at, last_seen_at) \
         VALUES (?, ?, 'active', '1970-01-01T00:00:00Z', \
         '1970-01-01T00:00:00Z')",
    )
    .bind(incarnation)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
}

async fn corrupt_session_owner_incarnation(
    pool: &sqlx::SqlitePool,
    session: ScanSessionId,
    incarnation: &str,
) {
    let mut connection = pool.acquire().await.unwrap();
    connection.close_on_drop();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("UPDATE scan_sessions SET owner_incarnation_id = ? WHERE id = ?")
        .bind(incarnation)
        .bind(i64::try_from(session.0).unwrap())
        .execute(&mut *connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
}

async fn remove_batch_update_guard(pool: &sqlx::SqlitePool) {
    sqlx::query("DROP TRIGGER scan_observation_batches_no_update")
        .execute(pool)
        .await
        .unwrap();
}

async fn remove_batch_delete_guard(pool: &sqlx::SqlitePool) {
    sqlx::query("DROP TRIGGER scan_observation_batches_no_delete")
        .execute(pool)
        .await
        .unwrap();
}

async fn remove_batch_parent_frontier_guard(pool: &sqlx::SqlitePool) {
    sqlx::query("DROP TRIGGER IF EXISTS scan_observation_batches_validate_parent_frontier")
        .execute(pool)
        .await
        .unwrap();
}

async fn seed_second_root(pool: &sqlx::SqlitePool) -> StorageRootId {
    sqlx::query(
        "INSERT INTO libraries (id, slug, display_name, media_kind, description, enabled, created_at, updated_at) \
         VALUES (9000002, 'repository-test-root-two', 'Repository Test Root Two', 'unknown', NULL, 1, \
         '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO library_roots (id, library_id, owner_node_id, provider_kind, provider_locator, display_locator, \
         state, root_epoch, activation_identity, include_globs, exclude_globs, extension_allowlist, scan_mode, \
         symlink_policy, hidden_file_policy, max_depth, stability_seconds, debounce_seconds, default_output_root_id, \
         default_staging_root_id, default_backup_root_id, enabled, created_at, updated_at) \
         VALUES (9000002, 9000002, 9000001, 'local_filesystem', '/two', '/two', 'active', 1, 'root-two', \
         '[]', '[]', '[]', 'manual_recursive', 'reject', 'ignore', NULL, 0, 0, NULL, NULL, NULL, 1, \
         '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .execute(pool)
    .await
    .unwrap();
    StorageRootId(9_000_002)
}

async fn seed_rooted_location(
    pool: &sqlx::SqlitePool,
    storage_root_id: StorageRootId,
    locator: &str,
) -> i64 {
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
    .bind(format!("scan-session-{locator}"))
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO file_locations (file_version_id, address_state, storage_root_id, \
         provider_relative_locator, legacy_kind, legacy_locator, proof_kind, proof_value, \
         observed_at, retired_at, epoch) VALUES (?, 'rooted', ?, ?, NULL, NULL, NULL, NULL, \
         '1970-01-01T00:00:00Z', NULL, 0)",
    )
    .bind(version_id)
    .bind(i64::try_from(storage_root_id.0).unwrap())
    .bind(locator)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

async fn seed_succeeded_session(
    pool: &sqlx::SqlitePool,
    storage_root_id: StorageRootId,
    high_watermark_id: Option<i64>,
    retired_location_count: u64,
    terminal_at: &str,
) -> ScanSessionId {
    seed_incarnation(pool, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").await;
    let id = sqlx::query(
        "INSERT INTO scan_sessions (storage_root_id, root_epoch, owner_node_id, \
         owner_incarnation_id, status, idle_timeout_seconds, progress_deadline_at, \
         location_high_watermark_id, requested_at, started_at, terminal_at, \
         retired_location_count) VALUES (?, 1, 9000001, ?, 'succeeded', 300, \
         '1970-01-01T00:05:00Z', ?, '1970-01-01T00:00:00Z', \
         '1970-01-01T00:01:00Z', ?, ?)",
    )
    .bind(i64::try_from(storage_root_id.0).unwrap())
    .bind("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    .bind(high_watermark_id)
    .bind(terminal_at)
    .bind(i64::try_from(retired_location_count).unwrap())
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    ScanSessionId(u64::try_from(id).unwrap())
}

async fn attribute_location(
    pool: &sqlx::SqlitePool,
    location_id: i64,
    session_id: ScanSessionId,
    retired_at: &str,
) {
    sqlx::query(
        "UPDATE file_locations SET retired_at = ?, retired_by_scan_session_id = ?, epoch = 1 \
         WHERE id = ?",
    )
    .bind(retired_at)
    .bind(i64::try_from(session_id.0).unwrap())
    .bind(location_id)
    .execute(pool)
    .await
    .unwrap();
}

fn observation(locator: &str) -> ScanObservation {
    ScanObservation {
        provider_relative_locator: ProviderRelativeLocator::new(locator.to_owned()).unwrap(),
        provider_object_identity: format!("identity-{locator}"),
        size_bytes: 1,
        modified_at: T0,
        stability_started_at: T0,
        stability_confirmed_at: T0,
        evidence: None,
    }
}

fn batch(
    session_id: ScanSessionId,
    sequence: u64,
    request_hash: char,
    observations: Vec<ScanObservation>,
) -> NewScanObservationBatch {
    NewScanObservationBatch {
        scan_session_id: session_id,
        sequence,
        request_hash: request_hash.to_string().repeat(64),
        observations,
        accepted_at: T0,
        next_progress_deadline_at: T0 + time::Duration::minutes(5),
    }
}

#[tokio::test]
async fn request_snapshots_root_and_start_binds_incarnation_and_high_watermark() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_root = seed_second_root(&pool).await;
    let expected_high_watermark = seed_rooted_location(&pool, root, "live.mkv").await;
    let retired = seed_rooted_location(&pool, root, "retired.mkv").await;
    sqlx::query("UPDATE file_locations SET retired_at = ? WHERE id = ?")
        .bind("1970-01-01T00:01:00Z")
        .bind(retired)
        .execute(&pool)
        .await
        .unwrap();
    seed_rooted_location(&pool, other_root, "other.mkv").await;
    seed_incarnation(&pool, "11111111111111111111111111111111").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let requested = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    assert_eq!(requested.storage_root_id, root);
    assert_eq!(requested.root_epoch, 1);
    assert_eq!(requested.status, ScanSessionStatus::Requested);
    assert_eq!(requested.owner_incarnation_id, None);

    let incarnation = "11111111111111111111111111111111".parse().unwrap();
    let started = repo
        .start_in_tx(
            &mut tx,
            requested.id,
            incarnation,
            T0 + time::Duration::minutes(10),
            T0 + time::Duration::minutes(5),
        )
        .await
        .unwrap();
    assert_eq!(started.status, ScanSessionStatus::Running);
    assert_eq!(started.owner_incarnation_id, Some(incarnation));
    assert_eq!(
        started.location_high_watermark_id,
        Some(voom_core::FileLocationId(
            u64::try_from(expected_high_watermark).unwrap()
        ))
    );
    assert_eq!(
        started.progress_deadline_at,
        T0 + time::Duration::minutes(10)
    );

    let duplicate_start = repo
        .start_in_tx(
            &mut tx,
            requested.id,
            incarnation,
            T0 + time::Duration::minutes(10),
            T0 + time::Duration::minutes(5),
        )
        .await
        .unwrap_err();
    assert!(matches!(duplicate_start, VoomError::Conflict(_)));
}

#[tokio::test]
async fn request_rejects_timeout_bounds_before_inserting() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    for timeout in [0, 86_401] {
        let error = repo
            .insert_requested_in_tx(
                &mut tx,
                NewScanSession {
                    idle_timeout_seconds: timeout,
                    ..new_session(root)
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(error, VoomError::Config(_)));
    }
    let accepted = repo
        .insert_requested_in_tx(
            &mut tx,
            NewScanSession {
                idle_timeout_seconds: 86_400,
                ..new_session(root)
            },
        )
        .await
        .unwrap();
    assert_eq!(accepted.idle_timeout_seconds, 86_400);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_sessions")
        .fetch_one(&mut **tx)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn concurrent_requests_have_one_same_root_winner_and_independent_roots_both_win() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_root = seed_second_root(&pool).await;
    let request = |storage_root_id| {
        let pool = pool.clone();
        async move {
            let repo = SqliteScanSessionRepo::new(pool.clone().into());
            // It reads before it writes, so its callers begin with the write lock.
            let mut tx = crate::tx::begin_read_then_write(&pool.into(), "test")
                .await
                .unwrap();
            let result = repo
                .insert_requested_in_tx(&mut tx, new_session(storage_root_id))
                .await;
            match result {
                Ok(session) => {
                    tx.commit().await.unwrap();
                    Ok(session)
                }
                Err(error) => {
                    tx.rollback().await.unwrap();
                    Err(error)
                }
            }
        }
    };
    let (left, right) = tokio::join!(request(root), request(root));
    assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let active = repo
        .active_for_root_in_tx(&mut tx, root)
        .await
        .unwrap()
        .unwrap();
    repo.terminalize_in_tx(
        &mut tx,
        active.id,
        ScanSessionStatus::Cancelled,
        voom_core::ScanTerminalReason::new("test reset").unwrap(),
        T0,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (left, right) = tokio::join!(request(other_root), request(root));
    assert!(left.is_ok());
    assert!(right.is_ok());
}

#[tokio::test]
async fn stale_expiry_is_set_based_at_the_exact_deadline_and_returns_post_transition_rows() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_root = seed_second_root(&pool).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let requested = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    let earlier = repo
        .insert_requested_in_tx(
            &mut tx,
            NewScanSession {
                progress_deadline_at: T0 + time::Duration::minutes(4),
                ..new_session(other_root)
            },
        )
        .await
        .unwrap();

    let expired = repo
        .stale_expired_in_tx(&mut tx, T0 + time::Duration::minutes(5))
        .await
        .unwrap();
    assert_eq!(expired.len(), 2);
    assert_eq!(expired[0].id, requested.id);
    assert_eq!(expired[1].id, earlier.id);
    assert!(
        expired
            .iter()
            .all(|session| session.status == ScanSessionStatus::Stale)
    );
    assert_eq!(
        expired[0].terminal_at,
        Some(T0 + time::Duration::minutes(5))
    );
}

#[tokio::test]
async fn stale_expiry_compares_valid_non_utc_deadlines_chronologically() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_root = seed_second_root(&pool).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let requested = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    sqlx::query("UPDATE scan_sessions SET progress_deadline_at = ? WHERE id = ?")
        .bind("1970-01-01T01:00:00+01:00")
        .bind(i64::try_from(requested.id.0).unwrap())
        .execute(&mut **tx)
        .await
        .unwrap();

    // A later holder on a different root cannot block valid expiry.
    repo.insert_requested_in_tx(&mut tx, new_session(other_root))
        .await
        .unwrap();
    let expired = repo.stale_expired_in_tx(&mut tx, T0).await.unwrap();

    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].id, requested.id);
    assert_eq!(expired[0].status, ScanSessionStatus::Stale);
}

async fn assert_malformed_deadline_rejects_without_partial_staleness(deadline: &str) {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_root = seed_second_root(&pool).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let valid = repo
        .insert_requested_in_tx(
            &mut tx,
            NewScanSession {
                progress_deadline_at: T0,
                ..new_session(root)
            },
        )
        .await
        .unwrap();
    let malformed = repo
        .insert_requested_in_tx(&mut tx, new_session(other_root))
        .await
        .unwrap();
    sqlx::query("UPDATE scan_sessions SET progress_deadline_at = ? WHERE id = ?")
        .bind(deadline)
        .bind(i64::try_from(malformed.id.0).unwrap())
        .execute(&mut **tx)
        .await
        .unwrap();

    let error = repo.stale_expired_in_tx(&mut tx, T0).await.unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    tx.commit().await.unwrap();

    for id in [valid.id, malformed.id] {
        let status: String = sqlx::query_scalar("SELECT status FROM scan_sessions WHERE id = ?")
            .bind(i64::try_from(id.0).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "requested");
    }
}

#[tokio::test]
async fn stale_expiry_decodes_every_active_deadline_before_any_mutation() {
    for deadline in ["0000-not-a-time", "zzzz-not-a-time"] {
        assert_malformed_deadline_rejects_without_partial_staleness(deadline).await;
    }
}

#[tokio::test]
async fn stale_running_for_incarnation_returns_checked_rows_in_id_order() {
    let (pool, _tmp) = fresh_pool().await;
    let first_root = seed_test_storage_root(&pool).await.unwrap();
    let second_root = seed_second_root(&pool).await;
    let incarnation = "22222222222222222222222222222222";
    seed_incarnation(&pool, incarnation).await;
    let incarnation = incarnation.parse().unwrap();
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let first = repo
        .insert_requested_in_tx(&mut tx, new_session(first_root))
        .await
        .unwrap();
    let second = repo
        .insert_requested_in_tx(&mut tx, new_session(second_root))
        .await
        .unwrap();
    for session in [&first, &second] {
        repo.start_in_tx(
            &mut tx,
            session.id,
            incarnation,
            T0 + time::Duration::minutes(10),
            T0,
        )
        .await
        .unwrap();
    }

    let stale = repo
        .stale_running_for_incarnation_in_tx(
            &mut tx,
            incarnation,
            ScanTerminalReason::new("owner incarnation ended").unwrap(),
            T0 + time::Duration::minutes(1),
        )
        .await
        .unwrap();

    assert_eq!(
        stale.iter().map(|session| session.id).collect::<Vec<_>>(),
        vec![first.id, second.id]
    );
    assert!(stale.iter().all(|session| {
        session.status == ScanSessionStatus::Stale
            && session.owner_incarnation_id == Some(incarnation)
    }));
}

#[tokio::test]
async fn stale_running_for_incarnation_decodes_all_running_rows_before_mutation() {
    let (pool, _tmp) = fresh_pool().await;
    let first_root = seed_test_storage_root(&pool).await.unwrap();
    let second_root = seed_second_root(&pool).await;
    let target = "22222222222222222222222222222222";
    seed_incarnation(&pool, target).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let target_session = repo
        .insert_requested_in_tx(&mut tx, new_session(first_root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        target_session.id,
        target.parse().unwrap(),
        T0 + time::Duration::minutes(10),
        T0,
    )
    .await
    .unwrap();
    let corrupt_session = repo
        .insert_requested_in_tx(&mut tx, new_session(second_root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        corrupt_session.id,
        target.parse().unwrap(),
        T0 + time::Duration::minutes(10),
        T0,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    with_check_constraints_disabled(&pool, |connection| {
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO node_incarnations \
                 (incarnation_id, node_id, status, started_at, last_seen_at, ended_at, end_reason) \
                 VALUES ('not-an-incarnation', 9000001, 'superseded', \
                         '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', \
                         '1970-01-01T00:00:00Z', 'superseded')",
            )
            .execute(&mut *connection)
            .await?;
            sqlx::query("UPDATE scan_sessions SET owner_incarnation_id = ? WHERE id = ?")
                .bind("not-an-incarnation")
                .bind(i64::try_from(corrupt_session.id.0).unwrap())
                .execute(connection)
                .await
        })
    })
    .await
    .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let error = repo
        .stale_running_for_incarnation_in_tx(
            &mut tx,
            target.parse().unwrap(),
            ScanTerminalReason::new("owner incarnation ended").unwrap(),
            T0 + time::Duration::minutes(1),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert_eq!(
        repo.get_in_tx(&mut tx, target_session.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ScanSessionStatus::Running
    );
}

#[tokio::test]
async fn mutation_and_recovery_reads_reject_cross_node_incarnation_before_updates() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let owner_incarnation = "12121212121212121212121212121212";
    let other_incarnation = "34343434343434343434343434343434";
    seed_incarnation(&pool, owner_incarnation).await;
    seed_other_node_incarnation(&pool, other_incarnation).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        owner_incarnation.parse().unwrap(),
        T0,
        T0,
    )
    .await
    .unwrap();
    let accepted = batch(session.id, 0, 'a', vec![observation("cross-node.mkv")]);
    repo.accepted_batch_in_tx(&mut tx, accepted.clone())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    corrupt_session_owner_incarnation(&pool, session.id, other_incarnation).await;

    for incarnation_scope in [false, true] {
        let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
        let error = if incarnation_scope {
            repo.stale_running_for_incarnation_in_tx(
                &mut tx,
                other_incarnation.parse().unwrap(),
                voom_core::ScanTerminalReason::new("cross-node recovery").unwrap(),
                T0,
            )
            .await
            .unwrap_err()
        } else {
            repo.stale_expired_in_tx(&mut tx, T0 + time::Duration::minutes(5))
                .await
                .unwrap_err()
        };
        assert!(matches!(error, VoomError::Database { .. }));
        tx.rollback().await.unwrap();
    }

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo
        .accepted_batch_in_tx(&mut tx, accepted)
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    tx.rollback().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo
        .terminalize_in_tx(
            &mut tx,
            session.id,
            ScanSessionStatus::Stale,
            voom_core::ScanTerminalReason::new("cross-node corruption").unwrap(),
            T0,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    tx.rollback().await.unwrap();

    let state: (String, i64, i64) = sqlx::query_as(
        "SELECT status, next_sequence, observation_count FROM scan_sessions WHERE id = ?",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, ("running".to_owned(), 1, 1));
}

#[tokio::test]
async fn start_read_rejects_cross_node_incarnation_with_foreign_keys_disabled() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_incarnation = "45454545454545454545454545454545";
    seed_other_node_incarnation(&pool, other_incarnation).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut connection = pool.acquire().await.unwrap();
    connection.close_on_drop();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx_on(&mut connection)
        .await
        .unwrap();
    let error = repo
        .start_in_tx(
            &mut tx,
            session.id,
            other_incarnation.parse().unwrap(),
            T0 + time::Duration::minutes(5),
            T0,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    tx.rollback().await.unwrap();
    connection.close().await.unwrap();

    let stored = repo.get(session.id).await.unwrap().unwrap();
    assert_eq!(stored.status, ScanSessionStatus::Requested);
    assert_eq!(stored.owner_incarnation_id, None);
}

#[tokio::test]
async fn batch_acceptance_replays_the_same_session_sequence_and_rejects_conflicts_without_rows() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "22222222222222222222222222222222").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    let incarnation = "22222222222222222222222222222222".parse().unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        incarnation,
        T0 + time::Duration::minutes(10),
        T0 + time::Duration::minutes(5),
    )
    .await
    .unwrap();

    let batch = NewScanObservationBatch {
        scan_session_id: session.id,
        sequence: 0,
        request_hash: "a".repeat(64),
        observations: vec![ScanObservation {
            provider_relative_locator: ProviderRelativeLocator::new("one.mkv".to_owned()).unwrap(),
            provider_object_identity: "opaque-id".to_owned(),
            size_bytes: 1,
            modified_at: T0,
            stability_started_at: T0,
            stability_confirmed_at: T0,
            evidence: None,
        }],
        accepted_at: T0 + time::Duration::minutes(5),
        next_progress_deadline_at: T0 + time::Duration::minutes(10),
    };
    let accepted = repo
        .accepted_batch_in_tx(&mut tx, batch.clone())
        .await
        .unwrap();
    let replay = repo
        .accepted_batch_in_tx(&mut tx, batch.clone())
        .await
        .unwrap();
    assert_eq!(accepted, replay);
    let gap = repo
        .accepted_batch_in_tx(
            &mut tx,
            NewScanObservationBatch {
                sequence: 2,
                request_hash: "f".repeat(64),
                ..batch.clone()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(gap, VoomError::Conflict(_)));
    let thousand = (0_u64..1_000)
        .map(|ordinal| ScanObservation {
            provider_relative_locator: ProviderRelativeLocator::new(format!("many/{ordinal}.mkv"))
                .unwrap(),
            provider_object_identity: format!("identity-{ordinal}"),
            size_bytes: ordinal,
            modified_at: T0,
            stability_started_at: T0,
            stability_confirmed_at: T0,
            evidence: None,
        })
        .collect();
    let outcome = repo
        .accepted_batch_in_tx(
            &mut tx,
            NewScanObservationBatch {
                sequence: 1,
                request_hash: "f".repeat(64),
                observations: thousand,
                ..batch.clone()
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.accepted_observation_count, 1_000);
    let conflict = repo
        .accepted_batch_in_tx(
            &mut tx,
            NewScanObservationBatch {
                request_hash: "b".repeat(64),
                ..batch
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(conflict, VoomError::Conflict(_)));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_observations")
        .fetch_one(&mut **tx)
        .await
        .unwrap();
    assert_eq!(count, 1_001);
}

#[tokio::test]
async fn batch_locator_conflict_leaves_no_partial_ledger_row_when_the_caller_commits() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "33333333333333333333333333333333").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "33333333333333333333333333333333".parse().unwrap(),
        T0 + time::Duration::minutes(10),
        T0,
    )
    .await
    .unwrap();
    let first = NewScanObservationBatch {
        scan_session_id: session.id,
        sequence: 0,
        request_hash: "c".repeat(64),
        observations: vec![ScanObservation {
            provider_relative_locator: ProviderRelativeLocator::new("same.mkv".to_owned()).unwrap(),
            provider_object_identity: "first-identity".to_owned(),
            size_bytes: 1,
            modified_at: T0,
            stability_started_at: T0,
            stability_confirmed_at: T0,
            evidence: None,
        }],
        accepted_at: T0,
        next_progress_deadline_at: T0 + time::Duration::minutes(5),
    };
    repo.accepted_batch_in_tx(&mut tx, first).await.unwrap();
    let duplicate = NewScanObservationBatch {
        sequence: 1,
        request_hash: "d".repeat(64),
        observations: vec![ScanObservation {
            provider_relative_locator: ProviderRelativeLocator::new("same.mkv".to_owned()).unwrap(),
            provider_object_identity: "second-identity".to_owned(),
            size_bytes: 2,
            modified_at: T0,
            stability_started_at: T0,
            stability_confirmed_at: T0,
            evidence: None,
        }],
        accepted_at: T0,
        next_progress_deadline_at: T0 + time::Duration::minutes(5),
        scan_session_id: session.id,
    };
    let error = repo
        .accepted_batch_in_tx(&mut tx, duplicate)
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Conflict(_)));
    assert_eq!(
        error.to_string(),
        format!(
            "conflict: scan session {} already contains provider-relative locator same.mkv",
            session.id
        )
    );
    tx.commit().await.unwrap();
    assert_session_unchanged_after_rejection(&pool, session.id, 1, 1).await;
}

async fn assert_session_unchanged_after_rejection(
    pool: &sqlx::SqlitePool,
    session_id: ScanSessionId,
    expected_batches: i64,
    expected_observations: i64,
) {
    let id = i64::try_from(session_id.0).unwrap();
    let (next_sequence, batch_count, observation_count): (i64, i64, i64) = sqlx::query_as(
        "SELECT next_sequence, batch_count, observation_count FROM scan_sessions WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        (next_sequence, batch_count, observation_count),
        (expected_batches, expected_batches, expected_observations)
    );
    let ledger_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_observation_batches")
        .fetch_one(pool)
        .await
        .unwrap();
    let observation_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_observations")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(ledger_rows, expected_batches);
    assert_eq!(observation_rows, expected_observations);
}

#[tokio::test]
async fn existing_locator_conflict_rolls_back_earlier_rows_of_the_same_batch() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "33333333333333333333333333333333").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "33333333333333333333333333333333".parse().unwrap(),
        T0 + time::Duration::minutes(10),
        T0,
    )
    .await
    .unwrap();
    repo.accepted_batch_in_tx(
        &mut tx,
        batch(session.id, 0, 'a', vec![observation("dup.mkv")]),
    )
    .await
    .unwrap();
    let error = repo
        .accepted_batch_in_tx(
            &mut tx,
            batch(
                session.id,
                1,
                'b',
                vec![observation("fresh.mkv"), observation("dup.mkv")],
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "conflict: scan session {} already contains provider-relative locator dup.mkv",
            session.id
        )
    );
    tx.commit().await.unwrap();
    assert_session_unchanged_after_rejection(&pool, session.id, 1, 1).await;
}

#[tokio::test]
async fn batch_rejections_and_cross_session_hash_reuse_preserve_each_sessions_counts() {
    let (pool, _tmp) = fresh_pool().await;
    let first_root = seed_test_storage_root(&pool).await.unwrap();
    let second_root = seed_second_root(&pool).await;
    seed_incarnation(&pool, "44444444444444444444444444444444").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let first = repo
        .insert_requested_in_tx(&mut tx, new_session(first_root))
        .await
        .unwrap();
    let second = repo
        .insert_requested_in_tx(&mut tx, new_session(second_root))
        .await
        .unwrap();
    let incarnation = "44444444444444444444444444444444".parse().unwrap();
    for session in [first.id, second.id] {
        repo.start_in_tx(
            &mut tx,
            session,
            incarnation,
            T0 + time::Duration::minutes(5),
            T0,
        )
        .await
        .unwrap();
    }

    let first_outcome = repo
        .accepted_batch_in_tx(
            &mut tx,
            batch(first.id, 0, 'a', vec![observation("same.mkv")]),
        )
        .await
        .unwrap();
    let second_outcome = repo
        .accepted_batch_in_tx(
            &mut tx,
            batch(second.id, 0, 'a', vec![observation("same.mkv")]),
        )
        .await
        .unwrap();
    assert_eq!(first_outcome.scan_session_id, first.id);
    assert_eq!(second_outcome.scan_session_id, second.id);

    let within_body = batch(
        first.id,
        1,
        'b',
        vec![observation("duplicate.mkv"), observation("duplicate.mkv")],
    );
    let error = repo
        .accepted_batch_in_tx(&mut tx, within_body)
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Conflict(_)));
    assert!(error.to_string().contains("duplicate.mkv"));
    let across_bodies = batch(first.id, 1, 'c', vec![observation("same.mkv")]);
    assert!(matches!(
        repo.accepted_batch_in_tx(&mut tx, across_bodies)
            .await
            .unwrap_err(),
        VoomError::Conflict(_)
    ));
    tx.commit().await.unwrap();
    let first_id = i64::try_from(first.id.0).unwrap();
    with_check_constraints_disabled(&pool, move |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE scan_sessions SET next_sequence = 2 WHERE id = ?")
                .bind(first_id)
                .execute(connection)
                .await
        })
    })
    .await
    .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let regression = batch(first.id, 1, 'd', vec![observation("regression.mkv")]);
    assert!(matches!(
        repo.accepted_batch_in_tx(&mut tx, regression)
            .await
            .unwrap_err(),
        VoomError::Database { .. }
    ));
    tx.commit().await.unwrap();
    sqlx::query("UPDATE scan_sessions SET next_sequence = 1 WHERE id = ?")
        .bind(first_id)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let batch_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_observation_batches")
        .fetch_one(&mut **tx)
        .await
        .unwrap();
    let observation_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_observations")
        .fetch_one(&mut **tx)
        .await
        .unwrap();
    assert_eq!((batch_count, observation_count), (2, 2));
    for session in [first.id, second.id] {
        let stored = repo.get_in_tx(&mut tx, session).await.unwrap().unwrap();
        assert_eq!((stored.batch_count, stored.observation_count), (1, 1));
    }
}

#[derive(Clone, Copy)]
enum BatchLedgerCorruption {
    RequestHash,
    ObservationCount,
    CumulativeCount,
    PublicationMark,
}

#[tokio::test]
async fn null_publication_mark_is_a_database_error() {
    let (pool, _tmp) = fresh_pool().await;
    let row = sqlx::query("SELECT NULL AS published_at_acceptance")
        .fetch_one(&pool)
        .await
        .unwrap();
    let error = super::published_at_acceptance(&row).unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("published_at_acceptance"));
}

async fn assert_batch_replay_rejects_corruption(case: BatchLedgerCorruption) {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "66666666666666666666666666666666").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "66666666666666666666666666666666".parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    let mut input = batch(session.id, 0, 'a', vec![observation("corrupt.mkv")]);
    repo.accepted_batch_in_tx(&mut tx, input.clone())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    remove_batch_update_guard(&pool).await;
    with_check_constraints_disabled(&pool, |connection| {
        Box::pin(async move {
            match case {
                BatchLedgerCorruption::PublicationMark => {
                    sqlx::query("UPDATE scan_observation_batches SET published_at_acceptance = 2")
                        .execute(connection)
                        .await
                }
                BatchLedgerCorruption::RequestHash => {
                    sqlx::query("UPDATE scan_observation_batches SET request_hash = 'invalid'")
                        .execute(connection)
                        .await
                }
                BatchLedgerCorruption::ObservationCount => {
                    sqlx::query("UPDATE scan_observation_batches SET observation_count = 0")
                        .execute(connection)
                        .await
                }
                BatchLedgerCorruption::CumulativeCount => {
                    sqlx::query(
                        "UPDATE scan_observation_batches SET cumulative_observation_count = 0",
                    )
                    .execute(connection)
                    .await
                }
            }
        })
    })
    .await
    .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    if matches!(case, BatchLedgerCorruption::PublicationMark) {
        input.request_hash = "b".repeat(64);
        let next = batch(session.id, 1, 'c', vec![observation("next.mkv")]);
        let error = repo.accepted_batch_in_tx(&mut tx, next).await.unwrap_err();
        assert!(matches!(error, VoomError::Database { .. }));
        assert!(error.to_string().contains("published_at_acceptance"));
    }
    let error = repo.accepted_batch_in_tx(&mut tx, input).await.unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    if matches!(case, BatchLedgerCorruption::PublicationMark) {
        assert!(error.to_string().contains("published_at_acceptance"));
    }
}

#[tokio::test]
async fn batch_replay_validates_the_stored_hash_and_outcome_before_returning_it() {
    for case in [
        BatchLedgerCorruption::RequestHash,
        BatchLedgerCorruption::ObservationCount,
        BatchLedgerCorruption::CumulativeCount,
        BatchLedgerCorruption::PublicationMark,
    ] {
        assert_batch_replay_rejects_corruption(case).await;
    }
}

#[tokio::test]
async fn batch_insert_rejects_a_frontier_not_owned_by_the_parent_session() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "67676767676767676767676767676767").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "67676767676767676767676767676767".parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();

    let error = sqlx::query(
        "INSERT INTO scan_observation_batches (scan_session_id, sequence, previous_sequence, \
         request_hash, observation_count, accepted_at, cumulative_observation_count) \
         VALUES (?, 0, NULL, ?, 1, '1970-01-01T00:00:00Z', 1)",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .bind("a".repeat(64))
    .execute(&mut **tx)
    .await
    .unwrap_err();
    assert!(error.to_string().contains("parent frontier mismatch"));
}

#[tokio::test]
async fn batch_replay_rejects_a_cached_outcome_ahead_of_the_parent_frontier() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "68686868686868686868686868686868").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "68686868686868686868686868686868".parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    remove_batch_parent_frontier_guard(&pool).await;
    let session_id = i64::try_from(session.id.0).unwrap();
    with_check_constraints_disabled(&pool, move |connection| {
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO scan_observation_batches (scan_session_id, sequence, \
                 previous_sequence, request_hash, observation_count, accepted_at, \
                 cumulative_observation_count) VALUES (?, 0, NULL, ?, 1, \
                 '1970-01-01T00:00:00Z', 1)",
            )
            .bind(session_id)
            .bind("a".repeat(64))
            .execute(connection)
            .await
        })
    })
    .await
    .unwrap();

    let input = batch(session.id, 0, 'a', vec![observation("ahead.mkv")]);
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo.accepted_batch_in_tx(&mut tx, input).await.unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("does not match parent frontier"));
}

#[tokio::test]
async fn older_batch_replay_rejects_a_missing_parent_frontier_batch() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "69696969696969696969696969696969").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "69696969696969696969696969696969".parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    let first = batch(session.id, 0, 'a', vec![observation("older/first.mkv")]);
    let second = batch(session.id, 1, 'b', vec![observation("older/second.mkv")]);
    repo.accepted_batch_in_tx(&mut tx, first.clone())
        .await
        .unwrap();
    repo.accepted_batch_in_tx(&mut tx, second).await.unwrap();
    tx.commit().await.unwrap();

    sqlx::query("DELETE FROM scan_observations WHERE scan_session_id = ? AND batch_sequence = 1")
        .bind(i64::try_from(session.id.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    remove_batch_delete_guard(&pool).await;
    sqlx::query("DELETE FROM scan_observation_batches WHERE scan_session_id = ? AND sequence = 1")
        .bind(i64::try_from(session.id.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo.accepted_batch_in_tx(&mut tx, first).await.unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("missing frontier batch 1"));
}

#[derive(Clone, Copy)]
enum BatchLinkCorruption {
    MissingPredecessor,
    PredecessorCumulative,
}

async fn assert_batch_link_corruption_rejected(case: BatchLinkCorruption) {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "56565656565656565656565656565656").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "56565656565656565656565656565656".parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    let first = batch(session.id, 0, 'a', vec![observation("chain/first.mkv")]);
    let second = batch(session.id, 1, 'b', vec![observation("chain/second.mkv")]);
    repo.accepted_batch_in_tx(&mut tx, first.clone())
        .await
        .unwrap();
    repo.accepted_batch_in_tx(&mut tx, second.clone())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    match case {
        BatchLinkCorruption::MissingPredecessor => {
            remove_batch_delete_guard(&pool).await;
            let mut connection = pool.acquire().await.unwrap();
            connection.close_on_drop();
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *connection)
                .await
                .unwrap();
            sqlx::query(
                "DELETE FROM scan_observation_batches WHERE scan_session_id = ? AND sequence = 0",
            )
            .bind(i64::try_from(session.id.0).unwrap())
            .execute(&mut *connection)
            .await
            .unwrap();
            connection.close().await.unwrap();
        }
        BatchLinkCorruption::PredecessorCumulative => {
            remove_batch_update_guard(&pool).await;
            sqlx::query(
                "UPDATE scan_observation_batches SET cumulative_observation_count = 2 \
                 WHERE scan_session_id = ? AND sequence = 0",
            )
            .bind(i64::try_from(session.id.0).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        }
    }

    let before: (i64, i64, i64, String) = sqlx::query_as(
        "SELECT next_sequence, batch_count, observation_count, progress_deadline_at \
         FROM scan_sessions WHERE id = ?",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    let third = batch(session.id, 2, 'c', vec![observation("chain/third.mkv")]);
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    for input in [second.clone(), third.clone()] {
        let error = repo.accepted_batch_in_tx(&mut tx, input).await.unwrap_err();
        assert!(matches!(error, VoomError::Database { .. }));
    }
    tx.commit().await.unwrap();
    let after: (i64, i64, i64, String) = sqlx::query_as(
        "SELECT next_sequence, batch_count, observation_count, progress_deadline_at \
         FROM scan_sessions WHERE id = ?",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(after, before);

    match case {
        BatchLinkCorruption::MissingPredecessor => {
            remove_batch_parent_frontier_guard(&pool).await;
            sqlx::query(
                "INSERT INTO scan_observation_batches (scan_session_id, sequence, \
                 previous_sequence, request_hash, observation_count, accepted_at, \
                 cumulative_observation_count) VALUES (?, 0, NULL, ?, 1, \
                 '1970-01-01T00:00:00Z', 1)",
            )
            .bind(i64::try_from(session.id.0).unwrap())
            .bind("a".repeat(64))
            .execute(&pool)
            .await
            .unwrap();
        }
        BatchLinkCorruption::PredecessorCumulative => {
            sqlx::query(
                "UPDATE scan_observation_batches SET cumulative_observation_count = 1 \
                 WHERE scan_session_id = ? AND sequence = 0",
            )
            .bind(i64::try_from(session.id.0).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        }
    }
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    assert_eq!(
        repo.accepted_batch_in_tx(&mut tx, second)
            .await
            .unwrap()
            .sequence,
        1
    );
    assert_eq!(
        repo.accepted_batch_in_tx(&mut tx, third)
            .await
            .unwrap()
            .sequence,
        2
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn new_and_replayed_batches_reject_broken_immediate_links_until_repaired() {
    for case in [
        BatchLinkCorruption::MissingPredecessor,
        BatchLinkCorruption::PredecessorCumulative,
    ] {
        assert_batch_link_corruption_rejected(case).await;
    }
}

#[tokio::test]
async fn completion_global_backstop_rejects_deeper_batch_link_corruption() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let absent = seed_rooted_location(&pool, root, "completion/deeper-absent.mkv").await;
    let incarnation = "90909090909090909090909090909090";
    seed_incarnation(&pool, incarnation).await;
    let incarnation_id = incarnation.parse().unwrap();
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        incarnation_id,
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    for (sequence, hash) in [(0, 'a'), (1, 'b'), (2, 'c')] {
        repo.accepted_batch_in_tx(
            &mut tx,
            batch(
                session.id,
                sequence,
                hash,
                vec![observation(&format!("completion/deeper-{sequence}.mkv"))],
            ),
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    remove_batch_update_guard(&pool).await;
    sqlx::query(
        "UPDATE scan_observation_batches SET cumulative_observation_count = 2 \
         WHERE scan_session_id = ? AND sequence = 0",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .execute(&pool)
    .await
    .unwrap();

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo
        .prepare_completion_in_tx(
            &mut tx,
            CompleteScanSessionInput {
                scan_session_id: session.id,
                expected_storage_root_id: root,
                expected_root_epoch: 1,
                expected_owner_node_id: NodeId(9_000_001),
                expected_owner_incarnation_id: incarnation_id,
                last_sequence: Some(2),
                observation_count: 3,
                unread: Vec::new(),
                completed_at: T0 + time::Duration::minutes(1),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    tx.rollback().await.unwrap();
    let state: String = sqlx::query_scalar("SELECT status FROM scan_sessions WHERE id = ?")
        .bind(i64::try_from(session.id.0).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    let retired_at: Option<String> =
        sqlx::query_scalar("SELECT retired_at FROM file_locations WHERE id = ?")
            .bind(absent)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "running");
    assert!(retired_at.is_none());
}

#[tokio::test]
async fn missing_batch_below_coherent_progress_is_database_and_repair_accepts_same_input() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "77777777777777777777777777777777").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "77777777777777777777777777777777".parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    repo.accepted_batch_in_tx(
        &mut tx,
        batch(session.id, 0, 'a', vec![observation("present.mkv")]),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let session_id = i64::try_from(session.id.0).unwrap();
    with_check_constraints_disabled(&pool, move |connection| {
        Box::pin(async move {
            sqlx::query(
                "UPDATE scan_sessions SET next_sequence = 2, batch_count = 2, \
                 observation_count = 2 WHERE id = ?",
            )
            .bind(session_id)
            .execute(connection)
            .await
        })
    })
    .await
    .unwrap();

    let input = batch(session.id, 1, 'b', vec![observation("repairable.mkv")]);
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo
        .accepted_batch_in_tx(&mut tx, input.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    tx.commit().await.unwrap();
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), (SELECT COUNT(*) FROM scan_observations) \
         FROM scan_observation_batches",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));
    let progress: (i64, i64, i64) = sqlx::query_as(
        "SELECT next_sequence, batch_count, observation_count FROM scan_sessions WHERE id = ?",
    )
    .bind(session_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(progress, (2, 2, 2));

    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 1, batch_count = 1, \
         observation_count = 1 WHERE id = ?",
    )
    .bind(session_id)
    .execute(&pool)
    .await
    .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let outcome = repo.accepted_batch_in_tx(&mut tx, input).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(outcome.sequence, 1);
    assert_eq!(outcome.cumulative_observation_count, 2);
}

#[tokio::test]
async fn batch_validation_rejects_bounds_overflow_and_reversed_stability_before_sql() {
    let (pool, _tmp) = fresh_pool().await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let observation = ScanObservation {
        provider_relative_locator: ProviderRelativeLocator::new("one.mkv".to_owned()).unwrap(),
        provider_object_identity: "identity".to_owned(),
        size_bytes: 1,
        modified_at: T0,
        stability_started_at: T0,
        stability_confirmed_at: T0,
        evidence: None,
    };
    let batch = |observations: Vec<ScanObservation>| NewScanObservationBatch {
        scan_session_id: ScanSessionId(999),
        sequence: 0,
        request_hash: "e".repeat(64),
        observations,
        accepted_at: T0,
        next_progress_deadline_at: T0,
    };
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let too_many = vec![observation.clone(); 1_001];
    assert!(matches!(
        repo.accepted_batch_in_tx(&mut tx, batch(too_many))
            .await
            .unwrap_err(),
        VoomError::Config(_)
    ));
    let overflow = ScanObservation {
        size_bytes: u64::MAX,
        ..observation.clone()
    };
    assert!(matches!(
        repo.accepted_batch_in_tx(&mut tx, batch(vec![overflow]))
            .await
            .unwrap_err(),
        VoomError::Config(_)
    ));
    let reversed = ScanObservation {
        stability_confirmed_at: T0 - time::Duration::seconds(1),
        evidence: None,
        ..observation
    };
    assert!(matches!(
        repo.accepted_batch_in_tx(&mut tx, batch(vec![reversed]))
            .await
            .unwrap_err(),
        VoomError::Config(_)
    ));
    tx.commit().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_observation_batches")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn session_list_uses_ascending_exclusive_keyset_pagination_and_validates_limits() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_root = seed_second_root(&pool).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let first = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.terminalize_in_tx(
        &mut tx,
        first.id,
        ScanSessionStatus::Cancelled,
        voom_core::ScanTerminalReason::new("operator cancelled").unwrap(),
        T0,
    )
    .await
    .unwrap();
    let second = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    let other = repo
        .insert_requested_in_tx(&mut tx, new_session(other_root))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let first_page = repo
        .list(ScanSessionListQuery {
            storage_root_id: Some(root),
            status: None,
            after_id: None,
            limit: 1,
        })
        .await
        .unwrap();
    assert_eq!(
        first_page.items,
        vec![repo.get(first.id).await.unwrap().unwrap()]
    );
    assert_eq!(first_page.next_after_id, Some(first.id));
    let second_page = repo
        .list(ScanSessionListQuery {
            storage_root_id: Some(root),
            status: None,
            after_id: first_page.next_after_id,
            limit: 1,
        })
        .await
        .unwrap();
    assert_eq!(
        second_page.items,
        vec![repo.get(second.id).await.unwrap().unwrap()]
    );
    assert_eq!(second_page.next_after_id, None);
    let invalid_limit = repo
        .list(ScanSessionListQuery {
            storage_root_id: None,
            status: None,
            after_id: None,
            limit: 0,
        })
        .await
        .unwrap_err();
    assert!(matches!(invalid_limit, VoomError::Config(_)));
    let over_limit = repo
        .list(ScanSessionListQuery {
            storage_root_id: None,
            status: None,
            after_id: None,
            limit: 101,
        })
        .await
        .unwrap_err();
    assert!(matches!(over_limit, VoomError::Config(_)));
    let cancelled = repo
        .list(ScanSessionListQuery {
            storage_root_id: Some(root),
            status: Some(ScanSessionStatus::Cancelled),
            after_id: None,
            limit: 100,
        })
        .await
        .unwrap();
    assert_eq!(cancelled.items.len(), 1);
    assert_eq!(cancelled.items[0].id, first.id);
    let other_root_page = repo
        .list(ScanSessionListQuery {
            storage_root_id: Some(other_root),
            status: None,
            after_id: None,
            limit: 100,
        })
        .await
        .unwrap();
    assert_eq!(other_root_page.items.len(), 1);
    assert_eq!(other_root_page.items[0].id, other.id);
}

#[tokio::test]
async fn reconciliation_pages_in_location_order_with_an_exclusive_cursor() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let first = seed_rooted_location(&pool, root, "first.mkv").await;
    let second = seed_rooted_location(&pool, root, "second.mkv").await;
    let third = seed_rooted_location(&pool, root, "third.mkv").await;
    let session = seed_succeeded_session(&pool, root, Some(third), 3, "1970-01-01T00:02:00Z").await;
    for location in [third, first, second] {
        attribute_location(&pool, location, session, "1970-01-01T00:02:00Z").await;
    }
    sqlx::query("UPDATE library_roots SET last_scan_session_id = ? WHERE id = ?")
        .bind(i64::try_from(session.0).unwrap())
        .bind(i64::try_from(root.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let repo = SqliteScanSessionRepo::new(pool.clone().into());

    let mut transaction = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let transactional_page = repo
        .reconciliation_page_in_tx(
            &mut transaction,
            ScanReconciliationQuery {
                scan_session_id: session,
                after_id: None,
                limit: 2,
            },
        )
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    assert_eq!(transactional_page.items.len(), 2);

    let latest = repo.latest_succeeded_for_root(root).await.unwrap().unwrap();
    assert_eq!(latest.id, session);
    let first_page = repo
        .reconciliation_page(ScanReconciliationQuery {
            scan_session_id: session,
            after_id: None,
            limit: 2,
        })
        .await
        .unwrap();
    assert_eq!(
        first_page
            .items
            .iter()
            .map(|item| item.file_location_id.0)
            .collect::<Vec<_>>(),
        vec![
            u64::try_from(first).unwrap(),
            u64::try_from(second).unwrap()
        ]
    );
    assert_eq!(
        first_page.next_after_id,
        Some(voom_core::FileLocationId(u64::try_from(second).unwrap()))
    );
    assert!(
        first_page
            .items
            .iter()
            .all(|item| (item.prior_epoch, item.retired_epoch) == (0, 1))
    );
    let second_page = repo
        .reconciliation_page(ScanReconciliationQuery {
            scan_session_id: session,
            after_id: first_page.next_after_id,
            limit: 2,
        })
        .await
        .unwrap();
    assert_eq!(second_page.items.len(), 1);
    assert_eq!(
        second_page.items[0].file_location_id.0,
        u64::try_from(third).unwrap()
    );
    assert_eq!(second_page.next_after_id, None);
}

#[tokio::test]
async fn reconciliation_rejects_off_page_nanosecond_timestamp_corruption() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let mut locations = Vec::new();
    for locator in ["first.mkv", "second.mkv", "third.mkv", "fourth.mkv"] {
        locations.push(seed_rooted_location(&pool, root, locator).await);
    }
    let session = seed_succeeded_session(
        &pool,
        root,
        locations.last().copied(),
        u64::try_from(locations.len()).unwrap(),
        "1970-01-01T00:02:00Z",
    )
    .await;
    for location in &locations {
        attribute_location(&pool, *location, session, "1970-01-01T00:02:00Z").await;
    }
    attribute_location(
        &pool,
        locations[3],
        session,
        "1970-01-01T00:02:00.000000001Z",
    )
    .await;

    let repo = SqliteScanSessionRepo::new(pool.into());
    let error = repo
        .reconciliation_page(ScanReconciliationQuery {
            scan_session_id: session,
            after_id: None,
            limit: 1,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
}

#[tokio::test]
async fn reconciliation_rejects_limits_outside_one_through_one_hundred() {
    let (pool, _tmp) = fresh_pool().await;
    let repo = SqliteScanSessionRepo::new(pool.into());
    for limit in [0, 101] {
        let error = repo
            .reconciliation_page(ScanReconciliationQuery {
                scan_session_id: ScanSessionId(1),
                after_id: None,
                limit,
            })
            .await
            .unwrap_err();
        assert!(matches!(error, VoomError::Config(_)));
    }
}

#[tokio::test]
async fn verification_selection_uses_both_keys_even_for_a_miss() {
    let (pool, _tmp) = fresh_pool().await;
    let sql = format!(
        "EXPLAIN QUERY PLAN {}",
        super::membership::VERIFICATION_GROUP_SQL
    );
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&sql)
        .bind(1_i64)
        .bind("a.mkv")
        .fetch_all(&pool)
        .await
        .unwrap();
    for table in ["verification_groups", "verification_membership"] {
        assert!(
            plan.iter()
                .any(|(_, _, _, step)| step.contains(&format!("SEARCH {table} "))
                    && step.contains("inventory_session_id=? AND primary_locator=?")),
            "{plan:?}"
        );
    }
}

#[tokio::test]
async fn prior_assignments_seek_the_locator_and_both_admission_bounds() {
    let (pool, _tmp) = fresh_pool().await;
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!(
        "EXPLAIN QUERY PLAN {}",
        super::inventory::prior_selections_sql()
    ))
    .bind("a.mkv")
    .bind(1_i64)
    .bind(5_i64)
    .bind(1_i64)
    .fetch_all(&pool)
    .await
    .unwrap();
    for key in [
        "SEARCH mark USING INTEGER PRIMARY KEY",
        "file_locations_by_retired_scan_session",
    ] {
        assert!(plan.iter().any(|(_, _, _, s)| s.contains(key)), "{plan:#?}");
    }
    // Neither older histories nor unrelated movies should grow this stream.
    assert!(
        plan.iter().any(|(_, _, _, step)| {
            step.contains("scan_observations_by_locator")
                && step.contains("provider_relative_locator=?")
                && step.contains("scan_session_id>?")
                && step.contains("scan_session_id<?")
        }) && plan
            .iter()
            .any(|(_, _, _, step)| step.contains("SEARCH extra")
                && step.contains("scan_session_id=?")),
        "{plan:#?}"
    );
}

#[tokio::test]
async fn prior_assignments_probe_dispatch_by_ticket() {
    let (pool, _tmp) = fresh_pool().await;
    let sql = super::requests::DISPATCH_SQL;
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!("EXPLAIN QUERY PLAN {sql}"))
        .bind("[1,2]")
        .fetch_all(&pool)
        .await
        .unwrap();
    for key in ["SEARCH t USING INTEGER PRIMARY KEY", "leases_by_ticket"] {
        assert!(plan.iter().any(|(_, _, _, s)| s.contains(key)), "{plan:#?}");
    }
    // A duplicate is sufficient evidence of ambiguity.
    assert!(sql.contains("LIMIT 2"));

    let attempts = super::requests::EVIDENCE_ATTEMPTS_SQL;
    let plan: Vec<(i64, i64, i64, String)> =
        sqlx::query_as(&format!("EXPLAIN QUERY PLAN {attempts}"))
            .bind("[1,2]")
            .fetch_all(&pool)
            .await
            .unwrap();
    for key in [
        "SEARCH s USING INTEGER PRIMARY KEY",
        "scan_sessions_by_request",
        "SEARCH a USING INDEX",
    ] {
        assert!(plan.iter().any(|(_, _, _, s)| s.contains(key)), "{plan:#?}");
    }
    assert!(attempts.contains("LIMIT 3"));

    let walks = super::requests::PRIOR_WALKS_SQL;
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!("EXPLAIN QUERY PLAN {walks}"))
        .bind("[1,2]")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(
        plan.iter()
            .any(|(_, _, _, s)| s.contains("SEARCH w USING INTEGER PRIMARY KEY")),
        "{plan:#?}"
    );
}

#[tokio::test]
async fn prior_assignments_seek_the_retry_predecessor_and_empty_ledger() {
    let (pool, _tmp) = fresh_pool().await;
    let first = super::requests::FIRST_ATTEMPTS_SQL;
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!("EXPLAIN QUERY PLAN {first}"))
        .bind("[1,2]")
        .fetch_all(&pool)
        .await
        .unwrap();
    for key in [
        "request_id=? AND attempt=?",
        "SEARCH s USING INTEGER PRIMARY KEY",
        "SEARCH b USING",
        "SEARCH d USING",
        "file_locations_by_retired_scan_session",
    ] {
        assert!(plan.iter().any(|(_, _, _, s)| s.contains(key)), "{plan:#?}");
    }
}

#[tokio::test]
async fn prior_assignments_check_scoped_walk_and_retirement_indexes() {
    let (pool, _tmp) = fresh_pool().await;
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!(
        "EXPLAIN QUERY PLAN {}",
        super::inventory::ADMISSION_SQL
    ))
    .bind(1_i64)
    .bind(1_i64)
    .bind(5_i64)
    .bind(1_i64)
    .bind("a.mkv")
    .bind(1_i64)
    .fetch_all(&pool)
    .await
    .unwrap();
    for key in [
        "SEARCH w USING INTEGER PRIMARY KEY",
        "SEARCH b USING",
        "SEARCH d USING",
        "SEARCH seen USING",
        "inventory_retirements",
        "verification_by_inventory",
    ] {
        assert!(plan.iter().any(|(_, _, _, s)| s.contains(key)), "{plan:#?}");
    }
}

#[tokio::test]
async fn reconciliation_page_sql_is_indexed_bounded_and_set_based() {
    let (pool, _tmp) = fresh_pool().await;
    assert!(super::RECONCILIATION_PAGE_AFTER_SQL.contains("l.id > ?"));
    assert!(super::RECONCILIATION_PAGE_AFTER_SQL.contains("LIMIT ?"));
    assert!(super::RECONCILIATION_INVALID_SQL.contains("EXISTS"));
    assert!(!super::RECONCILIATION_INVALID_SQL.contains("SELECT provider_relative_locator FROM"));

    let explain_sql = format!(
        "EXPLAIN QUERY PLAN {}",
        super::RECONCILIATION_PAGE_AFTER_SQL
    );
    let rows = sqlx::query(&explain_sql)
        .bind(1_i64)
        .bind(1_i64)
        .bind(2_i64)
        .fetch_all(&pool)
        .await
        .unwrap();
    let details = rows
        .iter()
        .map(|row| sqlx::Row::get::<String, _>(row, "detail"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        details.contains("file_locations_by_retired_scan_session"),
        "query plan did not use reconciliation index: {details}"
    );
}

/// Issue #1342: without statistics, `SQLite` compared all files of the library with each other.
#[tokio::test]
async fn completion_looks_each_file_up() {
    let (pool, _tmp) = fresh_pool().await;
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!(
        "EXPLAIN QUERY PLAN {}",
        super::COMPLETION_CANDIDATES_SQL
    ))
    .bind(1_i64)
    .bind(1_i64)
    .bind(1_i64)
    .bind("[]")
    .fetch_all(&pool)
    .await
    .unwrap();
    let steps: Vec<_> = plan.into_iter().map(|(_, _, _, step)| step).collect();
    for step in &steps {
        assert!(!step.contains("AUTOMATIC"), "{steps:#?}");
        let whole_tables = [
            "found",
            "main",
            "member",
            "version",
            "beside",
            "observation",
        ];
        assert!(
            whole_tables
                .iter()
                .all(|table| !step.starts_with(&format!("SCAN {table}"))),
            "{steps:#?}"
        );
    }
    for table in ["found", "beside"] {
        assert!(
            steps
                .iter()
                .any(|step| step.starts_with(&format!("SEARCH {table} "))),
            "{steps:#?}"
        );
    }
}

#[tokio::test]
async fn lifecycle_and_batch_mutations_remain_owned_by_the_callers_transaction() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    seed_incarnation(&pool, "55555555555555555555555555555555").await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        "55555555555555555555555555555555".parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    repo.accepted_batch_in_tx(
        &mut tx,
        batch(session.id, 0, 'a', vec![observation("rollback.mkv")]),
    )
    .await
    .unwrap();
    repo.terminalize_in_tx(
        &mut tx,
        session.id,
        ScanSessionStatus::Failed,
        voom_core::ScanTerminalReason::new("rollback proof").unwrap(),
        T0 + time::Duration::minutes(1),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();

    assert!(repo.get(session.id).await.unwrap().is_none());
    let batches: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_observation_batches")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(batches, 0);
}

#[tokio::test]
async fn completion_compare_and_set_rejects_non_running_session_without_reconciliation() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let location = seed_rooted_location(&pool, root, "non-running.mkv").await;
    let incarnation = "55555555555555555555555555555555";
    seed_incarnation(&pool, incarnation).await;
    let incarnation_id = incarnation.parse().unwrap();
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let requested = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        requested.id,
        incarnation_id,
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE scan_sessions SET status = 'succeeded', terminal_at = ? WHERE id = ?")
        .bind("1970-01-01T00:01:00Z")
        .bind(i64::try_from(requested.id.0).unwrap())
        .execute(&mut **tx)
        .await
        .unwrap();

    let prepared = repo
        .prepare_completion_in_tx(
            &mut tx,
            CompleteScanSessionInput {
                scan_session_id: requested.id,
                expected_storage_root_id: root,
                expected_root_epoch: 1,
                expected_owner_node_id: NodeId(9_000_001),
                expected_owner_incarnation_id: incarnation_id,
                last_sequence: None,
                observation_count: 0,
                unread: Vec::new(),
                completed_at: T0 + time::Duration::minutes(2),
            },
        )
        .await
        .unwrap();
    let error = repo.complete_in_tx(&mut tx, prepared).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    tx.rollback().await.unwrap();
    let retired_at: Option<String> =
        sqlx::query_scalar("SELECT retired_at FROM file_locations WHERE id = ?")
            .bind(location)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(retired_at.is_none());
}

#[derive(Clone, Copy)]
enum CompletionLedgerCorruption {
    ResidualRowsWithResetCounters,
    BatchAndSessionCountsExceedActual,
    InvalidObservationLocator,
    PublicationMark,
}

async fn corrupt_completion_ledger(
    pool: &sqlx::SqlitePool,
    session: ScanSessionId,
    case: CompletionLedgerCorruption,
) {
    let session_id = i64::try_from(session.0).unwrap();
    match case {
        CompletionLedgerCorruption::ResidualRowsWithResetCounters => {
            sqlx::query(
                "UPDATE scan_sessions SET next_sequence = 0, batch_count = 0, \
                 observation_count = 0 WHERE id = ?",
            )
            .bind(session_id)
            .execute(pool)
            .await
            .unwrap();
        }
        CompletionLedgerCorruption::BatchAndSessionCountsExceedActual => {
            remove_batch_update_guard(pool).await;
            sqlx::query(
                "UPDATE scan_observation_batches SET observation_count = 2, \
                 cumulative_observation_count = 2 WHERE scan_session_id = ?",
            )
            .bind(session_id)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query("UPDATE scan_sessions SET observation_count = 2 WHERE id = ?")
                .bind(session_id)
                .execute(pool)
                .await
                .unwrap();
        }
        CompletionLedgerCorruption::PublicationMark => {
            remove_batch_update_guard(pool).await;
            with_check_constraints_disabled(pool, |connection| {
                Box::pin(async move {
                    sqlx::query(
                        "UPDATE scan_observation_batches SET published_at_acceptance = 2
                         WHERE scan_session_id = ?",
                    )
                    .bind(session_id)
                    .execute(connection)
                    .await
                })
            })
            .await
            .unwrap();
        }
        CompletionLedgerCorruption::InvalidObservationLocator => {
            with_check_constraints_disabled(pool, |connection| {
                Box::pin(async move {
                    sqlx::query(
                        "UPDATE scan_observations SET provider_relative_locator = '/corrupt' \
                         WHERE scan_session_id = ?",
                    )
                    .bind(session_id)
                    .execute(connection)
                    .await
                })
            })
            .await
            .unwrap();
        }
    }
}

fn corrupted_completion_watermark(case: CompletionLedgerCorruption) -> (Option<u64>, u64) {
    match case {
        CompletionLedgerCorruption::ResidualRowsWithResetCounters
        | CompletionLedgerCorruption::PublicationMark => (None, 0),
        CompletionLedgerCorruption::BatchAndSessionCountsExceedActual => (Some(0), 2),
        CompletionLedgerCorruption::InvalidObservationLocator => (Some(0), 1),
    }
}

async fn assert_completion_rejects_ledger_corruption(case: CompletionLedgerCorruption) {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let observed = seed_rooted_location(&pool, root, "observed.mkv").await;
    let absent = seed_rooted_location(&pool, root, "absent.mkv").await;
    let incarnation = "77777777777777777777777777777777";
    seed_incarnation(&pool, incarnation).await;
    let incarnation_id = incarnation.parse().unwrap();
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        incarnation_id,
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    repo.accepted_batch_in_tx(
        &mut tx,
        batch(session.id, 0, 'a', vec![observation("observed.mkv")]),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    corrupt_completion_ledger(&pool, session.id, case).await;

    let (last_sequence, observation_count) = corrupted_completion_watermark(case);
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo
        .prepare_completion_in_tx(
            &mut tx,
            CompleteScanSessionInput {
                scan_session_id: session.id,
                expected_storage_root_id: root,
                expected_root_epoch: 1,
                expected_owner_node_id: NodeId(9_000_001),
                expected_owner_incarnation_id: incarnation_id,
                last_sequence,
                observation_count,
                unread: Vec::new(),
                completed_at: T0 + time::Duration::minutes(2),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    if matches!(case, CompletionLedgerCorruption::PublicationMark) {
        assert!(error.to_string().contains("published_at_acceptance"));
    }
    let state: (String, Option<String>, i64) = sqlx::query_as(
        "SELECT status, terminal_at, retired_location_count FROM scan_sessions WHERE id = ?",
    )
    .bind(i64::try_from(session.id.0).unwrap())
    .fetch_one(&mut **tx)
    .await
    .unwrap();
    assert_eq!(state, ("running".to_owned(), None, 0));
    let retired: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM file_locations WHERE id IN (?, ?) AND retired_at IS NOT NULL",
    )
    .bind(observed)
    .bind(absent)
    .fetch_one(&mut **tx)
    .await
    .unwrap();
    assert_eq!(retired, 0);
    let pointer: Option<i64> =
        sqlx::query_scalar("SELECT last_scan_session_id FROM library_roots WHERE id = ?")
            .bind(i64::try_from(root.0).unwrap())
            .fetch_one(&mut **tx)
            .await
            .unwrap();
    assert_eq!(pointer, None);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn completion_rejects_incoherent_or_invalid_persisted_traversal_evidence() {
    for case in [
        CompletionLedgerCorruption::ResidualRowsWithResetCounters,
        CompletionLedgerCorruption::BatchAndSessionCountsExceedActual,
        CompletionLedgerCorruption::InvalidObservationLocator,
        CompletionLedgerCorruption::PublicationMark,
    ] {
        assert_completion_rejects_ledger_corruption(case).await;
    }
}

#[derive(Clone, Copy)]
enum RootPointerCorruption {
    WrongRoot,
    NonSuccess,
    OlderSuccess,
}

async fn assert_root_pointer_corruption(case: RootPointerCorruption) {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_root = seed_second_root(&pool).await;
    let (pointed, historical) = match case {
        RootPointerCorruption::WrongRoot => {
            let session =
                seed_succeeded_session(&pool, other_root, None, 0, "1970-01-01T00:02:00Z").await;
            (session, session)
        }
        RootPointerCorruption::NonSuccess => {
            seed_incarnation(&pool, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").await;
            let id = sqlx::query(
                "INSERT INTO scan_sessions (storage_root_id, root_epoch, owner_node_id, status, \
                 idle_timeout_seconds, progress_deadline_at, requested_at, terminal_at, \
                 terminal_reason) VALUES (?, 1, 9000001, 'failed', 300, \
                 '1970-01-01T00:05:00Z', '1970-01-01T00:00:00Z', \
                 '1970-01-01T00:02:00Z', 'failed scan')",
            )
            .bind(i64::try_from(root.0).unwrap())
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            let session = ScanSessionId(u64::try_from(id).unwrap());
            (session, session)
        }
        RootPointerCorruption::OlderSuccess => {
            let older = seed_succeeded_session(&pool, root, None, 0, "1970-01-01T00:02:00Z").await;
            let newer = seed_succeeded_session(&pool, root, None, 0, "1970-01-01T00:03:00Z").await;
            (older, newer)
        }
    };
    sqlx::query("UPDATE library_roots SET last_scan_session_id = ? WHERE id = ?")
        .bind(i64::try_from(pointed.0).unwrap())
        .bind(i64::try_from(root.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let repo = SqliteScanSessionRepo::new(pool.into());
    assert!(matches!(
        repo.latest_succeeded_for_root(root).await.unwrap_err(),
        VoomError::Database { .. }
    ));
    assert_eq!(repo.get(historical).await.unwrap().unwrap().id, historical);
}

#[tokio::test]
async fn root_pointer_semantic_corruption_is_database_only_when_followed() {
    for case in [
        RootPointerCorruption::WrongRoot,
        RootPointerCorruption::NonSuccess,
        RootPointerCorruption::OlderSuccess,
    ] {
        assert_root_pointer_corruption(case).await;
    }
}

#[derive(Clone, Copy)]
enum LocationPointerCorruption {
    WrongRoot,
    NonSuccess,
    RetirementTime,
    AboveHighWatermark,
    ObservedLocator,
    RetiredCount,
}

async fn add_observed_locator(pool: &sqlx::SqlitePool, session: ScanSessionId) {
    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 1, batch_count = 1, observation_count = 1 \
         WHERE id = ?",
    )
    .bind(i64::try_from(session.0).unwrap())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scan_observation_batches (scan_session_id, sequence, previous_sequence, \
         request_hash, observation_count, accepted_at, cumulative_observation_count) \
         VALUES (?, 0, NULL, ?, 1, '1970-01-01T00:01:00Z', 1)",
    )
    .bind(i64::try_from(session.0).unwrap())
    .bind("b".repeat(64))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scan_observations (scan_session_id, batch_sequence, ordinal, \
         provider_relative_locator, provider_object_identity, size_bytes, modified_at, \
         stability_started_at, stability_confirmed_at) VALUES \
         (?, 0, 0, 'low.mkv', 'observed', 1, '1970-01-01T00:00:00Z', \
         '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .bind(i64::try_from(session.0).unwrap())
    .execute(pool)
    .await
    .unwrap();
}

async fn apply_location_pointer_detail(
    pool: &sqlx::SqlitePool,
    session: ScanSessionId,
    case: LocationPointerCorruption,
) {
    match case {
        LocationPointerCorruption::ObservedLocator => add_observed_locator(pool, session).await,
        LocationPointerCorruption::RetiredCount => {
            sqlx::query("UPDATE scan_sessions SET retired_location_count = 2 WHERE id = ?")
                .bind(i64::try_from(session.0).unwrap())
                .execute(pool)
                .await
                .unwrap();
        }
        LocationPointerCorruption::WrongRoot
        | LocationPointerCorruption::NonSuccess
        | LocationPointerCorruption::RetirementTime
        | LocationPointerCorruption::AboveHighWatermark => {}
    }
}

async fn assert_location_pointer_corruption(case: LocationPointerCorruption) {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let other_root = seed_second_root(&pool).await;
    let low = seed_rooted_location(&pool, root, "low.mkv").await;
    let (session, attributed) = match case {
        LocationPointerCorruption::WrongRoot => {
            let other = seed_rooted_location(&pool, other_root, "other-pointer.mkv").await;
            (
                seed_succeeded_session(&pool, other_root, Some(other), 1, "1970-01-01T00:02:00Z")
                    .await,
                low,
            )
        }
        LocationPointerCorruption::NonSuccess => {
            seed_incarnation(&pool, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").await;
            let id = sqlx::query(
                "INSERT INTO scan_sessions (storage_root_id, root_epoch, owner_node_id, \
                 owner_incarnation_id, status, idle_timeout_seconds, progress_deadline_at, \
                 location_high_watermark_id, requested_at, started_at, terminal_at, \
                 terminal_reason) VALUES (?, 1, 9000001, ?, 'failed', 300, \
                 '1970-01-01T00:05:00Z', ?, '1970-01-01T00:00:00Z', \
                 '1970-01-01T00:01:00Z', '1970-01-01T00:02:00Z', 'failed scan')",
            )
            .bind(i64::try_from(root.0).unwrap())
            .bind("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .bind(low)
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            (ScanSessionId(u64::try_from(id).unwrap()), low)
        }
        LocationPointerCorruption::AboveHighWatermark => {
            let session =
                seed_succeeded_session(&pool, root, Some(low), 1, "1970-01-01T00:02:00Z").await;
            let high = seed_rooted_location(&pool, root, "high.mkv").await;
            (session, high)
        }
        _ => (
            seed_succeeded_session(&pool, root, Some(low), 1, "1970-01-01T00:02:00Z").await,
            low,
        ),
    };
    let retired_at = if matches!(case, LocationPointerCorruption::RetirementTime) {
        "1970-01-01T00:03:00Z"
    } else {
        "1970-01-01T00:02:00Z"
    };
    attribute_location(&pool, attributed, session, retired_at).await;
    apply_location_pointer_detail(&pool, session, case).await;
    let repo = SqliteScanSessionRepo::new(pool.into());
    assert!(matches!(
        repo.reconciliation_page(ScanReconciliationQuery {
            scan_session_id: session,
            after_id: None,
            limit: 100,
        })
        .await
        .unwrap_err(),
        VoomError::Database { .. }
    ));
    let inspected = repo.get(session).await;
    if matches!(
        case,
        LocationPointerCorruption::NonSuccess | LocationPointerCorruption::RetiredCount
    ) {
        assert!(matches!(inspected.unwrap_err(), VoomError::Database { .. }));
    } else {
        assert_eq!(inspected.unwrap().unwrap().id, session);
    }
}

#[tokio::test]
async fn location_pointer_semantic_corruption_is_database_only_when_followed() {
    for case in [
        LocationPointerCorruption::WrongRoot,
        LocationPointerCorruption::NonSuccess,
        LocationPointerCorruption::RetirementTime,
        LocationPointerCorruption::AboveHighWatermark,
        LocationPointerCorruption::ObservedLocator,
        LocationPointerCorruption::RetiredCount,
    ] {
        assert_location_pointer_corruption(case).await;
    }
}

#[tokio::test]
async fn session_get_and_list_reject_a_mismatched_attributed_retirement_count() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let location = seed_rooted_location(&pool, root, "retired-count.mkv").await;
    let session =
        seed_succeeded_session(&pool, root, Some(location), 1, "1970-01-01T00:02:00Z").await;
    attribute_location(&pool, location, session, "1970-01-01T00:02:00Z").await;
    sqlx::query("UPDATE scan_sessions SET retired_location_count = 2 WHERE id = ?")
        .bind(i64::try_from(session.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let repo = SqliteScanSessionRepo::new(pool.into());
    let get_error = repo.get(session).await.unwrap_err();
    let list_error = repo
        .list(ScanSessionListQuery {
            storage_root_id: Some(root),
            status: None,
            after_id: None,
            limit: 100,
        })
        .await
        .unwrap_err();
    for error in [get_error, list_error] {
        assert!(matches!(error, VoomError::Database { .. }));
        assert!(
            error
                .to_string()
                .contains("does not match 1 attributed locations")
        );
    }
}

#[tokio::test]
async fn batch_observations_read_only_the_checked_batch() {
    let (pool, _tmp) = fresh_pool().await;
    let root = seed_test_storage_root(&pool).await.unwrap();
    let incarnation = "88888888888888888888888888888888";
    seed_incarnation(&pool, incarnation).await;
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let session = repo
        .insert_requested_in_tx(&mut tx, new_session(root))
        .await
        .unwrap();
    repo.start_in_tx(
        &mut tx,
        session.id,
        incarnation.parse().unwrap(),
        T0 + time::Duration::minutes(5),
        T0,
    )
    .await
    .unwrap();
    repo.accepted_batch_in_tx(
        &mut tx,
        batch(session.id, 0, 'a', vec![observation("a.mkv")]),
    )
    .await
    .unwrap();
    let wanted = vec![observation("z.mkv"), observation("b.mkv")];
    let outcome = repo
        .accepted_batch_in_tx(&mut tx, batch(session.id, 1, 'b', wanted.clone()))
        .await
        .unwrap();

    let read = SqliteScanSessionRepo::batch_observations_in_tx(&mut tx, &outcome)
        .await
        .unwrap();
    assert_eq!(read, wanted);

    sqlx::query(
        "UPDATE scan_observations SET ordinal = 7 WHERE batch_sequence = 1 AND ordinal = 1",
    )
    .execute(&mut **tx)
    .await
    .unwrap();
    let error = SqliteScanSessionRepo::batch_observations_in_tx(&mut tx, &outcome)
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    sqlx::query("DELETE FROM scan_observations WHERE batch_sequence = 1 AND ordinal = 7")
        .execute(&mut **tx)
        .await
        .unwrap();
    let error = SqliteScanSessionRepo::batch_observations_in_tx(&mut tx, &outcome)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("accepted count"));
}

// SQLite's progress handler cannot count work in the Rust assignment.
// These tests use Tokio's current-thread runtime.
thread_local! {
    pub(super) static WINDOW_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PRIMARY_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static ASSIGNMENT_GROUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static ASSIGNMENT_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static INDEX_TRIALS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static INDEX_DEFERRALS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OMISSION_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SIDECAR_PAGES: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    pub(super) static ASSIGNMENT_BUDGET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub(super) fn count_window_comparison() {
    WINDOW_COMPARISONS.set(WINDOW_COMPARISONS.get() + 1);
}

pub(super) fn count_primary_candidate() {
    PRIMARY_CANDIDATES.set(PRIMARY_CANDIDATES.get() + 1);
}

pub(super) fn count_omission_candidate() {
    OMISSION_CANDIDATES.set(OMISSION_CANDIDATES.get() + 1);
}

pub(super) fn count_sidecar_page(rows: usize) {
    let (total, largest) = SIDECAR_PAGES.get();
    SIDECAR_PAGES.set((total + rows, largest.max(rows)));
}

pub(super) fn count_assignment_group() {
    ASSIGNMENT_GROUPS.set(ASSIGNMENT_GROUPS.get() + 1);
    count_assignment_step();
}

pub(super) fn count_assignment_edge() {
    ASSIGNMENT_EDGES.set(ASSIGNMENT_EDGES.get() + 1);
    count_assignment_step();
}

pub(super) fn count_assignment_step() {
    if let Some(left) = ASSIGNMENT_BUDGET.get() {
        ASSIGNMENT_BUDGET.set(Some(
            left.checked_sub(1).expect("excessive assignment work"),
        ));
    }
}

mod inventory {
    use super::*;
    use voom_core::{InventoryGroup, InventoryMember, ScanObservationEvidence, ScanScope};

    const INC: &str = "abababababababababababababababab";

    struct Walks {
        tx: crate::StoreTx<'static>,
        repo: SqliteScanSessionRepo,
        root: StorageRootId,
        location: i64,
        _db: voom_test_support::TempDatabase,
    }

    impl Walks {
        async fn new() -> Self {
            let (pool, db) = fresh_pool().await;
            Self::from_database(pool, db).await
        }

        async fn from_database(
            pool: sqlx::SqlitePool,
            db: voom_test_support::TempDatabase,
        ) -> Self {
            let root = seed_test_storage_root(&pool).await.unwrap();
            let location = seed_rooted_location(&pool, root, "film.mkv").await;
            // A successful full(1) or selected publication reuses these bytes.
            sqlx::query(
                "UPDATE file_versions SET content_hash=?
                 WHERE id=(SELECT file_version_id FROM file_locations WHERE id=?)",
            )
            .bind(full(1).evidence.unwrap().content_hash)
            .bind(location)
            .execute(&pool)
            .await
            .unwrap();
            seed_incarnation(&pool, INC).await;
            Self {
                tx: crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap(),
                repo: SqliteScanSessionRepo::new(pool.into()),
                root,
                location,
                _db: db,
            }
        }

        async fn start(&mut self, scope: ScanScope) -> ScanSessionId {
            let id = self
                .repo
                .insert_scoped_in_tx(&mut self.tx, new_session(self.root), &scope)
                .await
                .unwrap()
                .id;
            self.repo
                .start_in_tx(
                    &mut self.tx,
                    id,
                    INC.parse().unwrap(),
                    T0 + time::Duration::minutes(5),
                    T0,
                )
                .await
                .unwrap();
            id
        }

        async fn record(
            &mut self,
            id: ScanSessionId,
            observations: Vec<ScanObservation>,
            published: bool,
        ) -> Result<(), VoomError> {
            let verified: Vec<_> = observations
                .iter()
                .filter(|_| published)
                .map(|o| o.provider_relative_locator.clone())
                .collect();
            let session = self.repo.get_in_tx(&mut self.tx, id).await?.unwrap();
            let mut accepted = batch(id, session.next_sequence, 'a', observations);
            if session.scope == ScanScope::Inventory {
                accepted.accepted_at += time::Duration::seconds(5);
            }
            let now = accepted.accepted_at;
            self.repo
                .accepted_batch_in_tx(&mut self.tx, accepted)
                .await?;
            SqliteScanSessionRepo::record_inventory_in_tx(
                &mut self.tx,
                &session,
                session.next_sequence,
                &verified,
                now,
            )
            .await
        }

        async fn completion_input(&mut self, id: ScanSessionId) -> CompleteScanSessionInput {
            let session = self
                .repo
                .get_in_tx(&mut self.tx, id)
                .await
                .unwrap()
                .unwrap();
            CompleteScanSessionInput {
                scan_session_id: id,
                expected_storage_root_id: self.root,
                expected_root_epoch: 1,
                expected_owner_node_id: NodeId(9_000_001),
                expected_owner_incarnation_id: INC.parse().unwrap(),
                last_sequence: session.next_sequence.checked_sub(1),
                observation_count: session.observation_count,
                unread: vec![],
                completed_at: T0 + time::Duration::minutes(1),
            }
        }

        async fn prepare(
            &mut self,
            id: ScanSessionId,
        ) -> crate::repo::scan::sessions::PreparedScanCompletion {
            let input = self.completion_input(id).await;
            self.repo
                .prepare_completion_in_tx(&mut self.tx, input)
                .await
                .unwrap()
        }

        async fn legacy(&mut self, file: ScanObservation, published: bool) {
            let scope = if file.evidence.is_some() {
                ScanScope::Full
            } else {
                ScanScope::Inventory
            };
            let id = self.start(scope).await;
            self.record(id, vec![file], published).await.unwrap();
            self.finish(id).await;
        }

        async fn proof(&mut self) -> (Option<String>, Option<i64>) {
            sqlx::query_as(
                "SELECT verified_at, withheld_location_id FROM inventory_entries
                 WHERE provider_relative_locator='film.mkv'",
            )
            .fetch_one(self.tx.raw_conn())
            .await
            .unwrap()
        }
    }

    fn film(size: u64) -> ScanObservation {
        let mut o = observation("film.mkv");
        o.size_bytes = size;
        o
    }

    fn full(size: u64) -> ScanObservation {
        let mut o = film(size);
        o.evidence = Some(ScanObservationEvidence {
            content_hash: format!("blake3:{size:064x}"),
            size_bytes: size,
            modified_at: crate::repo::common::iso8601(T0).unwrap(),
            file_key: None,
            sidecars: vec![],
            probe_snapshot: serde_json::json!({}),
            hash_source: None,
        });
        o
    }

    #[tokio::test]
    async fn inventory_does_not_treat_an_unpublished_replacement_as_verified() {
        let mut w = Walks::new().await;
        w.legacy(full(1), true).await;
        assert!(w.proof().await.0.is_some());
        // A protected delivery makes publication return an empty verified set.
        w.legacy(full(2), false).await;
        assert_eq!(
            w.proof().await,
            (None, None),
            "full scans preserve a protected address"
        );
        w.legacy(film(2), false).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.legacy(full(2), true).await;
        let (time, hold) = w.proof().await;
        assert!(time.is_some());
        assert_eq!(hold, None);
    }

    #[tokio::test]
    async fn inventory_preserves_legacy_size_exception_without_inventing_proof() {
        for size in [1, 2] {
            let mut w = Walks::new().await;
            for _ in 0..2 {
                w.legacy(film(size), false).await;
                assert_eq!(w.proof().await, (None, (size == 2).then_some(w.location)));
            }
        }
    }

    #[tokio::test]
    async fn metadata_only_inventory_cannot_claim_a_publication() {
        let mut w = Walks::new().await;
        let id = w.start(ScanScope::Inventory).await;
        assert!(matches!(
            w.record(id, vec![film(1)], true).await,
            Err(VoomError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn inventory_compares_discovery_with_published_facts_before_reusing_proof() {
        for (size, time, eligible) in [
            (1, "1970-01-01T01:00:00+01:00", true),
            (2, "1970-01-01T00:00:00Z", false),
            (1, "1970-01-01T00:00:00.001Z", false),
        ] {
            let mut w = Walks::new().await;
            let mut file = full(1);
            let proof = file.evidence.as_mut().unwrap();
            proof.size_bytes = size;
            proof.modified_at = time.to_owned();
            w.legacy(file, true).await;
            let first = w.proof().await;
            assert!(first.0.is_some());
            w.legacy(film(1), false).await;
            let expected = if eligible {
                first
            } else {
                (None, Some(w.location))
            };
            assert_eq!(w.proof().await, expected, "size {size}, time {time}");
        }
    }

    #[tokio::test]
    async fn malformed_published_time_is_corrupt_even_when_sizes_disagree() {
        let mut w = Walks::new().await;
        let mut file = full(1);
        let proof = file.evidence.as_mut().unwrap();
        proof.modified_at = "bad-time".to_owned();
        proof.size_bytes = 2;
        w.legacy(file, true).await;
        let id = w.start(ScanScope::Inventory).await;
        let err = w.record(id, vec![film(1)], false).await.unwrap_err();
        assert!(matches!(err, VoomError::Database { .. }), "{err}");
    }

    #[tokio::test]
    async fn inventory_rejects_a_latest_observation_from_another_root() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(full(1), true).await;
        w.tx.commit().await.unwrap();
        let other = seed_second_root(&pool).await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        let original = w.root;
        w.root = other;
        let foreign = w.start(ScanScope::Inventory).await;
        w.record(foreign, vec![film(2)], false).await.unwrap();
        w.finish(foreign).await;
        w.root = original;
        // A later sighting under another root does not supersede this source.
        w.legacy(film(1), false).await;
        sqlx::query("UPDATE inventory_entries SET last_session_id=? WHERE storage_root_id=?")
            .bind(i64::try_from(foreign.0).unwrap())
            .bind(i64::try_from(original.0).unwrap())
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let next = w.start(ScanScope::Inventory).await;
        let err = w.record(next, vec![film(2)], false).await.unwrap_err();
        assert!(matches!(err, VoomError::Database { .. }), "{err}");
    }

    impl Walks {
        async fn selected(&mut self) {
            let id = self
                .start(ScanScope::Verify(film(1).provider_relative_locator))
                .await;
            self.record(id, vec![full(1)], true).await.unwrap();
            self.finish(id).await;
        }

        async fn finish(&mut self, id: ScanSessionId) {
            let prepared = self.prepare(id).await;
            self.repo
                .complete_in_tx(&mut self.tx, prepared)
                .await
                .unwrap();
        }

        async fn rejects_before_replacing(&mut self, damage: &str) {
            sqlx::query(damage)
                .execute(self.tx.raw_conn())
                .await
                .unwrap();
            let id = self.start(ScanScope::Inventory).await;
            let result = self.record(id, vec![film(1)], false).await;
            assert!(
                matches!(result, Err(VoomError::Database { .. })),
                "{damage}: {result:?}"
            );
            let replaced: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM inventory_entries WHERE last_session_id=?",
            )
            .bind(i64::try_from(id.0).unwrap())
            .fetch_one(self.tx.raw_conn())
            .await
            .unwrap();
            assert_eq!(replaced, 0);
        }
    }

    #[tokio::test]
    async fn a_valid_but_superseded_sighting_cannot_stand_in_for_the_latest_one() {
        let mut w = Walks::new().await;
        w.legacy(film(1), false).await;
        w.legacy(full(2), false).await;
        w.rejects_before_replacing(
            "UPDATE inventory_entries SET last_session_id=(SELECT min(id) FROM scan_sessions)",
        )
        .await;
    }

    #[tokio::test]
    async fn inconsistent_selected_verification_is_not_replaced() {
        for damage in [
            "UPDATE scan_sessions SET target_locator='different.mkv'",
            "UPDATE scan_observations SET ordinal=1",
            "UPDATE scan_sessions SET observation_count=2",
            "UPDATE scan_sessions SET root_epoch=2",
            "UPDATE scan_sessions SET requested_at='bad-time'",
            "UPDATE scan_sessions SET status='failed',terminal_reason='failed',started_at=NULL,
             owner_incarnation_id=NULL,location_high_watermark_id=NULL",
            "UPDATE scan_observations SET evidence_json=NULL",
            "UPDATE inventory_entries SET missing=1",
            "UPDATE inventory_entries SET verified_at=NULL",
            "UPDATE inventory_entries SET verified_at='bad-time'",
            "UPDATE inventory_entries SET verified_at='1970-01-01T00:00:01Z'",
            "UPDATE scan_observations SET stability_confirmed_at='bad-time'",
        ] {
            let mut w = Walks::new().await;
            w.selected().await;
            w.rejects_before_replacing(damage).await;
        }
    }

    #[tokio::test]
    async fn an_orphan_outside_the_accepted_batch_invalidates_selected_proof() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.selected().await;
        w.tx.commit().await.unwrap();

        // Simulate existing corruption without weakening the reader's connection.
        let mut writer = pool.acquire().await.unwrap();
        writer.close_on_drop();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *writer)
            .await
            .unwrap();
        let inserted = sqlx::query(
            "INSERT INTO scan_observations (
                scan_session_id, batch_sequence, ordinal, provider_relative_locator,
                provider_object_identity, size_bytes, modified_at, stability_started_at,
                stability_confirmed_at)
             SELECT scan_session_id, 1, 0, 'orphan.mkv', 'orphan', size_bytes, modified_at,
                    stability_started_at, stability_confirmed_at
             FROM scan_observations WHERE provider_relative_locator='film.mkv'",
        )
        .execute(&mut *writer)
        .await
        .unwrap();
        assert_eq!(inserted.rows_affected(), 1);
        writer.close().await.unwrap();

        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        let current = "SELECT last_session_id FROM inventory_entries WHERE provider_relative_locator='film.mkv'";
        let prior: i64 = sqlx::query_scalar(current)
            .fetch_one(w.tx.raw_conn())
            .await
            .unwrap();
        let next = w.start(ScanScope::Inventory).await;
        let err = w.record(next, vec![film(1)], false).await.unwrap_err();
        assert!(matches!(err, VoomError::Database { .. }), "{err}");
        let after: i64 = sqlx::query_scalar(current)
            .fetch_one(w.tx.raw_conn())
            .await
            .unwrap();
        assert_eq!(after, prior);
    }

    #[tokio::test]
    async fn the_selected_target_must_be_the_only_observation_in_its_session() {
        for multi_batch in [false, true] {
            let mut w = Walks::new().await;
            let id = w.start(ScanScope::Full).await;
            if multi_batch {
                w.record(id, vec![observation("other.mkv")], false)
                    .await
                    .unwrap();
                w.record(id, vec![full(1)], true).await.unwrap();
            } else {
                let mut second = observation("other.mkv");
                second.evidence = full(1).evidence;
                w.record(id, vec![full(1), second], true).await.unwrap();
            }
            w.finish(id).await;
            w.rejects_before_replacing(
                "UPDATE scan_sessions SET scope='verify',target_locator='film.mkv'",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn verification_requires_the_root_owner_but_allows_an_earlier_incarnation() {
        let (pool, db) = fresh_pool().await;
        seed_other_node_incarnation(&pool, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").await;
        let mut w = Walks::from_database(pool, db).await;
        w.selected().await;
        w.rejects_before_replacing(
            "UPDATE scan_sessions SET owner_node_id=9000002,
             owner_incarnation_id='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'",
        )
        .await;

        let mut w = Walks::new().await;
        w.selected().await;
        sqlx::raw_sql(
            "INSERT INTO node_incarnations
            (incarnation_id,node_id,status,started_at,last_seen_at,ended_at,end_reason)
            VALUES ('cccccccccccccccccccccccccccccccc',9000001,'superseded',
            '1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:01Z','superseded');
            UPDATE scan_sessions SET owner_incarnation_id='cccccccccccccccccccccccccccccccc';",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        let prior = w.proof().await;
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, prior);
    }

    #[tokio::test]
    async fn a_past_root_epoch_is_valid_history_but_cannot_keep_current_proof() {
        let mut w = Walks::new().await;
        w.selected().await;
        sqlx::query("UPDATE scan_sessions SET root_epoch=0")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
    }

    #[tokio::test]
    async fn accepted_sightings_survive_interruption_in_any_batch_position() {
        for position in 0..3 {
            let mut w = Walks::new().await;
            let id = w.start(ScanScope::Full).await;
            for index in 0..3 {
                let file = if index == position {
                    full(1)
                } else {
                    observation(&format!("{index}.mkv"))
                };
                w.record(id, vec![file], index == position).await.unwrap();
            }
            w.repo
                .terminalize_in_tx(
                    &mut w.tx,
                    id,
                    ScanSessionStatus::Failed,
                    ScanTerminalReason::new("interrupted").unwrap(),
                    T0,
                )
                .await
                .unwrap();
            let prior = w.proof().await;
            assert!(prior.0.is_some());
            w.legacy(film(1), false).await;
            assert_eq!(w.proof().await, prior);
        }
    }

    #[tokio::test]
    async fn the_final_batch_must_link_to_its_predecessor_even_when_the_parent_total_agrees() {
        let (pool, db) = fresh_pool().await;
        remove_batch_update_guard(&pool).await;
        let mut w = Walks::from_database(pool, db).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(1)], false).await.unwrap();
        w.record(id, vec![observation("other.mkv")], false)
            .await
            .unwrap();
        w.finish(id).await;
        sqlx::query("UPDATE scan_sessions SET observation_count=3")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        w.rejects_before_replacing(
            "UPDATE scan_observation_batches SET cumulative_observation_count=3 WHERE sequence=1",
        )
        .await;
    }

    #[tokio::test]
    async fn a_matching_row_cannot_hide_damage_to_the_batch_or_its_frontier() {
        for damage in [
            "UPDATE scan_observations SET ordinal=2 WHERE ordinal=1",
            "DELETE FROM scan_observations WHERE ordinal=1",
            "UPDATE scan_sessions SET next_sequence=3,batch_count=3",
            "UPDATE scan_sessions SET observation_count=4",
            "UPDATE scan_observation_batches SET accepted_at='bad' WHERE sequence=0",
            "UPDATE scan_observation_batches SET cumulative_observation_count=3 WHERE sequence=0",
            "UPDATE scan_observation_batches SET cumulative_observation_count=4 WHERE sequence=1",
        ] {
            let (pool, db) = fresh_pool().await;
            remove_batch_update_guard(&pool).await;
            let mut w = Walks::from_database(pool, db).await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1), observation("other.mkv")], false)
                .await
                .unwrap();
            w.record(id, vec![observation("third.mkv")], false)
                .await
                .unwrap();
            w.finish(id).await;
            // Free the unrelated entry's FK so a missing ordinal can be simulated.
            sqlx::query(
                "DELETE FROM inventory_entries WHERE provider_relative_locator='other.mkv'",
            )
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.rejects_before_replacing(damage).await;
        }
    }

    #[tokio::test]
    async fn indexed_full_observations_require_acceptance_time_processing() {
        for damage in [
            "UPDATE scan_observation_batches SET published_at_acceptance=0",
            "UPDATE scan_observations SET evidence_json=NULL",
        ] {
            let (pool, db) = fresh_pool().await;
            remove_batch_update_guard(&pool).await;
            let mut w = Walks::from_database(pool, db).await;
            w.legacy(full(1), true).await;
            w.rejects_before_replacing(damage).await;
        }
    }

    #[tokio::test]
    async fn a_missing_selected_file_can_reappear_without_regaining_proof() {
        let mut w = Walks::new().await;
        w.selected().await;
        let empty = w.start(ScanScope::Inventory).await;
        w.finish(empty).await;
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.selected().await;
        assert_eq!(
            w.proof().await,
            (Some(crate::repo::common::iso8601(T0).unwrap()), None)
        );
    }

    #[tokio::test]
    async fn matching_instants_preserve_selected_and_inherited_proof_without_renewal() {
        let mut w = Walks::new().await;
        w.selected().await;
        let original = w.proof().await;
        assert!(original.0.is_some());
        let mut incoming = film(1);
        incoming.modified_at = T0.to_offset(time::UtcOffset::from_hms(1, 0, 0).unwrap());
        w.legacy(incoming, false).await;
        assert_eq!(w.proof().await, original);
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, original);
        let mut changed = film(1);
        changed.modified_at += time::Duration::nanoseconds(1);
        w.legacy(changed, false).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
    }

    impl Walks {
        async fn bind_inventory_ticket(&mut self, id: ScanSessionId) {
            let payload = serde_json::json!({
                "workflow_id": "scan-run", "operation": "scan_library", "plan_id": id.to_string(),
                "branch_id": format!("scan-run-{id}"), "node_id": "9000001",
                "rendered_payload": {"operation":"scan_library","scan_session_id":id.to_string(),
                    "source_storage_root_id":self.root,"scope":ScanScope::Inventory}
            });
            sqlx::query(
                "UPDATE tickets SET kind='synthetic.workflow.operation.scan_library',
                     max_attempts=1,payload=? WHERE id=7",
            )
            .bind(payload.to_string())
            .execute(self.tx.raw_conn())
            .await
            .unwrap();
        }

        async fn grouped(&mut self, files: Vec<ScanObservation>) -> ScanSessionId {
            let id = self.start(ScanScope::Inventory).await;
            // Only the future capture path binds a lease. Exercise the storage boundary directly.
            sqlx::raw_sql(
               "INSERT OR IGNORE INTO workers(id,name,kind,status,node_id,registered_at,last_seen_at)
               VALUES(5,'test-worker','remote','active',9000001,'1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
               INSERT OR IGNORE INTO tickets(id,kind,state,priority,payload,attempt,max_attempts,next_eligible_at,created_at,state_changed_at)
               VALUES(7,'scan_library','leased',0,'{}',1,3,'1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
               INSERT OR IGNORE INTO leases(id,ticket_id,worker_id,state,acquired_at,expires_at,last_heartbeat_at,ttl_seconds)
               VALUES(11,7,5,'held','1970-01-01T00:00:00Z','1970-01-01T00:01:00Z','1970-01-01T00:00:00Z',60);",
            )
            .execute(self.tx.raw_conn())
            .await
            .unwrap();
            sqlx::query("UPDATE scan_sessions SET scoped_lease_id=11 WHERE id=?")
                .bind(i64::try_from(id.0).unwrap())
                .execute(self.tx.raw_conn())
                .await
                .unwrap();
            if !files.is_empty() {
                self.record(id, files, false).await.unwrap();
            }
            id
        }

        async fn stage(
            &mut self,
            id: ScanSessionId,
            groups: &[InventoryGroup],
        ) -> Result<(), VoomError> {
            self.repo
                .stage_inventory_groups_in_tx(&mut self.tx, id, groups)
                .await
        }
    }
    fn member(path: &str, kind: Option<&str>) -> InventoryMember {
        let o = observation(path);
        InventoryMember {
            provider_relative_locator: o.provider_relative_locator,
            provider_object_identity: o.provider_object_identity,
            size_bytes: o.size_bytes,
            modified_at: crate::repo::common::iso8601(T0).unwrap(),
            kind: kind.map(str::to_owned),
        }
    }

    fn subtitled(path: &str) -> InventoryGroup {
        InventoryGroup {
            primary: member(path, None),
            sidecars: vec![member("B/film.en.srt", Some("external_subtitle"))],
        }
    }

    impl Walks {
        async fn revision(&mut self, id: ScanSessionId) {
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM inventory_groups WHERE session_id=?")
                    .bind(revision_id(id))
                    .fetch_one(self.tx.raw_conn())
                    .await
                    .unwrap();
            self.publish(id, u64::try_from(count).unwrap())
                .await
                .unwrap();
        }

        async fn clear_references(&mut self) {
            sqlx::query("UPDATE inventory_entries SET membership_session_id=NULL")
                .execute(self.tx.raw_conn())
                .await
                .unwrap();
        }
    }

    impl Walks {
        async fn counted(
            &mut self,
            prepared: crate::repo::scan::sessions::PreparedScanCompletion,
            count: u64,
        ) -> Result<(), VoomError> {
            let result = self
                .repo
                .complete_scoped_in_tx(&mut self.tx, prepared, Some(count))
                .await?;
            assert!(result.retired_location_ids.is_empty());
            Ok(())
        }

        async fn publish(&mut self, id: ScanSessionId, count: u64) -> Result<(), VoomError> {
            let input = self.completion_input(id).await;
            let prepared = self
                .repo
                .prepare_completion_in_tx(&mut self.tx, input)
                .await?;
            self.counted(prepared, count).await
        }

        async fn revisions(&mut self) -> Vec<(i64, String, i64)> {
            sqlx::query_as(
                "SELECT session_id,primary_locator,json_array_length(sidecars_json)
                 FROM inventory_groups ORDER BY session_id,primary_locator",
            )
            .fetch_all(self.tx.raw_conn())
            .await
            .unwrap()
        }

        async fn current(&mut self) -> Vec<Option<i64>> {
            sqlx::query_scalar(
                "SELECT membership_session_id FROM inventory_entries ORDER BY provider_relative_locator",
            )
            .fetch_all(self.tx.raw_conn())
            .await
            .unwrap()
        }
    }

    fn revision_id(id: ScanSessionId) -> i64 {
        i64::try_from(id.0).unwrap()
    }

    #[tokio::test]
    async fn publication_coverage_requires_a_complete_bound_walk_and_explicit_tally() {
        let mut w = Walks::new().await;
        let legacy = w.start(ScanScope::Inventory).await;
        assert!(matches!(
            w.publish(legacy, 0).await,
            Err(VoomError::Conflict(_))
        ));
        w.finish(legacy).await;
        let files = (0..257)
            .map(|i| observation(&format!("{i:03}.mkv")))
            .collect();
        let id = w.grouped(files).await;
        // The later unbound listing still depends on this walk's dispatch.
        w.bind_inventory_ticket(id).await;
        let prepared = w.prepare(id).await;
        assert!(matches!(
            w.repo.complete_in_tx(&mut w.tx, prepared).await,
            Err(VoomError::Conflict(_))
        ));
        let mut input = w.completion_input(id).await;
        input.unread.push(film(1).provider_relative_locator);
        let incomplete = w
            .repo
            .prepare_completion_in_tx(&mut w.tx, input)
            .await
            .unwrap();
        assert!(matches!(
            w.counted(incomplete, 0).await,
            Err(VoomError::Conflict(_))
        ));
        assert!(matches!(
            w.publish(id, 1).await,
            Err(VoomError::Conflict(_))
        ));
        assert!(w.revisions().await.is_empty());
        w.publish(id, 0).await.unwrap();
        assert_eq!(w.current().await, vec![Some(revision_id(id)); 257]);
        assert_eq!(w.revisions().await.len(), 257);
        w.legacy(observation("000.mkv"), false).await;
        assert!(w.current().await.iter().all(Option::is_none));
        assert_eq!(w.revisions().await.len(), 257);
        // The old groups survive, but the latest inventory is unbound.
        w.tx.commit().await.unwrap();
        let page = w.repo.inventory_page(w.root, None, 1).await.unwrap();
        assert!(!page[0].missing);
        assert_eq!(page[0].membership_session_id, None);
    }

    #[tokio::test]
    async fn publication_coverage_cannot_use_a_preparation_that_predates_a_page() {
        for count in [0, 1] {
            let mut w = Walks::new().await;
            let id = w.grouped(vec![film(1)]).await;
            let stale = w.prepare(id).await;
            w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
            assert!(matches!(
                w.counted(stale, count).await,
                Err(VoomError::Conflict(_))
            ));
            assert_eq!(w.current().await, [None]);
            w.publish(id, 1).await.unwrap();
        }
    }

    #[tokio::test]
    async fn publication_overlap_rejects_sidecar_and_singleton_collisions() {
        for (other, shared) in [("C/film.en.mkv", true), ("B/film.en.srt", false)] {
            let mut w = Walks::new().await;
            let id = w.grouped(vec![film(1), observation(other)]).await;
            let mut groups = vec![subtitled("film.mkv")];
            if shared {
                groups.push(subtitled(other));
            }
            w.stage(id, &groups).await.unwrap();
            let result = w.publish(id, u64::try_from(groups.len()).unwrap()).await;
            assert!(matches!(result, Err(VoomError::Conflict(_))), "{result:?}");
            assert_eq!(w.current().await, [None, None]);
            assert_eq!(w.revisions().await.len(), groups.len());
        }
    }

    #[tokio::test]
    async fn publication_damage_precedes_overlap_and_both_requested_counts() {
        for damage in [
            "UPDATE inventory_groups SET sidecars_json=json_set(sidecars_json,
                '$[0].provider_relative_locator','C.mkv') WHERE session_id=1 AND primary_locator='film.mkv'",
            "UPDATE inventory_entries SET membership_session_id=NULL WHERE provider_relative_locator='C.mkv'",
            "UPDATE inventory_entries SET membership_session_id=2 WHERE provider_relative_locator='film.mkv'",
            "DELETE FROM inventory_groups WHERE session_id=1 AND primary_locator='C.mkv'",
            "UPDATE inventory_groups SET sidecars_json='[]' WHERE session_id=2",
            "UPDATE inventory_groups SET sidecars_json=json_set(sidecars_json,'$[0].obsolete',1) WHERE session_id=2",
            "UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=1",
            "UPDATE inventory_entries SET withheld_location_id=NULL WHERE provider_relative_locator='film.mkv'",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let id = w.grouped(vec![film(1), observation("C.mkv")]).await;
            w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
            w.publish(id, 1).await.unwrap();
            let next = w.grouped(vec![film(1), observation("B/film.en.srt")]).await;
            w.stage(next, &[subtitled("film.mkv")]).await.unwrap();
            w.rejects_completion(&pool, next, damage).await;
        }
    }

    #[tokio::test]
    async fn publication_reports_the_decode_location_without_echoing_member_values() {
        let mut w = Walks::new().await;
        let id = w.grouped(vec![film(1)]).await;
        w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
        sqlx::query(
            "UPDATE inventory_groups SET sidecars_json=json_set(
                sidecars_json,'$[0].size_bytes','private-marker')",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        let error = w.publish(id, 1).await.unwrap_err();
        assert!(matches!(error, VoomError::Database { .. }));
        let message = error.to_string();
        assert!(message.contains("line 1 column"), "{message}");
        assert!(!message.contains("private-marker"), "{message}");
    }

    #[tokio::test]
    async fn publication_checks_the_prospective_hold_even_after_a_move() {
        for (omit, damage) in [
            (true, MISSING_VERSION),
            (false, MISSING_VERSION),
            (false, "UPDATE file_locations SET legacy_kind='historical'"),
            (false, "UPDATE file_locations SET legacy_locator='legacy'"),
            (
                false,
                "UPDATE file_locations SET retired_by_scan_session_id=999999",
            ),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            if omit {
                let prior = w.grouped(vec![film(1)]).await;
                w.publish(prior, 0).await.unwrap();
                assert_eq!(w.current().await, [Some(revision_id(prior))]);
            }
            w.move_film("away.mkv").await;
            w.move_film("film.mkv").await;
            let id = if omit {
                w.grouped(vec![]).await
            } else {
                let id = w.grouped(vec![film(1)]).await;
                w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
                id
            };
            // Both omission and changed membership acquire the hold at completion.
            assert_eq!(w.proof().await, (None, None));
            w.prepare(id).await;
            w.tx.commit().await.unwrap();
            let affected = with_check_constraints_disabled(&pool, move |connection| {
                Box::pin(async move {
                    sqlx::query("PRAGMA foreign_keys = OFF")
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query(damage).execute(connection).await
                })
            })
            .await
            .unwrap();
            assert_eq!(affected.rows_affected(), 1);
            let before = references(&pool).await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            for count in [0, 1] {
                let result = w.publish(id, count).await;
                assert!(
                    matches!(result, Err(VoomError::Database { .. })),
                    "{damage}: {result:?}"
                );
            }
            w.assert_rejection(&pool, id, damage, before).await;
        }
    }

    #[tokio::test]
    async fn publication_checks_direct_evidence_without_echoing_an_invalid_role() {
        let mut w = Walks::new().await;
        w.legacy(with_subtitle(), true).await;
        w.legacy(film(2), false).await;
        let id = w.grouped(vec![film(3)]).await;
        sqlx::query(
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.sidecars[0].role','private-role') WHERE scan_session_id=1",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        let error = w.publish(id, 0).await.unwrap_err();
        assert!(matches!(error, VoomError::Database { .. }));
        let message = error.to_string();
        assert!(!message.contains("private-role"), "{message}");
        assert!(message.contains("session 1"), "{message}");
    }

    #[tokio::test]
    async fn publication_atomic_even_if_success_fails_after_installing_singletons() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let id = w.grouped(vec![film(1), observation("old.mkv")]).await;
        w.publish(id, 0).await.unwrap();
        let next = w.grouped(vec![film(1), observation("x.mkv")]).await;
        w.stage(next, &[subtitled("film.mkv")]).await.unwrap();
        let groups = w.revisions().await;
        w.tx.commit().await.unwrap();
        let before = references(&pool).await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TEMP TRIGGER stop_success BEFORE UPDATE OF status ON scan_sessions
             WHEN NEW.status='succeeded' BEGIN SELECT RAISE(ABORT,'stop after coverage'); END",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        let error = w.publish(next, 1).await.unwrap_err();
        assert!(error.to_string().contains("stop after coverage"), "{error}");
        w.tx.commit().await.unwrap();
        assert_eq!(references(&pool).await, before);
        assert_eq!(
            w.repo.get(next).await.unwrap().unwrap().status,
            ScanSessionStatus::Running
        );
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        assert_eq!(w.revisions().await, groups);
    }

    #[tokio::test]
    async fn publication_proof_does_not_infer_a_singleton_from_legacy_listings() {
        let mut w = Walks::new().await;
        w.legacy(with_subtitle(), true).await;
        w.legacy(film(1), false).await;
        assert!(w.proof().await.0.is_some());
        let id = w.grouped(vec![film(1)]).await;
        w.publish(id, 0).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.legacy(film(1), false).await;
    }

    #[tokio::test]
    async fn publication_direct_evidence_must_cover_each_distinct_member_once() {
        for duplicate in [false, true] {
            let mut w = Walks::new().await;
            let mut group = subtitled("film.mkv");
            group
                .sidecars
                .push(member("B/film.fr.srt", Some("external_subtitle")));
            let id = w.grouped(vec![film(1)]).await;
            w.stage(id, std::slice::from_ref(&group)).await.unwrap();
            w.publish(id, 1).await.unwrap();
            let mut direct = with_subtitle();
            let members = &mut direct.evidence.as_mut().unwrap().sidecars;
            let mut second = members[0].clone();
            if !duplicate {
                second.provider_relative_locator = "B/film.fr.srt".to_owned();
            }
            members.insert(0, second);
            w.legacy(direct, true).await;
            let proof = w.proof().await;
            assert!(proof.0.is_some());
            let next = w.grouped(vec![film(1)]).await;
            w.stage(next, &[group]).await.unwrap();
            w.publish(next, 1).await.unwrap();
            assert_eq!(
                w.proof().await,
                if duplicate {
                    (None, Some(w.location))
                } else {
                    proof
                }
            );
        }
    }

    #[tokio::test]
    async fn publication_eligibility_tracks_completion_time_changes_and_moves() {
        let mut w = Walks::new().await;
        w.selected().await;
        let proof = w.proof().await;
        let first = w.grouped(vec![film(1)]).await;
        w.publish(first, 0).await.unwrap();
        assert_eq!(w.proof().await, proof);

        let mut group = subtitled("film.mkv");
        let added = w.grouped(vec![film(1)]).await;
        w.stage(added, std::slice::from_ref(&group)).await.unwrap();
        w.publish(added, 1).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        // A subsequent direct publication with those members supplies real proof.
        w.legacy(with_subtitle(), true).await;
        let verified = w.proof().await;
        assert!(verified.0.is_some());
        group.sidecars[0].modified_at = "1970-01-01T01:00:00+01:00".to_owned();
        let same = w.grouped(vec![film(1)]).await;
        w.stage(same, std::slice::from_ref(&group)).await.unwrap();
        w.publish(same, 1).await.unwrap();
        assert_eq!(w.proof().await, verified);

        group.sidecars[0].modified_at = "1970-01-01T00:00:00.000000001Z".to_owned();
        let changed = w.grouped(vec![film(1)]).await;
        w.stage(changed, &[group]).await.unwrap();
        w.publish(changed, 1).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.move_film("away.mkv").await;
        let removed = w.grouped(vec![film(1)]).await;
        w.publish(removed, 0).await.unwrap();
        assert_eq!(w.proof().await, (None, None));
        let empty = w.grouped(vec![]).await;
        w.publish(empty, 0).await.unwrap();
        assert_eq!(w.current().await, [None]);
        let back = w.grouped(vec![film(1)]).await;
        w.publish(back, 0).await.unwrap();
        assert_eq!(w.proof().await, (None, None));
        let live: i64 =
            sqlx::query_scalar("SELECT count(*) FROM file_locations WHERE retired_at IS NULL")
                .fetch_one(w.tx.raw_conn())
                .await
                .unwrap();
        assert_eq!(live, 1);
    }

    #[tokio::test]
    async fn publication_reassignment_preserves_history_and_ignores_interrupted_staging() {
        let mut w = Walks::new().await;
        let other = "C/film.en.mkv";
        let files = || vec![film(1), observation(other)];
        let first = w.grouped(files()).await;
        w.stage(first, &[subtitled("film.mkv")]).await.unwrap();
        w.publish(first, 1).await.unwrap();
        let alias = w.alias(other).await;
        let direct = w.start(ScanScope::Full).await;
        let other_file = ScanObservation {
            evidence: full(1).evidence,
            ..observation(other)
        };
        w.record(direct, vec![with_subtitle(), other_file], true)
            .await
            .unwrap();
        w.finish(direct).await;
        let partial = w.grouped(files()).await;
        w.stage(partial, &[subtitled(other)]).await.unwrap();
        w.interrupt(partial).await;
        assert!(w.proof().await.0.is_some());
        let next = w.grouped(files()).await;
        w.stage(next, &[subtitled(other)]).await.unwrap();
        assert_eq!(w.current().await, [Some(revision_id(first)); 2]);
        let verified: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM inventory_entries WHERE verified_at IS NOT NULL",
        )
        .fetch_one(w.tx.raw_conn())
        .await
        .unwrap();
        assert_eq!(verified, 2);
        w.publish(next, 1).await.unwrap();
        assert_eq!(w.current().await, [Some(revision_id(next)); 2]);
        let holds: Vec<(Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT verified_at,withheld_location_id FROM inventory_entries ORDER BY provider_relative_locator",
        ).fetch_all(w.tx.raw_conn()).await.unwrap();
        assert_eq!(holds, [(None, Some(alias)), (None, Some(w.location))]);
        assert_eq!(
            w.revisions().await,
            [
                (revision_id(first), other.to_owned(), 0),
                (revision_id(first), "film.mkv".to_owned(), 1),
                (revision_id(partial), other.to_owned(), 1),
                (revision_id(next), other.to_owned(), 1),
                (revision_id(next), "film.mkv".to_owned(), 0),
            ]
        );
        let again = w.grouped(files()).await;
        w.stage(again, &[subtitled(other)]).await.unwrap();
        w.publish(again, 1).await.unwrap();
    }

    #[tokio::test]
    async fn publication_singletons_must_be_readable_as_completed_groups() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let id = w.grouped(vec![observation("A/.VOOM-HELD/film.mkv")]).await;
        w.tx.commit().await.unwrap();
        let before = references(&pool).await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.assert_rejection(&pool, id, "held singleton", before)
            .await;
    }

    #[tokio::test]
    async fn publication_cannot_restore_a_protected_replacement() {
        let mut w = Walks::new().await;
        w.legacy(full(2), false).await;
        for _ in 0..2 {
            let next = w.grouped(vec![film(2)]).await;
            w.publish(next, 0).await.unwrap();
            assert_eq!(w.proof().await, (None, Some(w.location)));
        }
    }

    #[tokio::test]
    async fn publication_rechecks_authority_and_same_count_replacements() {
        for (damage, count) in [
            ("UPDATE scan_sessions SET scoped_lease_id=NULL", 1),
            ("UPDATE scan_sessions SET root_epoch=2", 1),
            ("UPDATE inventory_groups SET sidecars_json='[]'", 1),
            ("UPDATE inventory_groups SET sidecars_json='[]'", 0),
            (
                "UPDATE inventory_groups SET sidecars_json=json_set(sidecars_json,'$[0].provider_relative_locator','B.mkv')",
                1,
            ),
        ] {
            let mut w = Walks::new().await;
            let id = w.grouped(vec![film(1), observation("B.mkv")]).await;
            w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
            let stale = w.prepare(id).await;
            sqlx::query(damage).execute(w.tx.raw_conn()).await.unwrap();
            let result = w.counted(stale, count).await;
            if damage.contains("B.mkv") {
                assert!(matches!(result, Err(VoomError::Conflict(_))), "{result:?}");
            } else {
                assert!(
                    matches!(result, Err(VoomError::Database { .. })),
                    "{result:?}"
                );
            }
            assert_eq!(w.current().await, [None, None]);
        }
    }

    #[tokio::test]
    async fn publication_checks_a_shared_revision_once() {
        async fn work(count: usize) -> usize {
            let mut w = Walks::new().await;
            let files: Vec<_> = (0..count)
                .map(|n| observation(&format!("{n}.mkv")))
                .collect();
            let prior = w.grouped(files.clone()).await;
            w.publish(prior, 0).await.unwrap();
            let next = w.grouped(files).await;
            for start in (0..count).step_by(256) {
                let groups: Vec<_> = (start..(start + 256).min(count))
                    .map(|n| changed_group(&format!("{n}.mkv")))
                    .collect();
                w.stage(next, &groups).await.unwrap();
            }
            let calls = w.count_steps().await;
            w.publish(next, u64::try_from(count).unwrap())
                .await
                .unwrap();
            calls.load(std::sync::atomic::Ordering::Relaxed)
        }

        // Four times the entries and staged groups must not multiply
        // work by both dimensions on the same writer.
        let small = work(128).await;
        let large = work(512).await;
        assert!(large < small * 7, "thousands of steps: {small} -> {large}");
    }

    #[tokio::test]
    async fn inventory_history_completed_later_page() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        // Bundle holds can depend on starts before the latest success,
        // even when there are no entries to trace back through the pages.
        w.add_bundle(None).await;
        for _ in 0..=super::super::COMPLETION_LEDGER_PAGE_SIZE {
            w.grouped(vec![]).await;
            sqlx::query("UPDATE scan_sessions SET status='succeeded',terminal_at=started_at WHERE status='running'")
                .execute(w.tx.raw_conn()).await.unwrap();
        }
        let empty = w.start(ScanScope::Inventory).await;
        w.prepare(empty).await;
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE scan_sessions SET scoped_lease_id=99 WHERE id=1",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_direct_seek_uses_both_bounds() {
        let (pool, _db) = fresh_pool().await;
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!(
            "EXPLAIN QUERY PLAN {}",
            super::super::inventory::DIRECT_SOURCES
        ))
        .bind("[]")
        .fetch_all(&pool)
        .await
        .unwrap();
        // With one row per path per inventory, walking from either end
        // instead of seeking to this interval repeats work at each depth.
        assert!(
            plan.iter().any(|(_, _, _, step)| {
                step.contains("scan_observations_by_locator")
                    && step.contains("provider_relative_locator=?")
                    && step.contains("scan_session_id>?")
                    && step.contains("scan_session_id<?")
            }),
            "{plan:#?}"
        );
    }

    #[tokio::test]
    async fn inventory_history_direct_authority() {
        for sibling_only in [true, false] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let target = if sibling_only {
                "other.mkv"
            } else {
                "film.mkv"
            };
            for _ in 0..2 {
                let mut files = vec![film(1)];
                if sibling_only {
                    files.push(observation(target));
                }
                let id = w.grouped(files).await;
                w.stage(id, &[subtitled(target)]).await.unwrap();
                w.revision(id).await;
            }
            if sibling_only {
                // The new verification ends the film's history. Only the
                // other path consults walk one for direct evidence.
                w.selected().await;
            }
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            if sibling_only {
                sqlx::query("DELETE FROM inventory_groups WHERE session_id=1 AND primary_locator='other.mkv'")
                    .execute(w.tx.raw_conn()).await.unwrap();
            }
            w.rejects_completion(
                &pool,
                empty,
                "UPDATE scan_sessions SET scope='full', scoped_lease_id=NULL WHERE id=1",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_history_completed_authority() {
        for damage in [
            "UPDATE scan_sessions SET scoped_lease_id=99 WHERE id=1",
            "UPDATE scan_sessions SET owner_incarnation_id='cccccccccccccccccccccccccccccccc' WHERE id=1",
            "UPDATE scan_sessions SET root_epoch=2 WHERE id=1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            // With no entries, only the completed revision can expose
            // the broken link. An empty request must still check it.
            let first = w.grouped(vec![]).await;
            w.revision(first).await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_completed_references() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.grouped(vec![film(1)]).await;
        w.revision(first).await;
        // Later verification replaces the sighting, not its completed group.
        w.selected().await;
        let empty = w.start(ScanScope::Inventory).await;
        w.prepare(empty).await;
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE inventory_entries SET membership_session_id=NULL",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_completed_depth() {
        async fn work(depth: usize) -> usize {
            let mut w = Walks::new().await;
            for _ in 0..depth {
                let id = w.grouped(vec![film(1)]).await;
                // Keep real accepted batches without preparing each prefix.
                sqlx::query("INSERT INTO inventory_groups VALUES(?,'film.mkv','[]')")
                    .bind(i64::try_from(id.0).unwrap())
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                sqlx::query("UPDATE inventory_entries SET membership_session_id=last_session_id")
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                sqlx::query("UPDATE scan_sessions SET status='succeeded',terminal_at=started_at WHERE status='running'")
                    .execute(w.tx.raw_conn()).await.unwrap();
            }
            let empty = w.start(ScanScope::Inventory).await;
            w.preparation_work(empty).await
        }

        // A single unchanged primary reaches across many completed pages.
        let small = work(384).await;
        let large = work(1536).await;
        assert!(large < small * 7, "thousands of steps: {small} -> {large}");
    }

    #[tokio::test]
    async fn inventory_history_lost_group_cannot_turn_an_inherited_hold_into_a_new_lookup() {
        for damage in [
            "DELETE FROM inventory_groups WHERE session_id=1",
            "UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=1",
            "UPDATE scan_sessions SET scoped_lease_id=99 WHERE id=1",
            "DELETE FROM scan_observations WHERE scan_session_id=1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            for _ in 0..2 {
                let id = w.grouped(vec![film(1)]).await;
                w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
                w.revision(id).await;
            }
            let empty = w.grouped(vec![]).await;
            // The hold at walk two is inherited. A damaged predecessor
            // cannot supply a change that stops validation at walk two.
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_mixed_walks_validate_the_source() {
        for damage in [
            "UPDATE scan_sessions SET scoped_lease_id=99 WHERE id=1",
            "UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=1",
            "DELETE FROM inventory_groups WHERE session_id=1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let first = w.grouped(vec![film(1)]).await;
            w.stage(first, &[subtitled("film.mkv")]).await.unwrap();
            w.revision(first).await;
            // Clearing the current reference leaves the inherited hold.
            w.legacy(film(1), false).await;
            w.clear_references().await;
            let empty = w.grouped(vec![]).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_mixed_walks_reject_empty_staging() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.grouped(vec![film(1)]).await;
        w.stage(first, &[subtitled("film.mkv")]).await.unwrap();
        w.interrupt(first).await;
        let empty = w.grouped(vec![]).await;
        w.prepare(empty).await;
        // Only successful inventories can have persisted singleton rows.
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE inventory_groups SET sidecars_json='[]' WHERE session_id=1",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_mixed_walks_reject_overlap() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        for _ in 0..2 {
            let id = w.grouped(vec![film(1), observation("C.mkv")]).await;
            w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
            w.revision(id).await;
        }
        let empty = w.grouped(vec![]).await;
        w.prepare(empty).await;
        // A collision in the comparison baseline cannot establish a change.
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE inventory_groups SET sidecars_json=json_set(sidecars_json,
                '$[0].provider_relative_locator','C.mkv') WHERE session_id=1 AND primary_locator='film.mkv'",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_checks_paired_loss_against_the_accepted_batch() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        for _ in 0..2 {
            let id = w.grouped(vec![film(1)]).await;
            w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
            w.revision(id).await;
        }
        let empty = w.grouped(vec![]).await;
        w.prepare(empty).await;
        w.tx.commit().await.unwrap();
        let before = references(&pool).await;

        // No foreign key dangles, but the first batch still declares one film.
        let mut damage = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        for statement in [
            "DELETE FROM inventory_groups WHERE session_id=1",
            "DELETE FROM scan_observations WHERE scan_session_id=1",
        ] {
            let result = sqlx::query(statement)
                .execute(damage.raw_conn())
                .await
                .unwrap();
            assert_eq!(result.rows_affected(), 1);
        }
        damage.commit().await.unwrap();
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.assert_rejection(&pool, empty, "lost historical primary", before)
            .await;
    }

    #[tokio::test]
    async fn inventory_history_distinguishes_omission_from_incomplete_coverage() {
        for damage in [
            r#"UPDATE inventory_groups SET sidecars_json='[["x.nfo","identity-x.nfo",1,"1970-01-01T00:00:00Z","nfo"]]' WHERE session_id=1"#,
            "UPDATE scan_sessions SET observation_count=2 WHERE id=1",
            "INSERT INTO inventory_groups VALUES(1,'orphan.mkv','[]')",
            "DELETE FROM inventory_groups WHERE session_id=1",
            "UPDATE inventory_groups SET primary_locator='orphan.mkv' WHERE session_id=1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            // The first revision genuinely omitted the film. Its other primary
            // must still be covered, even after the next walk clears its pointer.
            let first = w.grouped(vec![observation("other.mkv")]).await;
            w.revision(first).await;
            let second = w.grouped(vec![film(1)]).await;
            w.stage(second, &[subtitled("film.mkv")]).await.unwrap();
            w.revision(second).await;
            let empty = w.grouped(vec![]).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_lost_binding_cannot_hide_a_sibling_group() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.grouped(vec![film(1)]).await;
        w.revision(first).await;
        let second = w.grouped(vec![film(1), observation("other.mkv")]).await;
        w.revision(second).await;
        // Verification stops the film's history. Only the other path
        // consults walk one, where that path was genuinely absent.
        w.selected().await;
        let empty = w.grouped(vec![]).await;
        w.prepare(empty).await;
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=1",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_legacy_source_cannot_have_groups_on_sibling_paths() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, vec![film(1), observation("other.mkv")], false)
            .await
            .unwrap();
        w.finish(first).await;
        // Only other.mkv still names the older inventory as its source.
        let latest = w.start(ScanScope::Inventory).await;
        w.finish(latest).await;
        w.selected().await;
        let empty = w.grouped(vec![]).await;
        w.prepare(empty).await;
        w.rejects_completion(
            &pool,
            empty,
            "INSERT INTO inventory_groups VALUES(1,'film.mkv','[]')",
        )
        .await;
    }

    impl Walks {
        async fn count_steps(&mut self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
            use std::sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            };

            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            self.tx
                .raw_conn()
                .lock_handle()
                .await
                .unwrap()
                .set_progress_handler(1000, move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    true
                });
            calls
        }

        async fn preparation_work(&mut self, empty: ScanSessionId) -> usize {
            let calls = self.count_steps().await;
            self.prepare(empty).await;
            calls.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    #[tokio::test]
    async fn completion_ledger_first_pages_decode_even_the_lowest_positions() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let id = w.start(ScanScope::Inventory).await;
        let session = w.repo.get_in_tx(&mut w.tx, id).await.unwrap().unwrap();
        w.tx.commit().await.unwrap();
        remove_batch_parent_frontier_guard(&pool).await;
        // A sentinel lower bound can hide both rows on an apparently
        // empty walk. Exercise each reader before the distribution check.
        with_check_constraints_disabled(&pool, move |conn| {
            Box::pin(async move {
                sqlx::query(
                    "INSERT INTO scan_observation_batches
                       (scan_session_id,sequence,request_hash,observation_count,accepted_at,
                        cumulative_observation_count,published_at_acceptance)
                     VALUES (?, ?, printf('%064x',0), 1, '1970-01-01T00:00:00Z', 1, 1)",
                )
                .bind(i64::try_from(id.0).unwrap())
                .bind(i64::MIN)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO scan_observations
                       (scan_session_id,batch_sequence,ordinal,provider_relative_locator,
                        provider_object_identity,size_bytes,modified_at,stability_started_at,
                        stability_confirmed_at)
                     SELECT scan_session_id,sequence,?,'film.mkv','id',1,
                            accepted_at,accepted_at,accepted_at
                     FROM scan_observation_batches",
                )
                .bind(i64::MIN)
                .execute(conn)
                .await
            })
        })
        .await
        .unwrap();

        let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
        assert!(matches!(
            super::super::validate_completion_batches_in_tx(&mut tx, &session).await,
            Err(VoomError::Database { .. })
        ));
        assert!(matches!(
            super::super::validate_completion_observations_in_tx(&mut tx, &session, None).await,
            Err(VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn inventory_history_wide_ledger_seeks_past_validated_pages() {
        async fn work(count: i64) -> usize {
            let (pool, db) = fresh_pool().await;
            remove_batch_parent_frontier_guard(&pool).await;
            let mut w = Walks::from_database(pool, db).await;
            let id = w.start(ScanScope::Inventory).await;
            let key = i64::try_from(id.0).unwrap();
            // One accepted observation per batch exercises both cursors.
            sqlx::query(
                "WITH RECURSIVE batches(n) AS (
                     SELECT 0 UNION ALL SELECT n+1 FROM batches WHERE n+1<?
                 )
                 INSERT INTO scan_observation_batches
                    (scan_session_id,sequence,previous_sequence,request_hash,observation_count,
                     accepted_at,cumulative_observation_count,published_at_acceptance)
                 SELECT ?,n,nullif(n,0)-1,printf('%064x',n),1,'1970-01-01T00:00:00Z',n+1,1
                 FROM batches ORDER BY n",
            )
            .bind(count)
            .bind(key)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO scan_observations
                     (scan_session_id,batch_sequence,ordinal,provider_relative_locator,
                      provider_object_identity,size_bytes,modified_at,stability_started_at,
                      stability_confirmed_at)
                 SELECT scan_session_id,sequence,0,sequence || '.mkv','id',1,
                        accepted_at,accepted_at,accepted_at
                 FROM scan_observation_batches WHERE scan_session_id=?",
            )
            .bind(key)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            sqlx::query(
                "UPDATE scan_sessions SET batch_count=?1,next_sequence=?1,observation_count=?1
                 WHERE id=?2",
            )
            .bind(count)
            .bind(key)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            let session = w.repo.get_in_tx(&mut w.tx, id).await.unwrap().unwrap();
            let calls = w.count_steps().await;
            super::super::validate_completion_ledger_in_tx(&mut w.tx, &session, None)
                .await
                .unwrap();
            calls.load(std::sync::atomic::Ordering::Relaxed)
        }

        // Rewalking every earlier page while holding the writer grows
        // quadratically, even when each grouped ledger is read only once.
        let small = work(8192).await;
        let large = work(32768).await;
        assert!(large < small * 7, "thousands of steps: {small} -> {large}");
    }

    // Totals 3,2,3,6,7 make sequence 2 locally plausible after sequence 1,
    // but leave only two predecessors when sequence 0 already had three.
    const OVERLAPPING_BATCHES: &str = "UPDATE scan_observation_batches
         SET cumulative_observation_count=cumulative_observation_count-2
         WHERE scan_session_id=1 AND sequence IN (1,2)";

    fn changed_group(path: &str) -> InventoryGroup {
        InventoryGroup {
            primary: member(path, None),
            sidecars: vec![member(&format!("{path}.srt"), Some("external_subtitle"))],
        }
    }

    #[tokio::test]
    async fn inventory_history_batch_gap_direct() {
        for (first, last) in [("a", "e"), ("e", "a")] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            // Pre-index full observations have no entries or proof, but
            // still supply the direct observations for the two changes.
            let source = w.start(ScanScope::Full).await;
            for (sequence, paths) in [(0, "abc"), (1, "d"), (2, "e"), (3, "f"), (4, "g")] {
                let files = paths.chars().map(|c| observation(&c.to_string())).collect();
                w.repo
                    .accepted_batch_in_tx(&mut w.tx, batch(source, sequence, 'a', files))
                    .await
                    .unwrap();
            }
            w.finish(source).await;

            // The endpoints arrive on different pages in either order.
            let mut files = vec![observation(first)];
            files.extend(
                (1..super::super::COMPLETION_LEDGER_PAGE_SIZE)
                    .map(|i| observation(&format!("gap-{i}"))),
            );
            let id = w.grouped(files).await;
            w.record(id, vec![observation(last)], false).await.unwrap();
            w.stage(id, &[changed_group(first), changed_group(last)])
                .await
                .unwrap();
            w.revision(id).await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, OVERLAPPING_BATCHES)
                .await;
        }
    }

    #[tokio::test]
    async fn inventory_history_batch_gap_staged() {
        for damage in [
            "UPDATE scan_observation_batches SET observation_count=2 WHERE scan_session_id=1 AND sequence=1",
            "UPDATE scan_observation_batches SET accepted_at='bad' WHERE scan_session_id=1 AND sequence=1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let source = w.grouped(vec![observation("other.mkv")]).await;
            w.record(source, vec![film(1)], false).await.unwrap();
            w.record(source, vec![observation("last.mkv")], false)
                .await
                .unwrap();
            w.stage(source, &[subtitled("film.mkv")]).await.unwrap();
            w.interrupt(source).await;
            // Only the stage still refers to the middle batch.
            w.selected().await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_batch_gap_mixed() {
        for (first, third) in [("film.mkv", "other"), ("other", "film.mkv")] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let source = w
                .grouped(vec![observation(first), observation("b"), observation("c")])
                .await;
            for path in ["d", third, "f", "g"] {
                w.record(source, vec![observation(path)], false)
                    .await
                    .unwrap();
            }
            // Put the only staged endpoint of this gap on page two.
            let paths: Vec<_> = (0..super::super::COMPLETION_LEDGER_PAGE_SIZE)
                .map(|i| format!("0-{i}.mkv"))
                .collect();
            let page = paths.iter().map(|p| observation(p)).collect();
            w.record(source, page, false).await.unwrap();
            let groups: Vec<_> = paths.iter().map(|p| changed_group(p)).collect();
            w.stage(source, &groups).await.unwrap();
            w.stage(source, &[subtitled("film.mkv")]).await.unwrap();
            w.interrupt(source).await;
            w.selected().await;

            // Stop inheritance for all other paths. Only comparing the
            // staged film with the ordinary source for "other" reveals the gap.
            let replaced = ["b", "c", "d", "f", "g"];
            let id = w.grouped(replaced.map(observation).to_vec()).await;
            w.stage(id, &replaced.map(changed_group)).await.unwrap();
            w.revision(id).await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, OVERLAPPING_BATCHES)
                .await;
        }
    }

    #[tokio::test]
    async fn inventory_history_interrupted_sibling() {
        for damage in [
            "UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=1",
            "UPDATE inventory_groups SET sidecars_json='[]' WHERE session_id=1",
            "UPDATE inventory_groups SET primary_locator='orphan.mkv' WHERE session_id=1",
            "UPDATE scan_observations SET batch_sequence=2 WHERE scan_session_id=1 AND provider_relative_locator='film.mkv'",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let first = w.grouped(vec![observation("other.mkv")]).await;
            w.record(first, vec![film(1)], false).await.unwrap();
            w.stage(first, &[subtitled("film.mkv")]).await.unwrap();
            w.interrupt(first).await;
            // Only other.mkv still consults the interrupted walk. Its
            // missing group is legitimate, but the film's stage must be sound.
            w.selected().await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_bundle_start_checks_interrupted_predecessor() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.add_bundle(None).await;
        let first = w.grouped(vec![film(1)]).await;
        w.stage(first, &[subtitled("film.mkv")]).await.unwrap();
        w.interrupt(first).await;
        // The first completed group ends inheritance. The primary index
        // still uses the interrupted listing to date the active hold.
        let next = w.grouped(vec![film(1)]).await;
        w.stage(next, &[subtitled("film.mkv")]).await.unwrap();
        w.revision(next).await;
        let empty = w.start(ScanScope::Inventory).await;
        w.prepare(empty).await;
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE scan_sessions SET scoped_lease_id=NULL WHERE id=1",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_mixed_depth() {
        async fn work(depth: usize, verified: bool) -> usize {
            let mut w = Walks::new().await;
            if verified {
                w.selected().await;
            }
            for step in 0..depth {
                if step % 2 == 0 {
                    let id = w.start(ScanScope::Inventory).await;
                    w.record(id, vec![film(1)], false).await.unwrap();
                    w.clear_references().await;
                } else {
                    let id = w.grouped(vec![film(1)]).await;
                    sqlx::query("INSERT INTO inventory_groups VALUES(?,'film.mkv','[]')")
                        .bind(i64::try_from(id.0).unwrap())
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                    sqlx::query(
                        "UPDATE inventory_entries SET membership_session_id=last_session_id",
                    )
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                }
                // Seed success without validating every prefix during setup.
                sqlx::query("UPDATE scan_sessions SET status='succeeded',terminal_at=started_at WHERE status='running'")
                    .execute(w.tx.raw_conn()).await.unwrap();
            }
            let empty = w.start(ScanScope::Inventory).await;
            w.preparation_work(empty).await
        }

        // Legacy predecessors leave the direct search open at the lower
        // end. Neither absence nor the same direct hit needs a rescan.
        for verified in [false, true] {
            let small = work(384, verified).await;
            let large = work(1536, verified).await;
            assert!(large < small * 7, "thousands of steps: {small} -> {large}");
        }
    }

    #[tokio::test]
    async fn inventory_history_direct_members_are_one_to_one_in_any_order() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let mut group = subtitled("film.mkv");
        group
            .sidecars
            .push(member("B/film.fr.srt", Some("external_subtitle")));
        let first = w.grouped(vec![film(1)]).await;
        w.stage(first, std::slice::from_ref(&group)).await.unwrap();
        w.revision(first).await;

        let mut direct = with_subtitle();
        let members = &mut direct.evidence.as_mut().unwrap().sidecars;
        let mut second = members[0].clone();
        second.provider_relative_locator = "B/film.fr.srt".to_owned();
        members.insert(0, second);
        w.legacy(direct, true).await;
        let same = w.grouped(vec![film(1)]).await;
        w.stage(same, &[group]).await.unwrap();
        w.revision(same).await;
        assert!(w.proof().await.0.is_some());
        let empty = w.start(ScanScope::Inventory).await;
        w.prepare(empty).await;
        // Substituting the English subtitle twice leaves no proof for French.
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
              '$.sidecars[0].provider_relative_locator','B/film.en.srt') WHERE scan_session_id=2",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_seeks_past_interrupted_walks_once_per_shared_source() {
        async fn work(count: usize) -> usize {
            let mut w = Walks::new().await;
            for _ in 0..count {
                let interrupted = w.start(ScanScope::Inventory).await;
                w.interrupt(interrupted).await;
            }
            let grouped = w.grouped(vec![]).await;
            let files: Vec<_> = (0..count)
                .map(|n| observation(&format!("{n}.mkv")))
                .collect();
            for page in files.chunks(1000) {
                w.record(grouped, page.to_vec(), false).await.unwrap();
            }
            w.revision(grouped).await;
            let empty = w.start(ScanScope::Inventory).await;
            w.preparation_work(empty).await
        }

        // A first successful listing has no predecessor. Rediscovering
        // that absence for each primary multiplies history depth by width.
        let small = work(512).await;
        let large = work(2048).await;
        assert!(large < small * 7, "thousands of steps: {small} -> {large}");
    }

    #[tokio::test]
    async fn inventory_history_checks_each_shared_revision_once() {
        async fn work(count: usize, legacy_first: bool) -> usize {
            let mut w = Walks::new().await;
            for legacy in [legacy_first, false] {
                let files = (0..count)
                    .map(|n| observation(&format!("{n}.mkv")))
                    .collect();
                if legacy {
                    let id = w.start(ScanScope::Inventory).await;
                    w.record(id, files, false).await.unwrap();
                    w.finish(id).await;
                } else {
                    let id = w.grouped(files).await;
                    w.revision(id).await;
                }
            }
            let empty = w.grouped(vec![]).await;
            w.preparation_work(empty).await
        }

        // Four times as many primaries share the same pair of walks.
        // Rechecking each ledger for every primary would cost about 16x.
        for legacy in [false, true] {
            let small = work(128, legacy).await;
            let large = work(512, legacy).await;
            assert!(large < small * 7, "thousands of steps: {small} -> {large}");
        }
    }

    fn with_subtitle() -> ScanObservation {
        let mut file = full(1);
        file.evidence
            .as_mut()
            .unwrap()
            .sidecars
            .push(voom_core::ScanSidecarEvidence {
                provider_relative_locator: "B/film.en.srt".to_owned(),
                role: "external_subtitle".to_owned(),
                size_bytes: 1,
                blake3_hex: "f".repeat(64),
            });
        file
    }

    #[tokio::test]
    async fn inventory_history_direct_evidence_checks_metadata_beyond_the_last_hold_lookup() {
        for damage in [
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.modified_at','bad-time') WHERE scan_session_id=1",
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.size_bytes',json('9223372036854775808')) WHERE scan_session_id=1",
            // Serde can read both arrays as structs, but SQLite needs
            // named fields to find the sidecars and their locators.
            "UPDATE scan_observations SET evidence_json=json_array(
                json_extract(evidence_json,'$.content_hash'),1,
                json_extract(evidence_json,'$.modified_at'),NULL,
                json_extract(evidence_json,'$.sidecars'),json('{}'),NULL)
                WHERE scan_session_id=1",
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.sidecars[0]',json_array('B/film.en.srt','external_subtitle',
                lower(hex(zeroblob(32))),1)) WHERE scan_session_id=1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(with_subtitle(), true).await;
            // The new listing acquired a fresh hold. The previous proof
            // is consulted only for its membership, outside that hold chain.
            w.legacy(film(2), false).await;
            let id = w.grouped(vec![film(3)]).await;
            w.revision(id).await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_changed_membership_cannot_hide_an_epoch_reversal() {
        for earlier in [ScanScope::Inventory, ScanScope::Full] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            // A change ends inheritance at walk two. The start of the
            // direct sighting or baseline still predates that listing.
            if earlier == ScanScope::Full {
                w.legacy(with_subtitle(), true).await;
            } else {
                let first = w.grouped(vec![film(1)]).await;
                w.stage(first, &[subtitled("film.mkv")]).await.unwrap();
                w.revision(first).await;
            }
            let id = w.grouped(vec![film(1)]).await;
            w.revision(id).await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(
                &pool,
                empty,
                "UPDATE scan_sessions SET root_epoch=0 WHERE id=2",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_history_interrupted_comparison_starts() {
        const REVERSAL: &str =
            "UPDATE scan_sessions SET root_epoch=0 WHERE id=1 OR (id>2 AND status<>'running')";
        for (baseline, stages, damage) in [
            (true, 1, REVERSAL),
            (true, 2, REVERSAL),
            // No previous success or bundle to bring the interrupted
            // sighting back into scope if the ordinary comparison loses it.
            (false, 1, "UPDATE scan_sessions SET root_epoch=0 WHERE id=2"),
            (
                false,
                1,
                "UPDATE scan_sessions SET started_at=NULL, owner_incarnation_id=NULL,
                location_high_watermark_id=NULL, next_sequence=0, batch_count=0,
                observation_count=0 WHERE id=1",
            ),
            // Intact counts and no earlier watermark isolate the start binding.
            (
                false,
                1,
                "UPDATE scan_sessions SET started_at=NULL, owner_incarnation_id=NULL,
                location_high_watermark_id=NULL WHERE id=1",
            ),
            // Walk 2 is now visible only through its stage in the ledger.
            (
                true,
                2,
                "UPDATE scan_sessions SET status='cancelled', started_at=NULL,
                owner_incarnation_id=NULL, location_high_watermark_id=NULL WHERE id=2",
            ),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            if baseline {
                w.legacy(film(2), false).await;
            }
            for _ in 0..stages {
                let id = w.grouped(vec![film(1)]).await;
                w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
                w.interrupt(id).await;
            }
            let id = w.grouped(vec![film(1)]).await;
            w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
            w.revision(id).await;
            if stages == 2 {
                let cancelled = w
                    .repo
                    .insert_scoped_in_tx(&mut w.tx, new_session(w.root), &ScanScope::Inventory)
                    .await
                    .unwrap();
                w.repo
                    .terminalize_in_tx(
                        &mut w.tx,
                        cancelled.id,
                        ScanSessionStatus::Cancelled,
                        ScanTerminalReason::new("cancelled").unwrap(),
                        T0,
                    )
                    .await
                    .unwrap();
            }
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_interrupted_comparison_starts_before_staging() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        // No stage brings the first sighting into the group ledger.
        // The next listing changes, so inheritance stops there too.
        let first = w.grouped(vec![film(1)]).await;
        w.interrupt(first).await;
        let next = w.grouped(vec![film(1)]).await;
        w.stage(next, &[subtitled("film.mkv")]).await.unwrap();
        w.revision(next).await;
        let empty = w.start(ScanScope::Inventory).await;
        w.prepare(empty).await;
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE scan_sessions SET started_at=NULL, owner_incarnation_id=NULL,
                location_high_watermark_id=NULL WHERE id=1",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_damage_in_direct_sidecars_is_not_a_membership_change() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(with_subtitle(), true).await;
        let id = w.grouped(vec![film(1)]).await;
        w.revision(id).await;
        let empty = w.start(ScanScope::Inventory).await;
        w.prepare(empty).await;
        w.rejects_completion(
            &pool,
            empty,
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.sidecars[0].provider_relative_locator','../bad.srt') WHERE scan_session_id=1",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_history_verification_requires_unchanged_membership() {
        for damage in [
            "UPDATE inventory_entries SET verified_at='1970-01-01T00:00:00Z',withheld_location_id=NULL",
            "UPDATE inventory_entries SET membership_session_id=NULL",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.selected().await;
            let same = w.grouped(vec![film(1)]).await;
            w.revision(same).await;
            assert!(w.proof().await.0.is_some());
            let changed = w.grouped(vec![film(1)]).await;
            w.stage(changed, &[subtitled("film.mkv")]).await.unwrap();
            w.revision(changed).await;
            if damage.contains("membership_session_id") {
                // A later verification leaves the completed group current.
                w.selected().await;
            }
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(&pool, empty, damage).await;
        }
    }

    #[tokio::test]
    async fn inventory_history_direct_observation() {
        let verify = ScanScope::Verify(film(1).provider_relative_locator);
        for (scope, damage) in [
            (None, None),
            (Some(ScanScope::Full), None),
            (
                Some(verify.clone()),
                Some("UPDATE scan_observations SET evidence_json=NULL WHERE scan_session_id=1"),
            ),
            (
                Some(verify),
                Some(
                    "UPDATE scan_observation_batches SET accepted_at='bad-time' WHERE scan_session_id=1",
                ),
            ),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let selected = matches!(scope, Some(ScanScope::Verify(_)));
            if let Some(scope) = scope {
                let id = w.start(scope).await;
                let file = if selected { with_subtitle() } else { film(1) };
                w.record(id, vec![file], selected).await.unwrap();
                w.finish(id).await;
            }
            // Size changes stop the hold chain, but the earlier direct
            // observation still participates in the sidecar comparison.
            w.legacy(film(2), false).await;
            let id = w.grouped(vec![film(3)]).await;
            w.revision(id).await;
            // There is no direct observation after this revision. Reaching
            // the revision itself must search the earlier interval afresh.
            let later = w.grouped(vec![film(3)]).await;
            w.revision(later).await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            if let Some(damage) = damage {
                w.rejects_completion(&pool, empty, damage).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_history_omission_witness() {
        for latest_grouped in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(observation("other.mkv"), false).await;
            let witness = w.grouped(vec![film(1)]).await;
            w.revision(witness).await;
            if latest_grouped {
                let latest = w.grouped(vec![film(1)]).await;
                w.revision(latest).await;
            } else {
                let latest = w.start(ScanScope::Inventory).await;
                w.finish(latest).await;
                w.clear_references().await;
            }
            // Only the first omission of other.mkv still needs walk two.
            w.selected().await;
            let empty = w.start(ScanScope::Inventory).await;
            w.prepare(empty).await;
            w.rejects_completion(
                &pool,
                empty,
                "DELETE FROM inventory_groups WHERE session_id=2",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn staging_requires_bound_running_inventory() {
        let mut w = Walks::new().await;
        let groups = [subtitled("film.mkv")];
        for scope in [ScanScope::Full, ScanScope::Inventory] {
            let id = w.start(scope).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            assert!(matches!(
                w.stage(id, &groups).await,
                Err(VoomError::Conflict(_))
            ));
            w.finish(id).await;
        }
        let id = w.grouped(vec![film(1)]).await;
        w.repo
            .terminalize_in_tx(
                &mut w.tx,
                id,
                ScanSessionStatus::Failed,
                ScanTerminalReason::new("interrupted").unwrap(),
                T0,
            )
            .await
            .unwrap();
        assert!(matches!(
            w.stage(id, &groups).await,
            Err(VoomError::Conflict(_))
        ));

        // Even a reference satisfying the foreign key must decode before status classification.
        sqlx::raw_sql(
            "UPDATE scan_sessions SET scoped_lease_id=NULL;
            UPDATE leases SET id=-1 WHERE id=11;
            UPDATE scan_sessions SET scoped_lease_id=-1 WHERE status='failed'",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        assert!(matches!(
            w.stage(id, &groups).await,
            Err(VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn staging_matches_the_recorded_primary() {
        let mut w = Walks::new().await;
        let id = w.grouped(vec![film(1)]).await;
        let good = subtitled("film.mkv");
        for fault in 0..5 {
            let mut bad = good.clone();
            match fault {
                0 => bad.primary = member("other.mkv", None),
                1 => bad.primary.size_bytes += 1,
                2 => bad.primary.provider_object_identity.push('x'),
                3 => {
                    bad.primary.modified_at =
                        crate::repo::common::iso8601(T0 + time::Duration::nanoseconds(1)).unwrap();
                }
                _ => bad.sidecars.clear(),
            }
            assert!(
                matches!(w.stage(id, &[bad]).await, Err(VoomError::Conflict(_))),
                "fault {fault}"
            );
        }
        for fault in 0..8 {
            let mut bad = good.clone();
            match fault {
                0 => bad.primary.kind = Some("poster".to_owned()),
                1 => bad.sidecars[0].kind = Some("invalid".to_owned()),
                2 => bad.sidecars[0].modified_at = "bad".to_owned(),
                3 => bad.sidecars[0].provider_object_identity.clear(),
                4 => bad.sidecars[0].size_bytes = u64::MAX,
                5 => bad.sidecars[0] = member("film.mkv", Some("nfo")),
                6 => bad.sidecars.push(member("A/film.nfo", Some("nfo"))),
                _ => bad.sidecars[0] = member(".voom-held/film.nfo", Some("nfo")),
            }
            assert!(
                matches!(w.stage(id, &[bad]).await, Err(VoomError::Config(_))),
                "fault {fault}"
            );
        }
        w.stage(id, &[good]).await.unwrap();
    }

    #[tokio::test]
    async fn staging_keeps_typed_sidecars_but_confers_no_membership() {
        let mut w = Walks::new().await;
        let id = w.grouped(vec![film(1)]).await;
        let proof = w.proof().await;
        let mut group = subtitled("film.mkv");
        group.primary.modified_at =
            crate::repo::common::iso8601(T0.to_offset(time::UtcOffset::from_hms(1, 0, 0).unwrap()))
                .unwrap();
        group.sidecars = [
            "external_audio",
            "external_subtitle",
            "nfo",
            "poster",
            "trailer",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, role)| member(&format!("other/{i}"), Some(role)))
        .collect();
        w.stage(id, std::slice::from_ref(&group)).await.unwrap();
        w.repo
            .terminalize_in_tx(
                &mut w.tx,
                id,
                ScanSessionStatus::Failed,
                ScanTerminalReason::new("interrupted").unwrap(),
                T0,
            )
            .await
            .unwrap();
        let (json, current): (String, Option<i64>) = sqlx::query_as(
            "SELECT g.sidecars_json, i.membership_session_id FROM inventory_groups g
             JOIN inventory_entries i ON i.last_session_id=g.session_id
             AND i.provider_relative_locator=g.primary_locator",
        )
        .fetch_one(w.tx.raw_conn())
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<InventoryMember>>(&json).unwrap(),
            group.sidecars
        );
        assert_eq!(current, None);
        assert_eq!(w.proof().await, proof);
    }

    #[tokio::test]
    async fn staging_bounds() {
        let mut w = Walks::new().await;
        let paths: Vec<_> = (0..257).map(|i| format!("{i}.mkv")).collect();
        let id = w
            .grouped(paths.iter().map(|path| observation(path)).collect())
            .await;
        let mut groups: Vec<_> = paths
            .iter()
            .map(|path| InventoryGroup {
                primary: member(path, None),
                sidecars: vec![member(&format!("{path}.nfo"), Some("nfo"))],
            })
            .collect();
        assert!(matches!(
            w.stage(id, &[]).await,
            Err(VoomError::Conflict(_))
        ));
        assert!(matches!(
            w.stage(id, &groups).await,
            Err(VoomError::Conflict(_))
        ));
        groups[0].sidecars = (0..65)
            .map(|i| member(&format!("{i:02}.nfo"), Some("nfo")))
            .collect();
        assert!(matches!(
            w.stage(id, &groups[..1]).await,
            Err(VoomError::Config(_))
        ));
        groups[0].sidecars.pop();
        w.stage(id, &groups[..256]).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM inventory_groups")
                .fetch_one(w.tx.raw_conn())
                .await
                .unwrap(),
            256
        );
    }

    #[tokio::test]
    async fn staging_rejects_progress_beyond_the_last_accepted_batch() {
        let mut w = Walks::new().await;
        let id = w.grouped(vec![film(1)]).await;
        // Two observations would fit in one batch, but only one was accepted.
        sqlx::query("UPDATE scan_sessions SET observation_count=2")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let result = w.stage(id, &[subtitled("film.mkv")]).await;
        assert!(
            matches!(result, Err(VoomError::Database { .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn staging_checks_progress_on_both_sides_of_an_earlier_batch() {
        let (pool, db) = fresh_pool().await;
        remove_batch_update_guard(&pool).await;
        let mut w = Walks::from_database(pool, db).await;
        let id = w.grouped(vec![observation("first.mkv")]).await;
        w.record(id, vec![film(1)], false).await.unwrap();
        w.record(id, vec![observation("last.mkv")], false)
            .await
            .unwrap();
        let group = subtitled("film.mkv");
        // A total of one leaves nothing for the first batch, three nothing for the last.
        for total in [1, 3, 2] {
            sqlx::query("UPDATE scan_observation_batches SET cumulative_observation_count=? WHERE sequence=1")
                .bind(total).execute(w.tx.raw_conn()).await.unwrap();
            let result = w.stage(id, std::slice::from_ref(&group)).await;
            if total == 2 {
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(VoomError::Database { .. })),
                    "{total}: {result:?}"
                );
            }
        }
        let mut last = subtitled("last.mkv");
        last.sidecars[0] = member("last.nfo", Some("nfo"));
        w.stage(id, &[last]).await.unwrap();
    }

    #[tokio::test]
    async fn staging_rejects_corrupt_rows_before_conflict() {
        for damage in [
            "UPDATE scan_sessions SET observation_count=2",
            "UPDATE scan_observations SET ordinal=1",
            "UPDATE scan_observations SET modified_at='bad'",
            "UPDATE scan_observation_batches SET published_at_acceptance=0",
            "UPDATE inventory_groups SET sidecars_json='[]'",
            "UPDATE inventory_groups SET sidecars_json='[{}]'",
            r#"UPDATE inventory_groups SET sidecars_json='[["x.nfo","identity-x.nfo",1,"1970-01-01T00:00:00Z","nfo"]]'"#,
        ] {
            let (pool, db) = fresh_pool().await;
            remove_batch_update_guard(&pool).await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let id = w.grouped(vec![film(1)]).await;
            let mut group = subtitled("film.mkv");
            w.stage(id, std::slice::from_ref(&group)).await.unwrap();
            w.tx.commit().await.unwrap();
            assert_eq!(
                sqlx::query(damage)
                    .execute(&pool)
                    .await
                    .unwrap()
                    .rows_affected(),
                1
            );
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            group.primary.size_bytes += 1;
            let result = w.stage(id, &[group]).await;
            assert!(
                matches!(result, Err(VoomError::Database { .. })),
                "{damage}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn staging_page_rollback_survives_outer_commit() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let id = w
            .grouped(vec![film(1), observation("x.mkv"), observation("y.mkv")])
            .await;
        let first = subtitled("film.mkv");
        w.stage(id, std::slice::from_ref(&first)).await.unwrap();
        let mut next = subtitled("x.mkv");
        next.sidecars[0] = member("x.nfo", Some("nfo"));
        let mut mismatch = first.clone();
        mismatch.primary = member("y.mkv", None);
        mismatch.primary.size_bytes += 1;
        for bad in [first, next.clone(), mismatch] {
            assert!(matches!(
                w.stage(id, &[next.clone(), bad]).await,
                Err(VoomError::Conflict(_))
            ));
        }
        w.tx.commit().await.unwrap();
        let paths: Vec<String> = sqlx::query_scalar("SELECT primary_locator FROM inventory_groups")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(paths, ["film.mkv"]);
    }

    #[tokio::test]
    async fn staging_obeys_caller_rollback() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let id = w.grouped(vec![film(1)]).await;
        w.tx.commit().await.unwrap();
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.stage(id, &[subtitled("film.mkv")]).await.unwrap();
        w.tx.rollback().await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM inventory_groups")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
    }

    impl Walks {
        async fn rejects_completion(
            self,
            pool: &sqlx::SqlitePool,
            id: ScanSessionId,
            damage: &str,
        ) {
            let mut w = self;
            w.tx.commit().await.unwrap();
            if damage.starts_with("UPDATE scan_observation_batches") {
                remove_batch_update_guard(pool).await;
            }
            // Simulate a damaged link without weakening the reader's connection.
            let mut writer = pool.acquire().await.unwrap();
            writer.close_on_drop();
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *writer)
                .await
                .unwrap();
            assert!(
                sqlx::query(damage)
                    .execute(&mut *writer)
                    .await
                    .unwrap()
                    .rows_affected()
                    > 0
            );
            writer.close().await.unwrap();

            let before = references(pool).await;
            w.tx = crate::test_support::begin_test_immediate_tx(pool)
                .await
                .unwrap();
            w.assert_rejection(pool, id, damage, before).await;
        }

        async fn assert_rejection(
            self,
            pool: &sqlx::SqlitePool,
            id: ScanSessionId,
            damage: &str,
            before: Vec<String>,
        ) {
            let mut w = self;
            for wrong_count in [true, false] {
                let mut input = w.completion_input(id).await;
                input.observation_count += u64::from(wrong_count);
                let result = match w.repo.prepare_completion_in_tx(&mut w.tx, input).await {
                    Ok(prepared) => w.repo.complete_in_tx(&mut w.tx, prepared).await,
                    Err(error) => Err(error),
                };
                assert!(
                    matches!(result, Err(VoomError::Database { .. })),
                    "{damage}: {result:?}"
                );
            }
            // The replay owner can commit a rejection. No missing marker or
            // new hold may escape, even for another entry on an earlier page.
            w.tx.commit().await.unwrap();
            assert_eq!(references(pool).await, before);
            assert_eq!(
                w.repo.get(id).await.unwrap().unwrap().status,
                ScanSessionStatus::Running
            );
        }
    }

    async fn references(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT json_array(id,provider_relative_locator,last_session_id,verified_at,
                 missing,withheld_location_id,membership_session_id)
             FROM inventory_entries ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn completion_validates_even_the_empty_omitted_locator() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(2), false).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        let id = w.start(ScanScope::Inventory).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE inventory_entries SET provider_relative_locator=''",
        )
        .await;
    }

    #[tokio::test]
    async fn completion_rejects_lost_or_malformed_entries() {
        for damage in [
            "DELETE FROM inventory_entries",
            "UPDATE inventory_entries SET missing=1",
            "UPDATE inventory_entries SET verified_at='malformed'",
            "UPDATE inventory_entries SET verified_at='1970-01-01T00:00:00Z'",
            "UPDATE inventory_entries SET last_session_id=101",
            "UPDATE inventory_entries SET id=-1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn completion_rechecks_omitted_interrupted_observations() {
        for damage in [
            "UPDATE scan_observations SET stability_confirmed_at='bad' WHERE scan_session_id=2",
            "UPDATE inventory_entries SET last_session_id=1",
            "UPDATE scan_observation_batches SET accepted_at='bad' WHERE scan_session_id=2",
            "UPDATE scan_observation_batches SET published_at_acceptance=0 WHERE scan_session_id=2",
            "UPDATE scan_sessions SET root_epoch=2 WHERE id=2",
            "UPDATE scan_sessions SET location_high_watermark_id=101 WHERE id=2",
            "UPDATE inventory_entries SET verified_at='bad'",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.selected().await;
            let partial = w.start(ScanScope::Inventory).await;
            w.record(partial, vec![film(1)], false).await.unwrap();
            w.repo
                .terminalize_in_tx(
                    &mut w.tx,
                    partial,
                    ScanSessionStatus::Failed,
                    ScanTerminalReason::new("interrupted").unwrap(),
                    T0,
                )
                .await
                .unwrap();
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn completion_checks_the_last_entry_before_reconciling_an_earlier_page() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.start(ScanScope::Inventory).await;
        let files = (0..257)
            .map(|index| observation(&format!("{index:03}.mkv")))
            .collect();
        w.record(first, files, false).await.unwrap();
        w.finish(first).await;
        let id = w.start(ScanScope::Inventory).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE inventory_entries SET verified_at='bad'
             WHERE id=(SELECT max(id) FROM inventory_entries)",
        )
        .await;
    }

    #[tokio::test]
    async fn an_incorrect_count_alone_stays_a_conflict() {
        let mut w = Walks::new().await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(1)], false).await.unwrap();
        let mut input = w.completion_input(id).await;
        input.observation_count += 1;
        let error = w
            .repo
            .prepare_completion_in_tx(&mut w.tx, input)
            .await
            .unwrap_err();
        assert!(matches!(error, VoomError::Conflict(_)));
        w.finish(id).await;
    }

    #[tokio::test]
    async fn an_empty_walk_cannot_lose_a_live_earlier_watermark() {
        for damage in [
            "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE status='running'",
            "UPDATE scan_sessions SET location_high_watermark_id=1 WHERE status='running'",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "second.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.legacy(film(1), false).await;
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn entry_page_order_cannot_hide_a_regression_between_prior_starts() {
        for reverse in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let page: Vec<_> = (0..256)
                .map(|index| observation(&format!("{index:03}.mkv")))
                .collect();
            let first = w.start(ScanScope::Inventory).await;
            w.record(first, page.clone(), false).await.unwrap();
            w.finish(first).await;
            w.legacy(film(1), false).await;
            if reverse {
                // Now the first page references the newer session.
                let third = w.start(ScanScope::Inventory).await;
                w.record(third, page, false).await.unwrap();
                w.finish(third).await;
            }
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                "UPDATE scan_sessions SET location_high_watermark_id=NULL
                 WHERE id=(SELECT max(last_session_id) FROM inventory_entries)",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn later_retirement_cannot_explain_an_earlier_drop() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(observation("first.mkv"), false).await;
        w.legacy(observation("second.mkv"), false).await;
        let retire = w.start(ScanScope::Full).await;
        w.finish(retire).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE id=2",
        )
        .await;
    }

    #[tokio::test]
    async fn retiring_a_higher_mark_keeps_the_earlier_live_lower_bound() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(observation("first.mkv"), false).await;
        w.tx.commit().await.unwrap();
        seed_rooted_location(&pool, w.root, "second.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.legacy(full(1), true).await;
        let id = w.start(ScanScope::Inventory).await;
        // The higher start mark retired. Falling back to film is valid.
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE status='running'",
        )
        .await;
    }

    #[tokio::test]
    async fn interrupted_starts_constrain_the_next_page_even_after_retirement() {
        for retire in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            for index in 0..=256 {
                let partial = w.start(ScanScope::Inventory).await;
                w.record(
                    partial,
                    vec![observation(&format!("{index:03}.mkv"))],
                    false,
                )
                .await
                .unwrap();
                w.repo
                    .terminalize_in_tx(
                        &mut w.tx,
                        partial,
                        ScanSessionStatus::Failed,
                        ScanTerminalReason::new("interrupted").unwrap(),
                        T0,
                    )
                    .await
                    .unwrap();
            }
            let damage = if retire {
                // No retiring scan. Start 257 still proves the mark had
                // to be live at 256. The empty inventory can start lower.
                let location = voom_core::FileLocationId(w.location.try_into().unwrap());
                crate::repo::media::identity::SqliteIdentityRepo::new(pool.clone().into())
                    .retire_file_location_in_tx(&mut w.tx, location, T0, 0)
                    .await
                    .unwrap();
                "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE id=256"
            } else {
                "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE id=257"
            };
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn referenced_starts_cannot_reverse_root_epochs() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(observation("first.mkv"), false).await;
        w.legacy(observation("second.mkv"), false).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_sessions SET root_epoch=0 WHERE id=2",
        )
        .await;
    }

    #[tokio::test]
    async fn a_start_watermark_cannot_already_have_been_retired() {
        for damage in [
            "UPDATE scan_sessions SET location_high_watermark_id=1 WHERE id=2",
            "UPDATE scan_sessions SET location_high_watermark_id=1 WHERE status='running'",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            assert_eq!(w.location, 1);
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "remaining.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let mut protected = full(2);
            protected.provider_relative_locator =
                observation("remaining.mkv").provider_relative_locator;
            // The first full walk retires film. The second can only start
            // with the surviving location, even if the clocks are tied.
            w.legacy(protected.clone(), false).await;
            w.legacy(protected, false).await;
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn even_an_empty_inventory_requires_a_possible_start_watermark() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let full = w.start(ScanScope::Full).await;
        w.finish(full).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_sessions SET location_high_watermark_id=1 WHERE scope='inventory'",
        )
        .await;
    }

    #[tokio::test]
    async fn a_source_cannot_retire_locations_above_its_start_watermark() {
        for damage in [
            "UPDATE scan_sessions SET location_high_watermark_id=1 WHERE scope='full'",
            "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE scope='full'",
            "UPDATE scan_sessions SET retired_location_count=2 WHERE scope='full'",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "omitted.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.legacy(full(1), true).await;
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn an_observed_locator_cannot_be_the_same_walks_retired_watermark() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let mut other = full(2);
        other.provider_relative_locator = observation("other.mkv").provider_relative_locator;
        w.legacy(other, false).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE file_locations SET provider_relative_locator='other.mkv'
             WHERE retired_by_scan_session_id IS NOT NULL",
        )
        .await;
    }

    #[tokio::test]
    async fn a_later_retirement_must_account_for_the_referenced_watermark() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(observation("other.mkv"), false).await;
        let empty = w.start(ScanScope::Full).await;
        w.finish(empty).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_sessions SET retired_location_count=2 WHERE scope='full'",
        )
        .await;
    }

    #[tokio::test]
    async fn a_watermark_can_retire_during_its_walk_or_later() {
        for later in [false, true] {
            let mut w = Walks::new().await;
            let mut other = full(2);
            other.provider_relative_locator = observation("other.mkv").provider_relative_locator;
            if later {
                other.evidence = None;
            }
            w.legacy(other, false).await;
            if later {
                let empty = w.start(ScanScope::Full).await;
                w.finish(empty).await;
            }
            let id = w.start(ScanScope::Inventory).await;
            w.finish(id).await;
        }
    }

    #[tokio::test]
    async fn referenced_batches_cannot_overlap_across_an_omitted_sequence() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let source = w.start(ScanScope::Inventory).await;
        w.record(
            source,
            vec![observation("a"), observation("b"), observation("c")],
            false,
        )
        .await
        .unwrap();
        for path in ["d", "e", "f", "g"] {
            w.record(source, vec![observation(path)], false)
                .await
                .unwrap();
        }
        w.finish(source).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(
            id,
            vec![observation("d"), observation("f"), observation("g")],
            false,
        )
        .await
        .unwrap();
        // The omitted paths reference sequences 0 and 2. A one-file gap
        // fits. Changing the totals to 3,2,3,6,7 overlaps those batches.
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_observation_batches
             SET cumulative_observation_count=cumulative_observation_count-2
             WHERE scan_session_id=1 AND sequence IN (1,2)",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_index_reports_overlapping_batches_before_any_trial() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let source = w.start(ScanScope::Inventory).await;
        w.record(
            source,
            vec![film(1), observation("b"), observation("c")],
            false,
        )
        .await
        .unwrap();
        for path in ["d", "e", "f", "g"] {
            w.record(source, vec![observation(path)], false)
                .await
                .unwrap();
        }
        w.finish(source).await;
        // Direct publications leave only batches 0 and 2 referenced.
        let newer = w.start(ScanScope::Full).await;
        let direct = ["d", "f", "g"].map(|path| ScanObservation {
            provider_relative_locator: observation(path).provider_relative_locator,
            ..full(1)
        });
        w.record(newer, direct.into(), true).await.unwrap();
        w.interrupt(newer).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.tx.commit().await.unwrap();
        remove_batch_update_guard(&pool).await;
        sqlx::query(
            "UPDATE scan_observation_batches
                     SET cumulative_observation_count=cumulative_observation_count-2
                     WHERE scan_session_id=1 AND sequence IN (1,2)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // This impossible same-size hold must not mask the bad gap.
        sqlx::query(
            "UPDATE inventory_entries SET withheld_location_id=?
                     WHERE provider_relative_locator='film.mkv'",
        )
        .bind(w.location)
        .execute(&pool)
        .await
        .unwrap();
        let before = references(&pool).await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        INDEX_TRIALS.set(0);
        let input = w.completion_input(id).await;
        let err = w
            .repo
            .prepare_completion_in_tx(&mut w.tx, input)
            .await
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("batch 2 has invalid predecessor relationship"),
            "{err}"
        );
        w.assert_rejection(&pool, id, "overlapping batch references", before)
            .await;
        assert_eq!(INDEX_TRIALS.get(), 0);
    }

    #[tokio::test]
    async fn referenced_batches_bound_a_gap_across_reversed_entry_pages() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        // Give sequence 2 an entry on the first page and sequence 0 a
        // later entry ID, with a full batch of relisted paths between.
        let gap: Vec<_> = (0..1_000)
            .map(|i| observation(&format!("gap-{i:04}.mkv")))
            .collect();
        let seed = w.start(ScanScope::Inventory).await;
        let mut page = vec![observation("c")];
        page.extend_from_slice(&gap[..255]);
        w.record(seed, page, false).await.unwrap();
        w.finish(seed).await;
        let source = w.start(ScanScope::Inventory).await;
        for batch in [
            vec![observation("a")],
            gap.clone(),
            vec![observation("c")],
            vec![observation("d"), observation("e")],
            vec![observation("f")],
        ] {
            w.record(source, batch, false).await.unwrap();
        }
        w.finish(source).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, gap, false).await.unwrap();
        w.record(
            id,
            vec![observation("d"), observation("e"), observation("f")],
            false,
        )
        .await
        .unwrap();
        // One intervening sequence can hold 1,000 observations, never 1,001.
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_observation_batches
             SET cumulative_observation_count=cumulative_observation_count+1
             WHERE scan_session_id=2 AND sequence IN (1,2)",
        )
        .await;
    }

    #[tokio::test]
    async fn completion_checks_prior_batch_positions_and_direct_metadata() {
        for damage in [
            "UPDATE scan_observations SET ordinal=3 WHERE batch_sequence=0",
            "UPDATE scan_observation_batches SET cumulative_observation_count=3 WHERE sequence=1",
            "UPDATE inventory_entries SET verified_at='1970-01-01T00:00:01Z' WHERE id=1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let source = w.start(ScanScope::Full).await;
            w.record(source, vec![full(1)], true).await.unwrap();
            w.record(source, vec![observation("other.mkv")], false)
                .await
                .unwrap();
            w.finish(source).await;
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn completion_checks_inherited_verification_against_direct_evidence() {
        for damage in [
            "UPDATE inventory_entries SET verified_at='1970-01-01T00:00:05Z'",
            "UPDATE scan_observation_batches SET accepted_at='1970-01-01T00:00:05Z'
             WHERE scan_session_id=1",
            "UPDATE scan_observations SET size_bytes=2 WHERE scan_session_id=1",
            "UPDATE scan_observations SET modified_at='invalid' WHERE scan_session_id=1",
            "UPDATE scan_observation_batches SET cumulative_observation_count=2
             WHERE scan_session_id=1",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.selected().await;
            w.legacy(film(1), false).await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            assert!(w.proof().await.0.is_some());
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn restored_direct_proof_cannot_hide_a_more_recent_change() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.selected().await;
        w.legacy(film(2), false).await;
        let next = w.start(ScanScope::Inventory).await;
        w.record(next, vec![film(1)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.rejects_completion(
            &pool,
            next,
            "UPDATE inventory_entries SET withheld_location_id=NULL, verified_at=(
                SELECT accepted_at FROM scan_observation_batches WHERE scan_session_id=1)",
        )
        .await;
    }

    #[tokio::test]
    async fn a_change_cannot_hide_damaged_direct_evidence() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.selected().await;
        let next = w.start(ScanScope::Inventory).await;
        w.record(next, vec![film(2)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.rejects_completion(
            &pool,
            next,
            "UPDATE scan_observations
             SET evidence_json=json_set(evidence_json,'$.modified_at','bad')
             WHERE scan_session_id=1",
        )
        .await;
    }

    #[tokio::test]
    async fn transition_selected_matches_cannot_lose_their_timestamp() {
        for extra in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.selected().await;
            if extra {
                w.legacy(film(1), false).await;
                w.legacy(film(1), false).await;
            }
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            assert!(w.proof().await.0.is_some());
            w.rejects_completion(&pool, id, "UPDATE inventory_entries SET verified_at=NULL")
                .await;
        }
    }

    #[tokio::test]
    async fn transition_matching_a_protected_full_cannot_restore_verification() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(full(2), false).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.rejects_completion(
            &pool,
            id,
            "UPDATE inventory_entries SET withheld_location_id=NULL, verified_at=(
             SELECT accepted_at FROM scan_observation_batches WHERE scan_session_id=1)",
        )
        .await;
    }

    #[tokio::test]
    async fn completion_cannot_restore_verification_across_an_absence() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.selected().await;
        let omitted = w.start(ScanScope::Inventory).await;
        w.finish(omitted).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(1)], false).await.unwrap();
        w.rejects_completion(
            &pool,
            id,
            "UPDATE inventory_entries SET withheld_location_id=NULL, verified_at=(
             SELECT accepted_at FROM scan_observation_batches WHERE scan_session_id=1)",
        )
        .await;
    }

    #[tokio::test]
    async fn completion_preserves_matching_full_verification() {
        let mut w = Walks::new().await;
        w.legacy(full(1), true).await;
        let proof = w.proof().await;
        assert!(proof.0.is_some());
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, proof);
    }

    #[tokio::test]
    async fn completion_distinguishes_an_unread_path_from_a_recorded_full_absence() {
        for unread in [true, false] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.selected().await;
            let full = w.start(ScanScope::Full).await;
            let mut input = w.completion_input(full).await;
            if unread {
                input.unread.push(film(1).provider_relative_locator);
            }
            let prepared = w
                .repo
                .prepare_completion_in_tx(&mut w.tx, input)
                .await
                .unwrap();
            let result = w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
            assert_eq!(result.retired_location_ids.is_empty(), unread);
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            assert_eq!(w.proof().await.0.is_some(), unread);
            if unread {
                w.finish(id).await;
            } else {
                w.rejects_completion(
                    &pool,
                    id,
                    "UPDATE inventory_entries SET verified_at=(
                    SELECT accepted_at FROM scan_observation_batches WHERE scan_session_id=1)",
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn completion_requires_the_timestamp_of_a_proven_full_publication() {
        for listed in [true, false] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(1), false).await;
            w.legacy(full(1), true).await;
            let id = w.start(ScanScope::Inventory).await;
            if listed {
                w.record(id, vec![film(1)], false).await.unwrap();
            }
            assert!(w.proof().await.0.is_some());
            w.rejects_completion(&pool, id, "UPDATE inventory_entries SET verified_at=NULL")
                .await;
        }
    }

    #[tokio::test]
    async fn first_inventory_requires_proof_from_an_independently_indexed_full_batch() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.start(ScanScope::Full).await;
        let mut sibling = full(2);
        sibling.provider_relative_locator = observation("other.mkv").provider_relative_locator;
        w.record(first, vec![full(1), sibling], true).await.unwrap();
        w.finish(first).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(1)], false).await.unwrap();
        assert!(w.proof().await.0.is_some());
        w.prepare(id).await;
        // The omitted sibling still refers to the same batch. The
        // matching film cannot lose proof between acceptance and completion.
        w.rejects_completion(
            &pool,
            id,
            "UPDATE inventory_entries SET verified_at=NULL
            WHERE provider_relative_locator='film.mkv'",
        )
        .await;
    }

    impl Walks {
        async fn interrupt(&mut self, walk: ScanSessionId) {
            self.repo
                .terminalize_in_tx(
                    &mut self.tx,
                    walk,
                    ScanSessionStatus::Failed,
                    ScanTerminalReason::new("interrupted").unwrap(),
                    T0,
                )
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_damaged_position_cannot_move_proof_before_the_index() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let walk = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(
                &mut w.tx,
                batch(walk, 0, 'a', vec![observation("legacy.mkv")]),
            )
            .await
            .unwrap();
        w.record(walk, vec![observation("peer.mkv")], false)
            .await
            .unwrap();
        w.record(walk, vec![film(2)], false).await.unwrap();
        w.finish(walk).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        w.prepare(id).await;
        // The unverified predecessor claims an impossible slot in a legacy batch.
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_observations SET batch_sequence=0, ordinal=1 WHERE batch_sequence=2",
        )
        .await;
    }

    #[tokio::test]
    async fn a_recorded_absence_requires_a_consistent_retirement() {
        for damage in [
            "UPDATE file_locations SET retired_at='1970-01-01T00:01:00.000000001Z'",
            "UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE scope='full'",
            "UPDATE scan_sessions SET retired_location_count=0 WHERE scope='full'",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.selected().await;
            let empty = w.start(ScanScope::Full).await;
            w.finish(empty).await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            w.prepare(id).await;
            w.rejects_completion(&pool, id, damage).await;
        }
    }

    #[tokio::test]
    async fn first_inventory_respects_the_order_of_indexed_batches_and_walks() {
        for another_walk in [false, true] {
            for earlier_index in [false, true] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                let mut walk = w.start(ScanScope::Full).await;
                let mut peer = full(2);
                peer.provider_relative_locator = observation("other.mkv").provider_relative_locator;
                if earlier_index {
                    w.record(walk, vec![peer.clone()], true).await.unwrap();
                } else {
                    // The film was accepted before the index existed.
                    w.repo
                        .accepted_batch_in_tx(&mut w.tx, batch(walk, 0, 'a', vec![full(1)]))
                        .await
                        .unwrap();
                }
                if another_walk {
                    w.interrupt(walk).await;
                    walk = w.start(ScanScope::Full).await;
                }
                let second = if earlier_index { full(1) } else { peer };
                w.record(walk, vec![second], true).await.unwrap();
                if another_walk && !earlier_index {
                    // Avoid an omission that would independently break continuity.
                    w.interrupt(walk).await;
                } else {
                    w.finish(walk).await;
                }
                let id = w.start(ScanScope::Inventory).await;
                w.record(id, vec![film(1)], false).await.unwrap();
                assert_eq!(w.proof().await.0.is_some(), earlier_index);
                if earlier_index {
                    w.prepare(id).await;
                    w.rejects_completion(
                        &pool,
                        id,
                        "UPDATE inventory_entries SET verified_at=NULL
                         WHERE provider_relative_locator='film.mkv'",
                    )
                    .await;
                } else {
                    w.finish(id).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn first_inventory_retained_proof_dates_the_index_after_both_references_move() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let walk = w.start(ScanScope::Full).await;
        let mut peer = full(2);
        peer.provider_relative_locator = observation("other.mkv").provider_relative_locator;
        w.record(walk, vec![peer.clone()], true).await.unwrap();
        w.record(walk, vec![full(1)], true).await.unwrap();
        w.finish(walk).await;
        let id = w.start(ScanScope::Inventory).await;
        peer.evidence = None;
        w.record(id, vec![film(1), peer], false).await.unwrap();
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE inventory_entries SET verified_at=NULL
             WHERE provider_relative_locator='film.mkv'",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_projection_checks_unbound_sightings_without_a_publisher() {
        for grouping in [true, false] {
            let mut w = Walks::new().await;
            let walk = w.start(ScanScope::Inventory).await;
            w.record(walk, vec![film(1), observation("other.mkv")], false)
                .await
                .unwrap();
            w.finish(walk).await;
            let id: i64 = sqlx::query_scalar(
                "SELECT id FROM inventory_entries WHERE provider_relative_locator='film.mkv'",
            )
            .fetch_one(w.tx.raw_conn())
            .await
            .unwrap();
            let entry = voom_core::InventoryEntryId(u64::try_from(id).unwrap());
            let (listed, rev) = SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, entry)
                .await
                .unwrap();
            assert_eq!((listed.verified_at, rev), (None, None));
            // Pre-group catalogs supply neither verification evidence nor
            // staged groups, even on a sibling path outside the page.
            if grouping {
                sqlx::query("INSERT INTO inventory_groups VALUES(?,'other.mkv','[]')")
                    .bind(i64::try_from(walk.0).unwrap())
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
            } else {
                sqlx::query(
                    "UPDATE scan_observations SET evidence_json=? WHERE provider_relative_locator='film.mkv'",
                )
                .bind(serde_json::to_string(&full(1).evidence).unwrap())
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            }
            assert!(matches!(
                SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, entry).await,
                Err(VoomError::Database { .. })
            ));
            w.tx.commit().await.unwrap();
            assert!(matches!(
                w.repo.inventory_page(w.root, None, 1).await,
                Err(VoomError::Database { .. })
            ));
        }
    }

    #[tokio::test]
    async fn inventory_projection_rejects_a_completion_only_batch_after_indexing() {
        let (pool, db) = fresh_pool().await;
        remove_batch_update_guard(&pool).await;
        let mut w = Walks::from_database(pool, db).await;
        w.legacy(film(1), false).await;
        w.legacy(full(1), true).await;
        w.legacy(film(1), false).await;
        sqlx::raw_sql(
            "UPDATE scan_observation_batches SET published_at_acceptance=0 WHERE scan_session_id=2;
             UPDATE inventory_entries SET verified_at=NULL, verified_session_id=NULL",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        w.tx.commit().await.unwrap();
        assert!(matches!(
            w.repo.inventory_page(w.root, None, 1).await,
            Err(VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn inventory_projection_legacy_selection_ignores_later_catalog_width() {
        async fn work(count: usize) -> usize {
            let (pool, db) = fresh_pool().await;
            remove_batch_update_guard(&pool).await;
            let mut w = Walks::from_database(pool, db).await;
            let first = w.start(ScanScope::Full).await;
            w.repo
                .accepted_batch_in_tx(&mut w.tx, batch(first, 0, 'a', vec![full(1)]))
                .await
                .unwrap();
            w.finish(first).await;
            sqlx::query("UPDATE scan_observation_batches SET published_at_acceptance=0")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let listing = w.start(ScanScope::Inventory).await;
            w.record(listing, vec![film(1)], false).await.unwrap();
            // Keep the queried batch fixed, regardless of the rest of the page.
            let files: Vec<_> = (0..count)
                .map(|n| observation(&format!("{n}.mkv")))
                .collect();
            for chunk in files.chunks(1000) {
                w.record(listing, chunk.to_vec(), false).await.unwrap();
            }
            w.finish(listing).await;
            let calls = w.count_steps().await;
            let (entry, _) = SqliteScanSessionRepo::inventory_selection_in_tx(
                &mut w.tx,
                voom_core::InventoryEntryId(1),
            )
            .await
            .unwrap();
            assert_eq!(entry.verified_at, None);
            calls.load(std::sync::atomic::Ordering::Relaxed)
        }
        let small = work(128).await;
        let large = work(2048).await;
        assert!(large <= small + 2, "thousands of steps: {small} -> {large}");
    }

    #[tokio::test]
    async fn inventory_projection_dates_a_legacy_batch_within_one_walk() {
        for earlier in [true, false] {
            let (pool, db) = fresh_pool().await;
            remove_batch_update_guard(&pool).await;
            let mut w = Walks::from_database(pool, db).await;
            let walk = w.start(ScanScope::Full).await;
            let mut other = full(1);
            other.provider_relative_locator = observation("other.mkv").provider_relative_locator;
            let sequence = u64::from(earlier);
            if earlier {
                w.record(walk, vec![other.clone()], false).await.unwrap();
            }
            w.repo
                .accepted_batch_in_tx(&mut w.tx, batch(walk, sequence, 'a', vec![full(1)]))
                .await
                .unwrap();
            if !earlier {
                w.record(walk, vec![other], false).await.unwrap();
            }
            w.finish(walk).await;
            let listing = w.start(ScanScope::Inventory).await;
            w.record(listing, vec![film(1)], false).await.unwrap();
            sqlx::query(
                "UPDATE scan_observation_batches SET published_at_acceptance=0
                         WHERE scan_session_id=? AND sequence=?",
            )
            .bind(i64::try_from(walk.0).unwrap())
            .bind(i64::try_from(sequence).unwrap())
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            // Indexing the sibling in a later batch proves nothing about this one.
            let selected = SqliteScanSessionRepo::inventory_selection_in_tx(
                &mut w.tx,
                voom_core::InventoryEntryId(2),
            )
            .await;
            if earlier {
                assert!(matches!(selected, Err(VoomError::Database { .. })));
            } else {
                assert_eq!(selected.unwrap().0.verified_at, None);
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_preserves_ticket_query_errors() {
        let mut w = Walks::new().await;
        let walk = w.grouped(vec![film(1)]).await;
        w.revision(walk).await;
        sqlx::query("ALTER TABLE tickets RENAME TO unavailable_tickets")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let err = SqliteScanSessionRepo::inventory_selection_in_tx(
            &mut w.tx,
            voom_core::InventoryEntryId(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            &err,
            VoomError::Database {
                source: Some(_),
                ..
            }
        ));
        assert!(err.to_string().contains("no such table: tickets"), "{err}");
    }

    #[tokio::test]
    async fn inventory_projection_seeks_both_walk_bounds() {
        let mut w = Walks::new().await;
        w.selected().await;
        w.skip_film().await;
        w.legacy(film(1), false).await;
        let sql = super::super::inventory::page_sql(super::super::inventory::INHERITANCE_WALKS);
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(&format!("EXPLAIN QUERY PLAN {sql}"))
                .bind(i64::try_from(w.root.0).unwrap())
                .bind("film.mkv")
                .bind(2_i64)
                .bind(3_i64)
                .fetch_all(w.tx.raw_conn())
                .await
                .unwrap();
        assert!(
            plan.iter().any(|(_, _, _, step)| step.contains("inventory_retirements")
                && step.contains("storage_root_id=? AND provider_relative_locator=? AND retired_by_scan_session_id=?")),
            "{plan:#?}"
        );
        for index in ["inventory_walks", "inventory_completed"] {
            assert!(
                plan.iter().any(|(_, _, _, step)| step.contains(index)
                    && step.contains("storage_root_id=?")
                    && (index != "inventory_walks" || step.contains("id>? AND id<?"))),
                "{plan:#?}"
            );
        }
    }

    #[tokio::test]
    async fn inventory_projection_returns_from_indexed_to_an_earlier_legacy_batch() {
        let (pool, db) = fresh_pool().await;
        remove_batch_update_guard(&pool).await;
        let mut w = Walks::from_database(pool, db).await;
        let walk = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(walk, 0, 'a', vec![full(1)]))
            .await
            .unwrap();
        w.record(
            walk,
            vec![observation("b.mkv"), observation("c.mkv")],
            false,
        )
        .await
        .unwrap();
        w.finish(walk).await;
        let listing = w.start(ScanScope::Inventory).await;
        w.record(listing, vec![observation("b.mkv"), film(1)], false)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE scan_observation_batches SET published_at_acceptance=0
                    WHERE scan_session_id=? AND sequence=0",
        )
        .bind(i64::try_from(walk.0).unwrap())
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        // C dates B's batch, but film was seen in an earlier batch and
        // entered the index last. The page must agree with isolated reads.
        let entries = SqliteScanSessionRepo::inventory_page_in_tx(&mut w.tx, w.root, None, 3)
            .await
            .unwrap();
        assert_eq!(entries.len(), 3);
        for entry in entries {
            let (selected, _) =
                SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, entry.id)
                    .await
                    .unwrap();
            assert_eq!(
                (entry.id, entry.verified_at),
                (selected.id, selected.verified_at)
            );
        }
    }

    #[tokio::test]
    async fn inventory_projection_expiry_seeks_past_earlier_sessions() {
        async fn work(prefix: usize) -> usize {
            let mut w = Walks::new().await;
            for _ in 0..prefix {
                let id = w.start(ScanScope::Full).await;
                w.interrupt(id).await;
            }
            let latest = w.start(ScanScope::Full).await;
            let calls = w.count_steps().await;
            let expired = w
                .repo
                .stale_expired_in_tx(&mut w.tx, T0 + time::Duration::minutes(5))
                .await
                .unwrap();
            assert_eq!(expired.len(), 1);
            assert_eq!(expired[0].id, latest);
            calls.load(std::sync::atomic::Ordering::Relaxed)
        }
        let small = work(1).await;
        let large = work(512).await;
        assert!(large <= small + 1, "thousands of steps: {small} -> {large}");
    }

    fn movies() -> Vec<ScanObservation> {
        (0..24)
            .map(|i| observation(&format!("movie{i}.mkv")))
            .collect()
    }

    async fn prefix_steps(prefix: usize) -> [usize; 2] {
        let mut w = Walks::new().await;
        for _ in 0..prefix {
            let id = w.start(ScanScope::Full).await;
            w.interrupt(id).await;
        }
        // This scoped walk dates the index before the unverified full
        // source even after all its entries have been relisted.
        for scope in [ScanScope::Inventory, ScanScope::Full, ScanScope::Inventory] {
            let id = w.start(scope).await;
            w.record(id, movies(), false).await.unwrap();
            w.finish(id).await;
        }
        listing_costs(&mut w).await
    }

    async fn comparison_baseline(width: usize, separate: bool) -> Walks {
        let mut w = Walks::new().await;
        // A completed unbound inventory before the full publisher
        // supplies comparison primaries for the next bound revision.
        let first = w.start(ScanScope::Inventory).await;
        let extras: Vec<_> = (0..width)
            .map(|n| observation(&format!("zz{n}.mkv")))
            .collect();
        let mut batch = movies();
        if separate {
            w.record(first, batch, false).await.unwrap();
            batch = extras;
        } else {
            batch.extend(extras);
        }
        w.record(first, batch, false).await.unwrap();
        w.finish(first).await;
        let direct = w.start(ScanScope::Full).await;
        w.record(direct, movies(), false).await.unwrap();
        w.finish(direct).await;
        let latest = w.grouped(movies()).await;
        w.bind_inventory_ticket(latest).await;
        w.revision(latest).await;
        w
    }

    #[tokio::test]
    async fn inventory_projection_shared_batch_cannot_vouch_for_another_primary() {
        let mut w = comparison_baseline(1, false).await;
        let entries = SqliteScanSessionRepo::inventory_page_in_tx(&mut w.tx, w.root, None, 2)
            .await
            .unwrap();
        // Reusing the first primary's position check cannot authenticate
        // the second primary's observation, even in a legacy inventory.
        let damaged = sqlx::query(
            "UPDATE scan_observations SET modified_at='bad-time'
             WHERE provider_relative_locator=? AND scan_session_id=(
                SELECT min(id) FROM scan_sessions WHERE scope='inventory')",
        )
        .bind(entries[1].provider_relative_locator.as_str())
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        assert_eq!(damaged.rows_affected(), 1);
        SqliteScanSessionRepo::inventory_page_in_tx(&mut w.tx, w.root, None, 1)
            .await
            .unwrap();
        assert!(matches!(
            SqliteScanSessionRepo::inventory_page_in_tx(&mut w.tx, w.root, None, 2).await,
            Err(VoomError::Database { .. })
        ));
    }

    async fn baseline_steps(width: usize, separate: bool) -> [usize; 2] {
        let mut w = comparison_baseline(width, separate).await;
        listing_costs(&mut w).await
    }

    #[tokio::test]
    async fn inventory_projection_bounds_comparison_work_to_shared_batches() {
        let small = baseline_steps(1, true).await;
        let large = baseline_steps(976, true).await;
        for (base, more) in small.into_iter().zip(large) {
            assert!(
                more <= base + 2,
                "unrelated batch, thousands of steps: {base} -> {more}"
            );
        }
    }

    async fn listing_steps(starts: usize, width: usize, interrupted: bool) -> [usize; 2] {
        let mut w = Walks::new().await;
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, movies(), false).await.unwrap();
        w.finish(first).await;
        for _ in 0..starts {
            let id = w
                .start(ScanScope::Verify(film(1).provider_relative_locator))
                .await;
            w.interrupt(id).await;
        }
        let omitted = w.start(ScanScope::Inventory).await;
        let others = (0..width)
            .map(|i| observation(&format!("other{i}.mkv")))
            .collect();
        w.record(omitted, others, false).await.unwrap();
        if interrupted {
            w.interrupt(omitted).await;
        } else {
            w.finish(omitted).await;
        }
        let last = w.start(ScanScope::Inventory).await;
        w.record(last, movies(), false).await.unwrap();
        w.finish(last).await;
        listing_costs(&mut w).await
    }

    async fn trailing_verification_steps(starts: usize) -> [usize; 2] {
        let mut w = Walks::new().await;
        let listing = w.start(ScanScope::Inventory).await;
        w.record(listing, movies(), false).await.unwrap();
        w.finish(listing).await;
        for _ in 0..starts {
            let id = w
                .start(ScanScope::Verify(film(1).provider_relative_locator))
                .await;
            w.interrupt(id).await;
        }
        listing_costs(&mut w).await
    }

    async fn legacy_omission_steps(width: usize) -> [usize; 2] {
        let (pool, db) = fresh_pool().await;
        remove_batch_update_guard(&pool).await;
        let mut w = Walks::from_database(pool, db).await;
        // Both full walks predate the first index. The second has no
        // surviving entry to date its batch, even at the end of the page.
        let others = (0..width)
            .map(|i| observation(&format!("other{i}.mkv")))
            .collect();
        for files in [movies(), others] {
            let walk = w.start(ScanScope::Full).await;
            w.repo
                .accepted_batch_in_tx(&mut w.tx, batch(walk, 0, 'a', files))
                .await
                .unwrap();
            w.finish(walk).await;
        }
        sqlx::query("UPDATE scan_observation_batches SET published_at_acceptance=0")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let last = w.start(ScanScope::Inventory).await;
        w.record(last, movies(), false).await.unwrap();
        w.finish(last).await;
        listing_costs(&mut w).await
    }

    async fn listing_costs(w: &mut Walks) -> [usize; 2] {
        use std::sync::atomic::Ordering;
        // Use the actual listing reader on the same connection as the
        // progress handler. Keep all selected batches and paths fixed.
        let calls = w.count_steps().await;
        let mut costs = [0; 2];
        for (limit, cost) in [1, 24].into_iter().zip(&mut costs) {
            let entries =
                SqliteScanSessionRepo::inventory_page_in_tx(&mut w.tx, w.root, None, limit)
                    .await
                    .unwrap();
            assert_eq!(entries.len(), usize::try_from(limit).unwrap());
            *cost = calls.swap(0, Ordering::Relaxed);
        }
        costs
    }

    async fn sighting_work(middle: ScanScope, width: usize, latest: bool) -> [usize; 2] {
        let mut w = Walks::new().await;
        for (i, scope) in [ScanScope::Inventory, middle, ScanScope::Inventory]
            .into_iter()
            .enumerate()
        {
            let id = w.start(scope).await;
            let mut files = movies();
            if i == 1 + usize::from(latest) {
                files.extend((24..width).map(|n| observation(&format!("zz{n}.mkv"))));
            }
            w.record(id, files, false).await.unwrap();
            w.finish(id).await;
        }
        listing_costs(&mut w).await
    }

    #[tokio::test]
    async fn inventory_projection_shares_physical_sighting_positions() {
        for (walk, latest) in [
            (ScanScope::Inventory, false),
            (ScanScope::Inventory, true),
            (ScanScope::Full, false),
        ] {
            let [base, page] = sighting_work(walk.clone(), 24, latest).await;
            let [wide, shared] = sighting_work(walk.clone(), 1000, latest).await;
            assert!(
                wide > base && shared > page && shared - page <= 2 * (wide - base) + 2,
                "{walk:?} latest {latest}, thousands of steps: {base} -> {wide}, {page} -> {shared}"
            );
        }
    }

    #[tokio::test]
    async fn inventory_projection_shares_verification_starts_and_omission_coverage() {
        let [one, page] = listing_steps(1, 1, false).await;
        for (source, [base, shared], [more, larger]) in [
            (
                "comparison primary",
                baseline_steps(1, false).await,
                baseline_steps(976, false).await,
            ),
            (
                "indexed prefix",
                prefix_steps(1).await,
                prefix_steps(128).await,
            ),
            (
                "verification starts",
                [one, page],
                listing_steps(128, 1, false).await,
            ),
            (
                "starts after the last lookup",
                trailing_verification_steps(1).await,
                trailing_verification_steps(128).await,
            ),
            (
                "omitted batch",
                [one, page],
                listing_steps(1, 1000, false).await,
            ),
            (
                "legacy full omission",
                legacy_omission_steps(1).await,
                legacy_omission_steps(1000).await,
            ),
            (
                "interrupted batch",
                listing_steps(1, 1, true).await,
                listing_steps(1, 1000, true).await,
            ),
        ] {
            // The extra work must be positive even after interruption,
            // and similar for 24 readers and one. Allow callback granularity.
            assert!(
                more > base && larger > shared && larger - shared <= 2 * (more - base) + 2,
                "{source}, thousands of steps: {base} -> {more}, {shared} -> {larger}"
            );
        }
    }

    #[tokio::test]
    async fn inventory_projection_later_start_can_witness_the_retired_occupant() {
        let mut w = Walks::new().await;
        w.selected().await;
        w.legacy(film(2), false).await;
        w.legacy(film(2), false).await;
        w.retire(w.location).await;
        let entry = voom_core::InventoryEntryId(1);
        // The retired file was live through the second start. That proves
        // the first changed listing held it even without a retiring walk.
        SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, entry)
            .await
            .unwrap();
        sqlx::query(LOST_HOLD)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        assert!(matches!(
            SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, entry).await,
            Err(VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn inventory_projection_seeks_the_next_retirement_at_the_original_address() {
        let mut w = Walks::new().await;
        let sql = super::super::inventory::NEXT_RETIREMENT;
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(&format!("EXPLAIN QUERY PLAN {sql}"))
                .bind(i64::try_from(w.root.0).unwrap())
                .bind("film.mkv")
                .bind(2_i64)
                .fetch_all(w.tx.raw_conn())
                .await
                .unwrap();
        assert!(
            plan.iter().any(|(_, _, _, step)| step.contains("inventory_retirements")
                && step.contains("storage_root_id=? AND provider_relative_locator=? AND retired_by_scan_session_id>?")),
            "{plan:#?}"
        );
    }

    #[tokio::test]
    async fn inventory_projection_destination_reuses_successor_ranges() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.tx.commit().await.unwrap();
        let other = seed_second_root(&pool).await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        let original = w.root;
        let mut files = Vec::new();
        let mut listings = Vec::new();
        for i in 0..512 {
            let path = format!("{i}.mkv");
            files.push(w.alias(&path).await);
            let mut item = observation(&path);
            item.size_bytes = 2;
            listings.push(item);
        }
        w.alias("mark.mkv").await;
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, listings, false).await.unwrap();
        w.finish(first).await;
        // List newest retirement first, so a larger page has both more
        // holds to check and a longer history at the same destination.
        w.root = other;
        let late = files[256];
        let oldest = files[511];
        for file in files.into_iter().rev() {
            sqlx::query(
                "UPDATE file_locations SET storage_root_id=?,epoch=1,
                 provider_relative_locator='same.mkv' WHERE id=?",
            )
            .bind(i64::try_from(other.0).unwrap())
            .bind(file)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            let full = w.start(ScanScope::Full).await;
            w.finish(full).await;
        }
        let mut steps = Vec::new();
        for width in [128_u32, 256, 512] {
            let calls = w.count_steps().await;
            let entries =
                SqliteScanSessionRepo::inventory_page_in_tx(&mut w.tx, original, None, width)
                    .await
                    .unwrap();
            assert_eq!(entries.len(), usize::try_from(width).unwrap());
            steps.push(calls.load(std::sync::atomic::Ordering::Relaxed));
        }
        assert!(steps[2] < steps[0] * 5, "thousands of steps: {steps:?}");
        // A stationary successor beyond the first page of retirements
        // conflicts even if all the intervening occupants could move.
        sqlx::query("UPDATE file_locations SET epoch=1 WHERE id=?")
            .bind(late)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let entry: i64 =
            sqlx::query_scalar("SELECT id FROM inventory_entries WHERE withheld_location_id=?")
                .bind(oldest)
                .fetch_one(w.tx.raw_conn())
                .await
                .unwrap();
        assert!(matches!(
            SqliteScanSessionRepo::inventory_selection_in_tx(
                &mut w.tx,
                voom_core::InventoryEntryId(u64::try_from(entry).unwrap())
            )
            .await,
            Err(VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn inventory_projection_unmatched_sidecar_can_prevent_retirement() {
        let mut w = Walks::new().await;
        w.legacy(film(1), false).await;
        let full = w.start(ScanScope::Full).await;
        w.record(
            full,
            vec![with_sidecars("other.mkv", &["other.srt".to_owned()])],
            false,
        )
        .await
        .unwrap();
        w.finish(full).await;
        w.legacy(film(1), false).await;
        let id = voom_core::InventoryEntryId(1);
        SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id)
            .await
            .unwrap();
        // Dropping the only locator still prevents retiring film.mkv,
        // even though the sidecar has no inventory entry of its own.
        let changed = sqlx::query(
            "UPDATE scan_observations SET evidence_json=json_remove(
              evidence_json,'$.sidecars[0].provider_relative_locator')
             WHERE provider_relative_locator='other.mkv'",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        let selection = SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id).await;
        w.tx.commit().await.unwrap();
        let listing = w.repo.inventory_page(w.root, None, 1).await;
        assert!(matches!(selection, Err(VoomError::Database { .. })));
        assert!(matches!(listing, Err(VoomError::Database { .. })));
    }

    async fn retiring_walk_steps(unrelated: usize) -> [usize; 2] {
        let mut w = Walks::new().await;
        for movie in movies() {
            w.alias(movie.provider_relative_locator.as_str()).await;
        }
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, movies(), false).await.unwrap();
        w.finish(first).await;
        let mut files: Vec<_> = (0..unrelated)
            .map(|i| with_sidecars(&format!("other-{i}.mkv"), &[format!("other-{i}.srt")]))
            .collect();
        // One match at the end requires checking the whole walk.
        // None of the 24 retiring movies are protected.
        files.push(with_sidecars("last.mkv", &["extra.srt".to_owned()]));
        let full = w.start(ScanScope::Full).await;
        w.record(full, files, false).await.unwrap();
        w.finish(full).await;
        let current = w.start(ScanScope::Inventory).await;
        let mut entries = movies();
        entries.push(observation("extra.srt"));
        w.record(current, entries, false).await.unwrap();
        w.finish(current).await;
        SIDECAR_PAGES.set((0, 0));
        let costs = listing_costs(&mut w).await;
        assert_eq!(SIDECAR_PAGES.get(), (2, 1), "one payload per listing");
        costs
    }

    #[tokio::test]
    async fn inventory_projection_shares_retiring_walk_checks_across_movies() {
        let [one, page] = retiring_walk_steps(1).await;
        let [wide, shared] = retiring_walk_steps(999).await;
        assert!(
            wide > one && shared > page && shared - page <= 2 * (wide - one) + 2,
            "thousands of steps: {one} -> {wide}, {page} -> {shared}"
        );
    }

    #[tokio::test]
    async fn inventory_projection_shares_the_retiring_walks_sidecar_page() {
        let mut w = Walks::new().await;
        w.alias("second.mkv").await;
        for path in ["film.mkv", "second.mkv"] {
            let mut item = full(1);
            item.provider_relative_locator = observation(path).provider_relative_locator;
            let id = w
                .start(ScanScope::Verify(item.provider_relative_locator.clone()))
                .await;
            w.record(id, vec![item], true).await.unwrap();
            w.finish(id).await;
        }
        let gap = w.start(ScanScope::Full).await;
        w.record(
            gap,
            vec![with_sidecars("other.mkv", &["extra.srt".to_owned()])],
            false,
        )
        .await
        .unwrap();
        w.finish(gap).await;
        let current = w.start(ScanScope::Inventory).await;
        w.record(
            current,
            vec![film(1), observation("second.mkv"), observation("extra.srt")],
            false,
        )
        .await
        .unwrap();
        w.finish(current).await;
        w.tx.commit().await.unwrap();
        SIDECAR_PAGES.set((0, 0));
        let page = w.repo.inventory_page(w.root, None, 2).await.unwrap();
        assert_eq!(page.len(), 2);
        assert!(page.iter().all(|e| !e.missing && e.verified_at.is_none()));
        assert_eq!(
            SIDECAR_PAGES.get(),
            (1, 1),
            "check the walk once per listing page"
        );
    }

    #[tokio::test]
    async fn inventory_projection_retirement_after_the_last_direct_sighting() {
        let mut w = Walks::new().await;
        w.selected().await;
        w.omit(ScanScope::Full).await;
        let id = voom_core::InventoryEntryId(1);
        let (entry, _) = SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id)
            .await
            .unwrap();
        assert!(entry.missing);
        // A missing entry with no inherited sighting still needs a
        // valid retirement at its original address.
        let changed = sqlx::query(
            "UPDATE file_locations SET retired_at='2001-01-01T00:00:00Z'
             WHERE retired_by_scan_session_id IS NOT NULL",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        let selection = SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id).await;
        w.tx.commit().await.unwrap();
        let listing = w.repo.inventory_page(w.root, None, 1).await;
        assert!(matches!(selection, Err(VoomError::Database { .. })));
        assert!(matches!(listing, Err(VoomError::Database { .. })));
    }

    #[tokio::test]
    async fn inventory_projection_retirement_dates_the_first_legacy_missing_hold() {
        let mut w = Walks::new().await;
        let higher = w.alias("higher.mkv").await;
        w.legacy(film(1), false).await;
        w.retire(higher).await;
        w.legacy(film(1), false).await;
        w.omit(ScanScope::Inventory).await;
        w.omit(ScanScope::Full).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        // Mark 2 proves allocation. The empty start then requires
        // the only move to enter by the omission with mark 1.
        sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE id=2")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        sqlx::query("UPDATE file_locations SET epoch=2 WHERE id=?")
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let id = voom_core::InventoryEntryId(1);
        SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id)
            .await
            .unwrap();
        sqlx::query(LOST_HOLD)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let selection = SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id).await;
        w.tx.commit().await.unwrap();
        let listing = w.repo.inventory_page(w.root, None, 1).await;
        assert!(matches!(selection, Err(VoomError::Database { .. })));
        assert!(matches!(listing, Err(VoomError::Database { .. })));
    }

    #[tokio::test]
    async fn inventory_projection_route_needs_one_more_move_after_an_exact_return() {
        let mut w = Walks::new().await;
        let higher = w.alias("higher.mkv").await;
        w.legacy(film(1), false).await;
        w.omit(ScanScope::Inventory).await;
        w.retire(higher).await;
        let away = w.start(ScanScope::Inventory).await;
        w.interrupt(away).await;
        let back = w.start(ScanScope::Inventory).await;
        w.interrupt(back).await;
        let other = w.alias("other.mkv").await;
        w.skip_film().await;
        sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=NULL WHERE id=?")
            .bind(i64::try_from(away.0).unwrap())
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        sqlx::query("UPDATE file_locations SET provider_relative_locator='film.mkv' WHERE id=?")
            .bind(other)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let id = voom_core::InventoryEntryId(1);
        for moves in [3, 2] {
            // Leave the root, return to a different address by the
            // interrupted start, then rename after the competing file.
            sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                .bind(moves)
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let selection = SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id).await;
            let listing =
                SqliteScanSessionRepo::inventory_page_in_tx(&mut w.tx, w.root, None, 1).await;
            if moves == 3 {
                assert!(selection.unwrap().0.missing);
                assert!(listing.unwrap()[0].missing);
            } else {
                assert!(matches!(selection, Err(VoomError::Database { .. })));
                assert!(matches!(listing, Err(VoomError::Database { .. })));
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_requires_protection_for_a_surviving_held_location() {
        for renamed in [true, false] {
            let mut w = Walks::new().await;
            w.selected().await;
            w.skip_film().await;
            w.legacy(film(1), false).await;
            if renamed {
                // Acquiring the hold at the relist reserves the only move
                // for later. The file had to survive at the original path.
                w.move_film("renamed.mkv").await;
            }
            assert!(w.proof().await.0.is_some());
            let id = voom_core::InventoryEntryId(1);
            SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id)
                .await
                .unwrap();
            sqlx::query("UPDATE inventory_entries SET withheld_location_id=?,verified_at=NULL,verified_session_id=NULL")
                .bind(w.location).execute(w.tx.raw_conn()).await.unwrap();
            let selection = SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id).await;
            w.tx.commit().await.unwrap();
            let listing = w.repo.inventory_page(w.root, None, 1).await;
            assert!(
                matches!(listing, Err(VoomError::Database { .. })),
                "renamed={renamed}: {listing:?}"
            );
            assert!(
                matches!(selection, Err(VoomError::Database { .. })),
                "renamed={renamed}: {selection:?}"
            );
        }
    }

    #[tokio::test]
    async fn inventory_projection_changed_relist_needs_no_readable_omission() {
        let mut w = Walks::new().await;
        w.selected().await;
        w.skip_film().await;
        // A changed size clears proof independently of the unread walk.
        w.legacy(film(2), false).await;
        w.move_film("renamed.mkv").await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        let id = voom_core::InventoryEntryId(1);
        SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id)
            .await
            .unwrap();
        w.tx.commit().await.unwrap();
        assert_eq!(
            w.repo.inventory_page(w.root, None, 1).await.unwrap()[0].id,
            id
        );
    }

    #[tokio::test]
    async fn inventory_projection_accepts_an_omission_before_arrival_or_after_a_move() {
        for moved in [true, false] {
            let mut w = Walks::new().await;
            w.selected().await;
            if moved {
                w.move_film("other.mkv").await;
            } else {
                w.retire(w.location).await;
            }
            let gap = w.start(ScanScope::Full).await;
            if moved {
                w.record(gap, vec![observation("other.mkv")], false)
                    .await
                    .unwrap();
            }
            w.finish(gap).await;
            if moved {
                w.move_film("film.mkv").await;
            } else {
                w.alias("film.mkv").await;
            }
            w.legacy(film(1), false).await;
            w.tx.commit().await.unwrap();
            let page = w.repo.inventory_page(w.root, None, 1).await.unwrap();
            assert!(!page[0].missing && page[0].verified_at.is_none());
        }
    }

    #[tokio::test]
    async fn inventory_projection_shares_paged_protection_for_matching_holds() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let limit = usize::try_from(super::super::COMPLETION_LEDGER_PAGE_SIZE).unwrap();
        w.tx.commit().await.unwrap();
        let primary = seed_rooted_location(&pool, w.root, "primary.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.add_bundle(Some(primary)).await;
        let mut listings = vec![film(1)];
        for n in 0..limit {
            let name = format!("alias-{n}.mkv");
            w.alias(&name).await;
            listings.push(observation(&name));
        }
        // Two independently verified aliases need a viable primary. The
        // third uses explicit sidecar evidence from the same full walk.
        for listing in &listings[..3] {
            let mut proof = listing.clone();
            proof.evidence = full(1).evidence;
            let verify = w
                .start(ScanScope::Verify(proof.provider_relative_locator.clone()))
                .await;
            w.record(verify, vec![proof], true).await.unwrap();
            w.finish(verify).await;
        }
        let gap = w.start(ScanScope::Full).await;
        w.record(
            gap,
            vec![
                observation("primary.mkv"),
                with_sidecars("other.mkv", &["alias-1.mkv".to_owned()]),
            ],
            false,
        )
        .await
        .unwrap();
        w.finish(gap).await;
        let current = w.start(ScanScope::Inventory).await;
        // Force the other active holds by changing the size.
        for item in &mut listings[3..] {
            item.size_bytes = 2;
        }
        w.record(current, listings, false).await.unwrap();
        w.finish(current).await;
        w.tx.commit().await.unwrap();
        PRIMARY_CANDIDATES.set(0);
        w.repo.inventory_page(w.root, None, 1).await.unwrap();
        let one = PRIMARY_CANDIDATES.get();
        SIDECAR_PAGES.set((0, 0));
        PRIMARY_CANDIDATES.set(0);
        let page = w.repo.inventory_page(w.root, None, 3).await.unwrap();
        assert!(page.iter().all(|e| !e.missing && e.verified_at.is_none()));
        assert_eq!(
            SIDECAR_PAGES.get(),
            (1, 1),
            "read matched payload once per page"
        );
        let shared = PRIMARY_CANDIDATES.get();
        assert!(
            one > 0 && shared < 2 * one,
            "one alias {one}, three aliases {shared}"
        );
    }

    #[tokio::test]
    async fn inventory_projection_checks_the_protecting_primary_retirement_time() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.tx.commit().await.unwrap();
        let primary = seed_rooted_location(&pool, w.root, "primary.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.add_bundle(Some(primary)).await;
        // The primary is never a watermark witness.
        w.alias("higher.mkv").await;
        w.selected().await;
        let gap = w.start(ScanScope::Full).await;
        w.record(
            gap,
            vec![observation("primary.mkv"), observation("higher.mkv")],
            false,
        )
        .await
        .unwrap();
        w.finish(gap).await;
        w.legacy(film(1), false).await;
        let retirement = w.start(ScanScope::Full).await;
        w.record(retirement, vec![observation("higher.mkv")], false)
            .await
            .unwrap();
        w.finish_skipping_film(retirement).await;
        let id = voom_core::InventoryEntryId(1);
        SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id)
            .await
            .unwrap();
        w.tx.commit().await.unwrap();
        // Reject inconsistent and undecodable timestamps without
        // including the stored value in either diagnostic.
        for value in ["2001-01-01T00:00:00Z", "bad-time"] {
            let mut tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let changed = sqlx::query(
                "UPDATE file_locations SET retired_at=?
                 WHERE id=? AND retired_by_scan_session_id IS NOT NULL",
            )
            .bind(value)
            .bind(primary)
            .execute(tx.raw_conn())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            let selection = SqliteScanSessionRepo::inventory_selection_in_tx(&mut tx, id)
                .await
                .unwrap_err();
            tx.commit().await.unwrap();
            let listing = w.repo.inventory_page(w.root, None, 1).await.unwrap_err();
            for error in [selection, listing] {
                assert!(matches!(error, VoomError::Database { .. }));
                assert!(!error.to_string().contains(value));
            }
        }
    }

    #[tokio::test]
    async fn inventory_projection_first_legacy_listing_can_follow_a_retirement() {
        let mut w = Walks::new().await;
        let source = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(source, 0, 'a', vec![full(1)]))
            .await
            .unwrap();
        w.finish(source).await;
        let gap = w.start(ScanScope::Full).await;
        w.finish(gap).await;
        w.alias("film.mkv").await;
        // No earlier inventory entry existed. The first matching legacy
        // listing need not hold a replacement with the same size.
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, (None, None));
        w.tx.commit().await.unwrap();
        assert!(
            w.repo.inventory_page(w.root, None, 1).await.unwrap()[0]
                .verified_at
                .is_none()
        );
    }

    #[tokio::test]
    async fn inventory_projection_legacy_listing_requires_a_differently_sized_successor() {
        let mut w = Walks::new().await;
        let source = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(source, 0, 'a', vec![full(1)]))
            .await
            .unwrap();
        w.finish(source).await;
        let gap = w.start(ScanScope::Full).await;
        w.finish(gap).await;
        let successor = w.alias("film.mkv").await;
        w.legacy(film(2), false).await;
        assert_eq!(w.proof().await, (None, Some(successor)));
        let entry = sqlx::query_scalar::<_, i64>(
            "UPDATE inventory_entries SET withheld_location_id=NULL RETURNING id",
        )
        .fetch_one(w.tx.raw_conn())
        .await
        .unwrap();
        let id = voom_core::InventoryEntryId(u64::try_from(entry).unwrap());
        assert!(matches!(
            SqliteScanSessionRepo::inventory_selection_in_tx(&mut w.tx, id).await,
            Err(VoomError::Database { .. })
        ));
        w.tx.commit().await.unwrap();
        assert!(matches!(
            w.repo.inventory_page(w.root, None, 1).await,
            Err(VoomError::Database { .. })
        ));
    }

    #[tokio::test]
    async fn inventory_projection_preserves_pre_index_full_sightings() {
        for (marked, size) in [(false, 1), (true, 1), (false, 2), (true, 2)] {
            let (pool, db) = fresh_pool().await;
            remove_batch_update_guard(&pool).await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let first = w.start(ScanScope::Full).await;
            // Both acceptance formats predate the first indexed sighting.
            w.repo
                .accepted_batch_in_tx(&mut w.tx, batch(first, 0, 'a', vec![full(size)]))
                .await
                .unwrap();
            w.finish(first).await;
            if !marked {
                sqlx::query("UPDATE scan_observation_batches SET published_at_acceptance=0")
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
            }
            w.legacy(film(size), false).await;
            if size == 2 {
                // A protected replacement can skip stream normalization.
                let changed = sqlx::query(
                    "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                 '$.probe_snapshot',json_object('streams',json_array(json_object())))
                 WHERE scan_session_id=?",
                )
                .bind(i64::try_from(first.0).unwrap())
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
                assert_eq!(changed.rows_affected(), 1);
            }
            let id: i64 = sqlx::query_scalar("SELECT id FROM inventory_entries")
                .fetch_one(w.tx.raw_conn())
                .await
                .unwrap();
            let (entry, rev) = SqliteScanSessionRepo::inventory_selection_in_tx(
                &mut w.tx,
                voom_core::InventoryEntryId(u64::try_from(id).unwrap()),
            )
            .await
            .unwrap();
            assert_eq!((entry.verified_at, rev), (None, None));
            w.tx.commit().await.unwrap();
            let page = w.repo.inventory_page(w.root, None, 1).await.unwrap();
            assert_eq!(page[0].verified_at, None);
            // The marker dates publication, never the evidence format.
            let mut tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let changed = sqlx::query(
                "UPDATE scan_observations SET evidence_json=json_set(evidence_json,'$.modified_at','bad-time')
                 WHERE scan_session_id=?",
            )
            .bind(i64::try_from(first.0).unwrap())
            .execute(tx.raw_conn())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            let selected = SqliteScanSessionRepo::inventory_selection_in_tx(&mut tx, page[0].id)
                .await
                .unwrap_err();
            tx.commit().await.unwrap();
            let listed = w.repo.inventory_page(w.root, None, 1).await.unwrap_err();
            for error in [selected, listed] {
                assert!(matches!(error, VoomError::Database { .. }));
                assert!(!error.to_string().contains("bad-time"));
            }
        }
    }

    #[tokio::test]
    async fn first_inventory_does_not_invent_proof_for_a_pre_index_full_batch() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        // A scoped session on another root is not an index witness here.
        w.tx.commit().await.unwrap();
        let original = w.root;
        w.root = seed_second_root(&pool).await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.legacy(film(1), false).await;
        w.root = original;

        let first = w.start(ScanScope::Full).await;
        // Before inventory_entries existed, full acceptance left the
        // observation ledger without projecting any inventory references.
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(first, 0, 'a', vec![full(1)]))
            .await
            .unwrap();
        w.finish(first).await;
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, (None, None));
    }

    #[tokio::test]
    async fn inherited_retirement_epoch() {
        for unread_walks in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.selected().await;
            for _ in 0..unread_walks {
                let walk = w.start(ScanScope::Full).await;
                let mut input = w.completion_input(walk).await;
                input.unread.push(film(1).provider_relative_locator);
                let prepared = w
                    .repo
                    .prepare_completion_in_tx(&mut w.tx, input)
                    .await
                    .unwrap();
                let result = w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
                assert!(result.retired_location_ids.is_empty());
                assert!(w.proof().await.0.is_some());
            }
            let retirement = w.start(ScanScope::Full).await;
            w.finish(retirement).await;
            assert_eq!(w.proof().await.0, None);
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            assert_eq!(w.proof().await, (None, None));
            w.prepare(id).await;
            // Session 3 is either the retiring walk or an intermediate unread one.
            // The two sightings and first unread walk still agree on epoch 1.
            w.rejects_completion(
                &pool,
                id,
                "UPDATE scan_sessions SET root_epoch=0 WHERE id=3",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn a_later_delivery_cannot_disprove_an_earlier_publication() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.selected().await;
        let proof = w.proof().await;
        sqlx::query("UPDATE file_locations SET retired_at='1970-01-01T00:02:00Z', epoch=1")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        w.tx.commit().await.unwrap();
        let later = seed_rooted_location(&pool, w.root, "film.mkv").await;
        assert!(later > w.location);
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, proof);
    }

    #[tokio::test]
    async fn empty_inventory_does_not_rescan_retirements_for_every_page() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        async fn work(count: usize, interruptions: usize, bundled: bool) -> usize {
            let mut w = Walks::new().await;
            let paths: Vec<_> = (0..count).map(|i| format!("{i}.mkv")).collect();
            sqlx::query(
                "INSERT INTO file_locations (file_version_id, address_state, storage_root_id,
                    provider_relative_locator, observed_at, epoch)
                 SELECT f.file_version_id, 'rooted', f.storage_root_id, p.value, f.observed_at, 0
                 FROM file_locations f CROSS JOIN json_each(?) p WHERE f.id=?",
            )
            .bind(serde_json::to_string(&paths).unwrap())
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            let first = w.start(ScanScope::Inventory).await;
            // Isolate the cost of sharing a retired mark across starts
            // from the cost of reading a growing index.
            let indexed = if interruptions == 0 { count } else { 1 };
            for page in paths[..indexed].chunks(512) {
                w.record(first, page.iter().map(|p| observation(p)).collect(), false)
                    .await
                    .unwrap();
            }
            w.finish(first).await;
            for _ in 0..interruptions {
                let interrupted = w.start(ScanScope::Inventory).await;
                w.interrupt(interrupted).await;
            }
            let full = w.start(ScanScope::Full).await;
            w.finish(full).await;
            let id = w.start(ScanScope::Inventory).await;
            if bundled {
                w.add_bundle(None).await;
            }
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            w.tx.raw_conn()
                .lock_handle()
                .await
                .unwrap()
                .set_progress_handler(1000, move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    true
                });
            w.prepare(id).await;
            calls.load(Ordering::Relaxed)
        }

        // Exercise the same bounds with and without primary lookup.
        for bundled in [false, true] {
            // Count SQLite VM steps, independent of host speed and writer contention.
            // Four times the entries must not cause sixteen times the work.
            let small = work(512, 0, bundled).await;
            let large = work(2048, 0, bundled).await;
            assert!(large < small * 7, "thousands of steps: {small} -> {large}");

            // The extra work for a larger retirement should be independent
            // of how many 256-start pages share its highest location.
            let one_page = work(4096, 1, bundled).await - work(512, 1, bundled).await;
            let four_pages = work(4096, 768, bundled).await - work(512, 768, bundled).await;
            assert!(
                four_pages < 2 * one_page,
                "thousands of steps: {one_page} -> {four_pages}"
            );
        }
    }

    impl Walks {
        async fn alias(&mut self, name: &str) -> i64 {
            sqlx::query(
                "INSERT INTO file_locations(file_version_id, address_state, storage_root_id,
                 provider_relative_locator, observed_at)
                 SELECT file_version_id, address_state, storage_root_id, ?, observed_at
                 FROM file_locations WHERE id=?",
            )
            .bind(name)
            .bind(self.location)
            .execute(self.tx.raw_conn())
            .await
            .unwrap()
            .last_insert_rowid()
        }

        async fn retire(&mut self, location: i64) {
            sqlx::query(
                "UPDATE file_locations SET retired_at=observed_at, epoch=epoch+1 WHERE id=?",
            )
            .bind(location)
            .execute(self.tx.raw_conn())
            .await
            .unwrap();
        }
    }

    const LOST_HOLD: &str = "UPDATE inventory_entries SET withheld_location_id=NULL";

    #[tokio::test]
    async fn inventory_hold_first_size_rejects_a_forged_equal_size_hold() {
        for moved in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            assert_eq!(w.proof().await, (None, None));
            let target = w.location;
            if moved {
                // Leave no live occupant to disprove the hold by ID order.
                sqlx::query("UPDATE file_locations SET provider_relative_locator='alias.mkv', epoch=1 WHERE id=?")
                    .bind(target)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
            }
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                &format!("UPDATE inventory_entries SET withheld_location_id={target}"),
            )
            .await;
        }
    }

    async fn moved_hold(
        pool: &sqlx::SqlitePool,
        db: voom_test_support::TempDatabase,
    ) -> (Walks, ScanSessionId) {
        seed_test_storage_root(pool).await.unwrap();
        let other = seed_second_root(pool).await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        // A higher watermark leaves the original free to move across roots.
        assert!(w.alias("watermark.mkv").await > w.location);
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        sqlx::query(
            "UPDATE file_locations SET storage_root_id=?, provider_relative_locator='away.mkv',
             epoch=1 WHERE id=?",
        )
        .bind(i64::try_from(other.0).unwrap())
        .bind(w.location)
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.prepare(id).await;
        (w, id)
    }

    #[tokio::test]
    async fn inventory_hold_move_requires_an_existing_destination_root() {
        let (pool, db) = fresh_pool().await;
        let (w, id) = moved_hold(&pool, db).await;
        w.rejects_completion(
            &pool,
            id,
            "UPDATE file_locations SET storage_root_id=999999
             WHERE provider_relative_locator='away.mkv'",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_move_requires_a_complete_rooted_address() {
        for change in [
            "UPDATE file_locations SET storage_root_id=NULL WHERE id=?",
            "UPDATE file_locations SET legacy_kind='historical' WHERE id=?",
            "UPDATE file_locations SET legacy_locator='legacy' WHERE id=?",
            "UPDATE file_locations SET provider_relative_locator=NULL WHERE id=?",
            "UPDATE file_locations SET address_state='unassigned_legacy' WHERE id=?",
        ] {
            let (pool, db) = fresh_pool().await;
            let (mut w, id) = moved_hold(&pool, db).await;
            w.tx.commit().await.unwrap();
            let affected = with_check_constraints_disabled(&pool, move |connection| {
                Box::pin(async move {
                    sqlx::query(change)
                        .bind(w.location)
                        .execute(connection)
                        .await
                })
            })
            .await
            .unwrap();
            assert_eq!(affected.rows_affected(), 1);
            let before = references(&pool).await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.assert_rejection(&pool, id, change, before).await;
        }
    }

    const MISSING_VERSION: &str = "UPDATE file_locations SET file_version_id=999999";

    #[tokio::test]
    async fn inventory_hold_first_size_requires_the_moved_held_version() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        sqlx::query("UPDATE file_locations SET provider_relative_locator='away.mkv', epoch=1")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.prepare(id).await;
        // A missing held version cannot establish a conflicting size.
        w.rejects_completion(&pool, id, MISSING_VERSION).await;
    }

    #[tokio::test]
    async fn inventory_hold_first_size_distinguishes_a_zero_byte_version_from_a_missing_one() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        sqlx::query("UPDATE file_versions SET size_bytes=0")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(0)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, None));
        w.prepare(id).await;
        // A dangling reference cannot justify the same equal-size exception.
        w.rejects_completion(&pool, id, MISSING_VERSION).await;
    }

    #[tokio::test]
    async fn inventory_hold_first_size_must_withhold_a_conflicting_delivery() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.prepare(id).await;
        w.rejects_completion(&pool, id, LOST_HOLD).await;
    }

    #[tokio::test]
    async fn inventory_hold_first_size_can_be_certain_despite_an_ambiguous_predecessor() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(first, 0, 'a', vec![full(1)]))
            .await
            .unwrap();
        w.finish(first).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        // The full batch could predate the index. Both a first conflicting
        // listing and a change from full(1) must hold these bytes.
        w.prepare(id).await;
        w.rejects_completion(&pool, id, LOST_HOLD).await;
    }

    #[tokio::test]
    async fn inventory_hold_first_size_can_follow_an_earlier_unproven_index() {
        let mut w = Walks::new().await;
        w.legacy(full(2), false).await;
        // This batch did populate the index, though the later reference
        // replaces the only independent proof. First-size rules alone fail.
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
    }

    #[tokio::test]
    async fn inventory_hold_first_size_checks_moved_and_retired_aliases() {
        for retired in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let alias = w.alias("alias.mkv").await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(2)], false).await.unwrap();
            sqlx::query("UPDATE file_locations SET provider_relative_locator='moved.mkv', epoch=1 WHERE id=?")
                .bind(w.location).execute(w.tx.raw_conn()).await.unwrap();
            if retired {
                w.retire(w.location).await;
                w.retire(alias).await;
            }
            // The first location really moved. The second lacks a move
            // even if its epoch was incremented once for retirement.
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                &format!("UPDATE inventory_entries SET withheld_location_id={alias}"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_change_requires_reacquisition_after_a_protected_full() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        w.legacy(full(2), false).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.prepare(id).await;
        w.rejects_completion(&pool, id, LOST_HOLD).await;
    }

    #[tokio::test]
    async fn inventory_hold_delivery_order_excludes_a_higher_alias_after_an_empty_start() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.retire(w.location).await;
        let id = w.start(ScanScope::Inventory).await;
        let occupant = w.alias("film.mkv").await;
        let alias = w.alias("other.mkv").await;
        sqlx::query(
            "UPDATE file_locations SET provider_relative_locator='alias.mkv', epoch=1 WHERE id=?",
        )
        .bind(alias)
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        w.record(id, vec![film(2)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, Some(occupant)));
        w.prepare(id).await;
        // The first delivery was already at the address when the
        // second ID came into existence. There was no free slot.
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={alias}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_delivery_order_allows_a_lower_alias_to_move_before_replacement() {
        let mut w = Walks::new().await;
        w.retire(w.location).await;
        let id = w.start(ScanScope::Inventory).await;
        let original = w.alias("film.mkv").await;
        w.record(id, vec![film(2)], false).await.unwrap();
        sqlx::query(
            "UPDATE file_locations SET provider_relative_locator='alias.mkv', epoch=1 WHERE id=?",
        )
        .bind(original)
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        w.alias("film.mkv").await;
        assert_eq!(w.proof().await, (None, Some(original)));
        w.finish(id).await;
    }

    #[tokio::test]
    async fn inventory_hold_first_size_requires_a_processed_predecessor_to_waive_the_exception() {
        let (pool, db) = fresh_pool().await;
        remove_batch_update_guard(&pool).await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(first, 0, 'a', vec![full(2)]))
            .await
            .unwrap();
        w.finish(first).await;
        sqlx::query("UPDATE scan_observation_batches SET published_at_acceptance=0")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(1)], false).await.unwrap();
        w.prepare(id).await;
        // Unlike a processed batch, this full walk cannot have created
        // an index entry to turn an equal first size into a change.
        let location = w.location;
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={location}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_change_must_acquire_even_an_equal_live_size() {
        for field in ["size", "modified", "identity", "epoch"] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let mut prior = film(1);
            match field {
                "size" => prior.size_bytes = 2,
                "modified" => prior.modified_at += time::Duration::seconds(1),
                "identity" => prior.provider_object_identity = "prior".to_owned(),
                _ => {}
            }
            w.legacy(prior, false).await;
            if field == "epoch" {
                sqlx::query("UPDATE scan_sessions SET root_epoch=0")
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
            }
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            assert_eq!(w.proof().await, (None, Some(w.location)));
            w.prepare(id).await;
            w.rejects_completion(&pool, id, LOST_HOLD).await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_change_leaves_an_unchanged_equal_first_listing_unheld() {
        let mut w = Walks::new().await;
        w.legacy(film(1), false).await;
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, (None, None));
    }

    // Put the two constrained entries on opposite sides of the page
    // boundary. The padding has no live delivery to constrain indexing.
    fn separated_listings(size: u64) -> Vec<ScanObservation> {
        let mut files = vec![film(size)];
        for n in 0..255 {
            files.push(observation(&format!("pad-{n}.mkv")));
        }
        let mut last = observation("z.mkv");
        last.size_bytes = size;
        files.push(last);
        files
    }

    #[tokio::test]
    async fn inventory_hold_batch_cannot_mix_indexed_and_first_listings_across_pages() {
        for lost in ["film.mkv", "z.mkv"] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.alias("z.mkv").await;
            let full = w.start(ScanScope::Full).await;
            w.record(full, separated_listings(2), false).await.unwrap();
            w.finish(full).await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, separated_listings(1), false).await.unwrap();
            // Both changed sizes require a hold if this batch was indexed.
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                &format!("{LOST_HOLD} WHERE provider_relative_locator='{lost}'"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_batch_accepts_two_equal_first_sizes_before_indexing() {
        let (pool, db) = fresh_pool().await;
        remove_batch_update_guard(&pool).await;
        let mut w = Walks::from_database(pool, db).await;
        w.alias("z.mkv").await;
        let full = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(full, 0, 'a', separated_listings(2)))
            .await
            .unwrap();
        w.finish(full).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, separated_listings(1), false).await.unwrap();
        w.prepare(id).await;
        // A legacy batch need never have supplied an indexed timestamp.
        sqlx::query(
            "UPDATE scan_observation_batches SET accepted_at='bad' WHERE scan_session_id=?",
        )
        .bind(i64::try_from(full.0).unwrap())
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        w.finish(id).await;
    }

    #[tokio::test]
    async fn inventory_hold_batch_cannot_stop_indexing_after_a_required_change() {
        for separate_sessions in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.alias("z.mkv").await;
            let first = w.start(ScanScope::Full).await;
            w.repo
                .accepted_batch_in_tx(&mut w.tx, batch(first, 0, 'a', vec![film(2)]))
                .await
                .unwrap();
            let second = if separate_sessions {
                w.interrupt(first).await;
                w.start(ScanScope::Full).await
            } else {
                first
            };
            let mut z = observation("z.mkv");
            z.size_bytes = 2;
            w.record(second, vec![z], false).await.unwrap();
            w.interrupt(second).await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1), observation("z.mkv")], false)
                .await
                .unwrap();
            // The newer batch created z first. A legacy film followed by
            // an indexed z is valid even in this reverse entry order.
            w.prepare(id).await;
            let location = w.location;
            w.rejects_completion(
                &pool,
                id,
                &format!(
                    "UPDATE inventory_entries SET withheld_location_id=
                 CASE WHEN provider_relative_locator='film.mkv' THEN {location} END"
                ),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_batch_lower_delivery_is_proven_by_a_higher_hold() {
        for earlier_batch in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.retire(w.location).await;
            let full = w.start(ScanScope::Full).await;
            w.record(full, separated_listings(2), false).await.unwrap();
            w.finish(full).await;
            let id = w.start(ScanScope::Inventory).await;
            w.alias("film.mkv").await;
            w.alias("z.mkv").await;
            let mut listings = separated_listings(1);
            if earlier_batch {
                w.record(id, vec![listings.pop().unwrap()], false)
                    .await
                    .unwrap();
            }
            w.record(id, listings, false).await.unwrap();
            w.prepare(id).await;
            // z's higher ID proves film existed by this lookup despite
            // the empty start. Its hold also requires indexing the full batch.
            w.rejects_completion(&pool, id,
                "UPDATE inventory_entries SET withheld_location_id=NULL WHERE provider_relative_locator='film.mkv'"
            ).await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_batch_does_not_borrow_delivery_from_later_acceptance() {
        for separate_acceptances in [false, true] {
            let mut w = Walks::new().await;
            w.retire(w.location).await;
            let full = w.start(ScanScope::Full).await;
            w.record(full, separated_listings(2), false).await.unwrap();
            w.finish(full).await;
            let id = w.start(ScanScope::Inventory).await;
            let mut listings = separated_listings(1);
            if separate_acceptances {
                let z = listings.pop().unwrap();
                w.record(id, listings, false).await.unwrap();
                w.alias("film.mkv").await;
                w.alias("z.mkv").await;
                w.record(id, vec![z], false).await.unwrap();
            } else {
                w.alias("z.mkv").await;
                w.record(id, listings, false).await.unwrap();
                w.alias("film.mkv").await;
            }
            assert_eq!(w.proof().await, (None, None));
            w.finish(id).await;
        }
    }

    async fn forced_second_source(damage: &str, reverse: bool, separate: bool) {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.alias("z.mkv").await;
        let mut z = observation("z.mkv");
        z.size_bytes = 2;
        if reverse {
            // Create z's entry first, so its predecessor is read before film's.
            let seed = w.start(ScanScope::Full).await;
            w.record(seed, vec![z.clone()], false).await.unwrap();
            w.interrupt(seed).await;
        }
        let mut full = w.start(ScanScope::Full).await;
        w.record(full, vec![film(2)], false).await.unwrap();
        if separate {
            w.interrupt(full).await;
            full = w.start(ScanScope::Full).await;
        }
        w.record(full, vec![z.clone()], false).await.unwrap();
        if separate {
            w.interrupt(full).await;
        } else {
            w.finish(full).await;
        }
        let id = w.start(ScanScope::Inventory).await;
        z.size_bytes = 3;
        w.record(id, vec![film(1), z], false).await.unwrap();
        // Either rule can explain z's hold. Film requires indexing at
        // sequence zero, so the later source must pass every indexed check.
        w.prepare(id).await;
        w.rejects_completion(&pool, id, damage).await;
    }

    #[tokio::test]
    async fn inventory_hold_batch_unmarked_predecessor_excludes_an_earlier_index() {
        forced_second_source(
            "UPDATE scan_observation_batches SET published_at_acceptance=0 WHERE sequence=1",
            false,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_batch_forced_predecessor_needs_a_valid_acceptance_time() {
        for reverse in [false, true] {
            forced_second_source(
                "UPDATE scan_observation_batches SET accepted_at='bad' WHERE sequence=1",
                reverse,
                false,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_batch_forced_start_cannot_lose_an_earlier_live_watermark() {
        forced_second_source(
            "UPDATE scan_sessions SET location_high_watermark_id=NULL
             WHERE id=(SELECT max(id) FROM scan_sessions WHERE scope='full')",
            false,
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_batch_cannot_acquire_one_moved_location_at_two_paths() {
        // First, changed, or either explanation after a pre-index full
        // batch: the same fresh lookup cannot supply both paths.
        for prior in [None, Some(ScanScope::Inventory), Some(ScanScope::Full)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.alias("z.mkv").await;
            if let Some(scope) = prior {
                let id = w.start(scope).await;
                w.record(id, separated_listings(3), false).await.unwrap();
                w.finish(id).await;
            }
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, separated_listings(2), false).await.unwrap();
            // Both original addresses are now empty. Each hold on its
            // own could point at either ID, even on separate pages.
            sqlx::query(
                "UPDATE file_locations SET epoch=epoch+1,
                 provider_relative_locator='away-' || provider_relative_locator",
            )
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                "UPDATE inventory_entries SET withheld_location_id=(
                     SELECT withheld_location_id FROM inventory_entries
                     WHERE provider_relative_locator='film.mkv'
                 ) WHERE provider_relative_locator='z.mkv'",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_batch_allows_reuse_after_move_and_inheritance() {
        for (inherited, unread) in [(false, false), (true, false), (true, true)] {
            let mut w = Walks::new().await;
            let mut id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(2)], false).await.unwrap();
            if inherited {
                w.finish(id).await;
                if unread {
                    w.skip_film().await;
                }
                id = w.start(ScanScope::Inventory).await;
            }
            sqlx::query(
                "UPDATE file_locations SET epoch=epoch+1, provider_relative_locator='z.mkv'",
            )
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            let mut z = observation("z.mkv");
            z.size_bytes = 2;
            // Either a different batch acquired the film hold, or this
            // batch only inherited it. The z lookup is always fresh.
            let listings = if inherited { vec![film(2), z] } else { vec![z] };
            w.record(id, listings, false).await.unwrap();
            let holds: Vec<i64> = sqlx::query_scalar(
                "SELECT withheld_location_id FROM inventory_entries ORDER BY id",
            )
            .fetch_all(w.tx.raw_conn())
            .await
            .unwrap();
            assert_eq!(holds, [w.location, w.location]);
            w.finish(id).await;
        }
    }

    impl Walks {
        async fn skip_film(&mut self) {
            let full = self.start(ScanScope::Full).await;
            self.finish_skipping_film(full).await;
        }

        async fn finish_skipping_film(&mut self, full: ScanSessionId) {
            let mut input = self.completion_input(full).await;
            input.unread.push(film(1).provider_relative_locator);
            let prepared = self
                .repo
                .prepare_completion_in_tx(&mut self.tx, input)
                .await
                .unwrap();
            self.repo
                .complete_in_tx(&mut self.tx, prepared)
                .await
                .unwrap();
        }
    }

    impl Walks {
        async fn move_film(&mut self, path: &str) {
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator=?, epoch=epoch+1 WHERE id=?",
            )
            .bind(path)
            .bind(self.location)
            .execute(self.tx.raw_conn())
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn inventory_hold_one_move_cannot_pay_for_two_departures_across_pages() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(2), false).await;
        w.move_film("away.mkv").await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, separated_listings(2), false).await.unwrap();
        w.prepare(id).await;
        // Film inherited the first lookup. A fresh z lookup is a different
        // batch, but then X would have needed to visit film, z AND away.
        let location = w.location;
        w.rejects_completion(
            &pool,
            id,
            &format!(
                "UPDATE inventory_entries SET withheld_location_id={location}
                      WHERE provider_relative_locator='z.mkv'"
            ),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_moves_reserve_a_separate_increment_for_retirement() {
        for retired in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(2), false).await;
            w.move_film("z.mkv").await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, separated_listings(2), false).await.unwrap();
            w.move_film("away.mkv").await;
            if retired {
                w.retire(w.location).await;
            }
            w.prepare(id).await;
            w.rejects_completion(&pool, id, "UPDATE file_locations SET epoch=epoch-1")
                .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_unchanged_listing_cannot_hide_the_return_trip() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.alias("high.mkv").await;
        w.legacy(film(2), false).await;
        w.move_film("z.mkv").await;
        let partial = w.start(ScanScope::Inventory).await;
        let mut z = observation("z.mkv");
        z.size_bytes = 2;
        w.record(partial, vec![z], false).await.unwrap();
        w.interrupt(partial).await;
        w.move_film("film.mkv").await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        w.prepare(id).await;
        // An interruption cannot omit film. The first lookup there must
        // predate z, even though the latest film sighting came after z.
        w.rejects_completion(&pool, id, "UPDATE file_locations SET epoch=1 WHERE epoch=2")
            .await;
    }

    #[tokio::test]
    async fn inventory_hold_same_root_retirement_rules_out_a_later_fresh_lookup() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.alias("high.mkv").await;
        let full = w.start(ScanScope::Full).await;
        w.finish(full).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(2)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, None));
        w.prepare(id).await;
        let location = w.location;
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={location}"),
        )
        .await;
    }

    impl Walks {
        async fn omit(&mut self, scope: ScanScope) {
            let id = self.start(scope).await;
            self.finish(id).await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_omission_rejects_its_own_retirement() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.selected().await;
        w.omit(ScanScope::Full).await;
        assert_eq!(w.proof().await, (None, None));
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        let location = w.location;
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={location}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_omission_distinguishes_a_null_start_from_cancellation() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        w.omit(ScanScope::Inventory).await;
        let cancelled = w
            .repo
            .insert_requested_in_tx(&mut w.tx, new_session(w.root))
            .await
            .unwrap();
        w.repo
            .terminalize_in_tx(
                &mut w.tx,
                cancelled.id,
                ScanSessionStatus::Cancelled,
                ScanTerminalReason::new("cancelled").unwrap(),
                T0,
            )
            .await
            .unwrap();
        // The primary reader visits this cancellation only with a bundle.
        // Both preparations must accept the missing incarnation.
        let next = w.start(ScanScope::Inventory).await;
        w.prepare(next).await;
        w.add_bundle(None).await;
        w.finish(next).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        w.retire(w.location).await;
        let empty = w.start(ScanScope::Inventory).await;
        w.interrupt(empty).await;
        let delivery = w.alias("film.mkv").await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={delivery}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_one_move_cannot_hide_an_intervening_empty_root() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(2), false).await;
        sqlx::query("UPDATE file_locations SET provider_relative_locator='away.mkv', epoch=1")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let valid = w.start(ScanScope::Inventory).await;
        w.prepare(valid).await;
        w.interrupt(valid).await;
        w.retire(w.location).await;
        let empty = w.start(ScanScope::Inventory).await;
        w.interrupt(empty).await;
        let alias = w.alias("alias.mkv").await;
        sqlx::query("UPDATE file_locations SET epoch=1 WHERE id=?")
            .bind(alias)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        // A single move from film.mkv to alias.mkv cannot have taken
        // this ID off the root at the intervening empty start.
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={alias}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_retired_redirect_must_fit_starts_through_its_last_witness() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(2), false).await;
        w.retire(w.location).await;
        let empty = w.start(ScanScope::Inventory).await;
        w.interrupt(empty).await;
        let later = w.alias("film.mkv").await;
        let witness = w.start(ScanScope::Inventory).await;
        w.interrupt(witness).await;
        w.retire(later).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        // The last witness dates this retirement after the empty start.
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={later}"),
        )
        .await;
    }

    const OTHER_INC: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

    impl Walks {
        async fn start_other_full(&mut self, owner: NodeId) -> ScanSessionId {
            let mut request = new_session(self.root);
            request.owner_node_id = owner;
            let id = self
                .repo
                .insert_scoped_in_tx(&mut self.tx, request, &ScanScope::Full)
                .await
                .unwrap()
                .id;
            self.repo
                .start_in_tx(
                    &mut self.tx,
                    id,
                    OTHER_INC.parse().unwrap(),
                    T0 + time::Duration::minutes(5),
                    T0,
                )
                .await
                .unwrap();
            id
        }

        async fn finish_other_full(
            &mut self,
            owner: NodeId,
            id: ScanSessionId,
            keep_high: bool,
            retired: i64,
        ) {
            let mut input = self.completion_input(id).await;
            input.expected_owner_node_id = owner;
            input.expected_owner_incarnation_id = OTHER_INC.parse().unwrap();
            if keep_high {
                input
                    .unread
                    .push(observation("high-b.mkv").provider_relative_locator);
            }
            let prepared = self
                .repo
                .prepare_completion_in_tx(&mut self.tx, input)
                .await
                .unwrap();
            let result = self
                .repo
                .complete_in_tx(&mut self.tx, prepared)
                .await
                .unwrap();
            assert_eq!(
                result.retired_location_ids,
                [voom_core::FileLocationId(retired.try_into().unwrap())]
            );
        }
    }

    #[derive(Clone, Copy)]
    enum ForeignDamage {
        Observed,
        RetiredMark,
        Owner,
        LaterOwner,
        Unassigned,
        LaterCount,
    }

    async fn overlapping_roots(damage: ForeignDamage) {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.tx.commit().await.unwrap();
        let other = seed_second_root(&pool).await;
        // SQLite can decode a NULL integer as zero. Prove node zero
        // itself works before removing that assignment from the root.
        let owner = if matches!(damage, ForeignDamage::Unassigned) {
            NodeId(0)
        } else {
            NodeId(9_000_002)
        };
        seed_scan_owner(&pool, owner, OTHER_INC).await;
        sqlx::query("UPDATE library_roots SET owner_node_id=? WHERE id=?")
            .bind(i64::try_from(owner.0).unwrap())
            .bind(i64::try_from(other.0).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        let old = seed_rooted_location(&pool, other, "old-b.mkv").await;
        let high = seed_rooted_location(&pool, other, "high-b.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        let original = w.root;
        assert!(w.alias("high-a.mkv").await > w.location);
        assert!(high > old && old > w.location);
        w.root = other;
        let prior = w.start_other_full(owner).await;
        w.finish_other_full(owner, prior, true, old).await;
        let foreign = w.start_other_full(owner).await;
        w.root = original;
        w.legacy(film(2), false).await;
        sqlx::query("UPDATE file_locations SET storage_root_id=?, epoch=epoch+1 WHERE id=?")
            .bind(i64::try_from(other.0).unwrap())
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        w.root = other;
        w.record(foreign, vec![observation("seen.mkv")], false)
            .await
            .unwrap();
        w.finish_other_full(owner, foreign, true, w.location).await;
        w.root = original;
        let id = w.start(ScanScope::Inventory).await;
        // B's first retirement predates A's acquisition. B's last one
        // follows the currently running A start. Both orders are valid.
        w.prepare(id).await;
        w.root = other;
        let later = w.start_other_full(owner).await;
        w.finish_other_full(owner, later, false, high).await;
        w.root = original;
        w.prepare(id).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        let damage = match damage {
            ForeignDamage::Observed => format!(
                "UPDATE file_locations SET provider_relative_locator='seen.mkv' WHERE id={}",
                w.location
            ),
            ForeignDamage::RetiredMark => format!(
                "UPDATE scan_sessions SET location_high_watermark_id={old} WHERE id={foreign}"
            ),
            ForeignDamage::Owner | ForeignDamage::LaterOwner => {
                let scan = if matches!(damage, ForeignDamage::Owner) {
                    foreign
                } else {
                    later
                };
                // A valid pair for A cannot authorize a retirement on B.
                format!(
                    "UPDATE scan_sessions SET owner_node_id=9000001, owner_incarnation_id='{INC}' WHERE id={scan}"
                )
            }
            ForeignDamage::Unassigned => format!(
                "UPDATE library_roots SET state='unassigned', owner_node_id=NULL,
                 activation_identity=NULL WHERE id={other}"
            ),
            ForeignDamage::LaterCount => {
                format!("UPDATE scan_sessions SET retired_location_count=0 WHERE id={later}")
            }
        };
        w.rejects_completion(&pool, id, &damage).await;
    }

    #[tokio::test]
    async fn inventory_hold_earlier_foreign_scan_can_retire_after_a_move() {
        overlapping_roots(ForeignDamage::Observed).await;
    }

    #[tokio::test]
    async fn inventory_hold_foreign_start_cannot_name_an_already_retired_mark() {
        overlapping_roots(ForeignDamage::RetiredMark).await;
    }

    #[tokio::test]
    async fn inventory_hold_foreign_retirement_requires_the_destination_owner() {
        overlapping_roots(ForeignDamage::Owner).await;
    }

    #[tokio::test]
    async fn inventory_hold_foreign_mark_retirement_requires_the_destination_owner() {
        overlapping_roots(ForeignDamage::LaterOwner).await;
    }

    #[tokio::test]
    async fn inventory_hold_foreign_owner_zero_is_distinct_from_no_owner() {
        overlapping_roots(ForeignDamage::Unassigned).await;
    }

    #[tokio::test]
    async fn inventory_hold_foreign_mark_retirement_requires_the_actual_count() {
        overlapping_roots(ForeignDamage::LaterCount).await;
    }

    #[tokio::test]
    async fn inventory_hold_one_round_trip_can_span_several_interrupted_starts() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.tx.commit().await.unwrap();
        let other = seed_second_root(&pool).await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        let high = w.alias("high.mkv").await;
        w.legacy(film(2), false).await;
        w.retire(high).await;
        for root in [other, w.root] {
            sqlx::query("UPDATE file_locations SET storage_root_id=?, epoch=epoch+1 WHERE id=?")
                .bind(i64::try_from(root.0).unwrap())
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            if root == other {
                for _ in 0..2 {
                    let empty = w.start(ScanScope::Inventory).await;
                    w.interrupt(empty).await;
                }
            }
        }
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(&pool, id, "UPDATE file_locations SET epoch=1 WHERE epoch=2")
            .await;
    }

    #[tokio::test]
    async fn inventory_hold_on_a_missing_path_can_require_a_return_to_the_destination() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(2), false).await;
        let both = w.start(ScanScope::Inventory).await;
        w.record(both, vec![film(2), observation("z.mkv")], false)
            .await
            .unwrap();
        w.finish(both).await;
        // A later inventory omits z and sees X there. Film is still
        // unchanged. X must have left film before it could return.
        w.move_film("z.mkv").await;
        w.legacy(film(2), false).await;
        w.move_film("film.mkv").await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(&pool, id, "UPDATE file_locations SET epoch=1")
            .await;
    }

    #[tokio::test]
    async fn inventory_hold_assignment_cannot_acquire_one_id_twice_across_pages() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.alias("z.mkv").await;
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, separated_listings(1), false).await.unwrap();
        w.finish(first).await;
        w.omit(ScanScope::Inventory).await;
        sqlx::query(
            "UPDATE file_locations SET epoch=epoch+4,
            provider_relative_locator='away-' || provider_relative_locator",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        let location = w.location;
        w.rejects_completion(&pool, id,
            &format!("UPDATE inventory_entries SET withheld_location_id={location} WHERE provider_relative_locator='z.mkv'")
        ).await;
    }

    #[tokio::test]
    async fn inventory_hold_assignment_requires_the_same_paths_and_trips_across_pages() {
        for reverse in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.retire(w.location).await;
            let mut files = separated_listings(1);
            files.push(observation("b.mkv"));
            if reverse {
                files.reverse();
            }
            let first = w.start(ScanScope::Inventory).await;
            w.record(first, files, false).await.unwrap();
            w.finish(first).await;
            // Allocate the ID above the initial mark. Its final address
            // and later retirement are known, unlike its earlier visits.
            let held = w.alias("z.mkv").await;
            w.retire(held).await;
            for (n, names) in [
                vec!["film.mkv"],
                vec!["b.mkv"],
                vec!["b.mkv"],
                vec!["film.mkv", "z.mkv"],
            ]
            .into_iter()
            .enumerate()
            {
                if n == 1 {
                    let low = w.start(ScanScope::Inventory).await;
                    w.interrupt(low).await;
                }
                // Each higher alias retires at its own full walk.
                w.alias("high.mkv").await;
                let members = names.into_iter().map(str::to_owned).collect::<Vec<_>>();
                w.legacy(with_sidecars("primary.mkv", &members), false)
                    .await;
            }
            sqlx::query(
                "UPDATE inventory_entries SET withheld_location_id=?
                WHERE provider_relative_locator IN ('film.mkv','b.mkv','z.mkv')",
            )
            .bind(held)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            sqlx::query("UPDATE file_locations SET epoch=4 WHERE id=?")
                .bind(held)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let id = w.start(ScanScope::Inventory).await;
            // A must precede the empty start. The B walks cannot
            // cover A, and C needs the only remaining offer for A.
            w.prepare(id).await;
            let mut wrong = w.completion_input(id).await;
            wrong.observation_count += 1;
            assert!(matches!(
                w.repo.prepare_completion_in_tx(&mut w.tx, wrong).await,
                Err(VoomError::Conflict(_))
            ));
            w.rejects_completion(
                &pool,
                id,
                &format!("UPDATE file_locations SET epoch=3 WHERE id={held}"),
            )
            .await;
        }
    }

    // Use a later location as the common ID. All of these starts are
    // empty, so returning after each intervening start costs one more
    // move than changing addresses directly.
    async fn shared_omissions(w: &mut Walks, destination: &str, moves: i64) -> i64 {
        let location = w.alias(destination).await;
        sqlx::query("UPDATE inventory_entries SET withheld_location_id=?")
            .bind(location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
            .bind(moves)
            .bind(location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        location
    }

    #[tokio::test]
    async fn inventory_hold_assignment_counts_work_with_surplus_walks() {
        for (paths, scans) in [(20, 40), (14, 14)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.retire(w.location).await;
            let first = w.start(ScanScope::Inventory).await;
            let files = (0..paths)
                .map(|n| observation(&format!("path-{n}.mkv")))
                .collect();
            w.record(first, files, false).await.unwrap();
            w.finish(first).await;
            for _ in 0..scans {
                w.omit(ScanScope::Full).await;
            }
            let minimum = i64::try_from(2 * paths - 1).unwrap();
            let location = shared_omissions(&mut w, "away.mkv", minimum).await;
            let id = w.start(ScanScope::Inventory).await;
            // Include the terminal witness. Rejection tries two counts.
            let limit = 9 * (paths + 1) * (scans + 1);
            ASSIGNMENT_BUDGET.set(Some(limit));
            w.prepare(id).await;
            let accepted = limit - ASSIGNMENT_BUDGET.replace(Some(2 * limit)).unwrap();
            w.rejects_completion(
                &pool,
                id,
                &format!("UPDATE file_locations SET epoch=epoch-1 WHERE id={location}"),
            )
            .await;
            let rejected = 2 * limit - ASSIGNMENT_BUDGET.replace(None).unwrap();
            assert!((1..=limit).contains(&accepted), "{accepted}");
            assert!((2..=2 * limit).contains(&rejected), "{rejected}");
        }
    }

    #[tokio::test]
    async fn inventory_hold_assignment_respects_later_sources_and_destination_order() {
        for (destination, minimum) in [("film.mkv", 3), ("z.mkv", 2)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.retire(w.location).await;
            w.legacy(film(1), false).await;
            w.omit(ScanScope::Full).await;
            let later = w.start(ScanScope::Inventory).await;
            w.record(later, vec![observation("z.mkv")], false)
                .await
                .unwrap();
            w.interrupt(later).await;
            w.omit(ScanScope::Full).await;
            // Only film can use the first walk. The interruption excludes
            // the location but cannot provide another omission. Leaving
            // and returning to film costs one more than ending at z.
            let location = shared_omissions(&mut w, destination, minimum).await;
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                &format!("UPDATE file_locations SET epoch=epoch-1 WHERE id={location}"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_assignment_lookup_precedes_omission_in_the_same_inventory() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        w.move_film("z.mkv").await;
        let both = w.start(ScanScope::Inventory).await;
        let mut z = observation("z.mkv");
        z.size_bytes = 2;
        w.record(both, vec![z], false).await.unwrap();
        w.move_film("film.mkv").await;
        w.finish(both).await;
        w.move_film("z.mkv").await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        // The final z address was already visited at batch acceptance.
        // The omission found X at film later in that same inventory.
        w.rejects_completion(&pool, id, "UPDATE file_locations SET epoch=1")
            .await;
    }

    #[tokio::test]
    async fn inventory_hold_assignment_keeps_earlier_and_later_affordable_pairs() {
        for (together, protected) in [(2, true), (3, true), (2, false), (3, false)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.retire(w.location).await;
            let first = w.start(ScanScope::Inventory).await;
            w.record(first, vec![film(1), observation("z.mkv")], false)
                .await
                .unwrap();
            w.finish(first).await;
            w.omit(ScanScope::Full).await;
            let moves = if protected { 2 } else { 3 };
            let location = shared_omissions(&mut w, "away.mkv", moves).await;
            w.retire(location).await;

            // There are three slots for two addresses. Only one adjacent
            // pair can share a trip. The higher mark retires in its own
            // scan. No later witness dates the held ID's retirement.
            for slot in 2..=3 {
                if slot == together {
                    w.alias("high.mkv").await;
                    // Without protection this walk cannot acquire either
                    // hold. The two empty starts then force an extra trip.
                    if protected {
                        w.legacy(with_sidecars("primary.mkv", &["z.mkv".to_owned()]), false)
                            .await;
                        continue;
                    }
                }
                w.omit(ScanScope::Full).await;
            }
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                &format!("UPDATE file_locations SET epoch=epoch-1 WHERE id={location}"),
            )
            .await;
        }
    }

    impl Walks {
        async fn add_bundle(&mut self, primary: Option<i64>) {
            sqlx::raw_sql(
                "INSERT INTO media_works(id,kind,display_title,created_at)
                    VALUES(1,'movie','Film','1970-01-01T00:00:00Z');
                 INSERT INTO media_variants(id,media_work_id,label,created_at)
                    VALUES(1,1,'Film','1970-01-01T00:00:00Z');
                 INSERT INTO asset_bundles(id,media_variant_id,display_name,created_at)
                    VALUES(1,1,'Film','1970-01-01T00:00:00Z');",
            )
            .execute(self.tx.raw_conn())
            .await
            .unwrap();
            if let Some(id) = primary {
                for (location, role) in [(self.location, "trailer"), (id, "primary_video")] {
                    sqlx::query(
                        "INSERT INTO asset_bundle_members(bundle_id,file_asset_id,role)
                         SELECT 1,v.file_asset_id,? FROM file_locations l
                         JOIN file_versions v ON v.id=l.file_version_id WHERE l.id=?",
                    )
                    .bind(role)
                    .bind(location)
                    .execute(self.tx.raw_conn())
                    .await
                    .unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_requires_the_same_locator_and_walk() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.start(ScanScope::Full).await;
        let named = with_sidecars("first.mkv", &["film.mkv".to_owned()]);
        w.record(first, vec![named], false).await.unwrap();
        w.finish(first).await;
        w.legacy(film(1), false).await;
        let walk = w.start(ScanScope::Full).await;
        let other = with_sidecars("other.mkv", &["other.srt".to_owned()]);
        w.record(walk, vec![other], false).await.unwrap();
        w.finish_skipping_film(walk).await;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(1)], false).await.unwrap();
        assert_eq!(w.proof().await, (None, None));
        w.prepare(id).await;
        // Neither an earlier mention nor another sidecar can protect
        // this location in the only walk between these listings.
        let original = w.location;
        w.rejects_completion(&pool, id, &format!(
            "UPDATE inventory_entries SET withheld_location_id={original} WHERE provider_relative_locator='film.mkv'"
        )).await;
    }

    #[tokio::test]
    async fn inventory_hold_path_can_be_a_protected_sidecar() {
        for explicit in [true, false] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(1), false).await;
            if !explicit {
                w.tx.commit().await.unwrap();
                let primary = seed_rooted_location(&pool, w.root, "primary.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                w.add_bundle(Some(primary)).await;
            }
            let walk = w.start(ScanScope::Full).await;
            let other = if explicit {
                with_sidecars("primary.mkv", &["film.mkv".to_owned()])
            } else {
                observation("primary.mkv")
            };
            w.record(walk, vec![other], false).await.unwrap();
            if explicit {
                // Key and value escapes must resolve to the same locator
                // for SQLite's retirement query and the historical reader.
                let changed = sqlx::query(
                    r#"UPDATE scan_observations SET evidence_json=replace(evidence_json,
                        '"provider_relative_locator":"film.mkv"',
                        '"\u0070rovider_relative_locator":"\u0066ilm.mkv"')
                        WHERE evidence_json LIKE '%"provider_relative_locator":"film.mkv"%'"#,
                )
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
                assert_eq!(changed.rows_affected(), 1);
            }
            w.finish(walk).await;
            assert_eq!(w.proof().await, (None, Some(w.location)));
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            w.prepare(id).await;
        }
    }

    fn with_sidecars(name: &str, paths: &[String]) -> ScanObservation {
        let mut main = observation(name);
        let mut evidence = full(1).evidence.unwrap();
        evidence.sidecars = paths
            .iter()
            .map(|path| voom_core::ScanSidecarEvidence {
                provider_relative_locator: path.clone(),
                role: "trailer".to_owned(),
                blake3_hex: "a".repeat(64),
                size_bytes: 1,
            })
            .collect();
        main.evidence = Some(evidence);
        main
    }

    #[tokio::test]
    async fn inventory_hold_path_avoids_searching_unread_walks_for_every_active_entry() {
        check_unread_searches(false).await;
    }

    #[tokio::test]
    async fn inventory_hold_path_avoids_unread_walks_after_the_first_inventory_omission() {
        check_unread_searches(true).await;
    }

    async fn check_unread_searches(missing: bool) {
        let mut w = Walks::new().await;
        let mut files = Vec::new();
        for n in 0..64 {
            let path = format!("unread/{n}.mkv");
            w.alias(&path).await;
            files.push(observation(&path));
        }
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, files, false).await.unwrap();
        w.finish(first).await;
        if missing {
            // Once omitted, none of the later walks can explain the first hold.
            w.omit(ScanScope::Inventory).await;
        }
        let walks = 10;
        for _ in 0..walks {
            let walk = w.start(ScanScope::Full).await;
            let mut input = w.completion_input(walk).await;
            input
                .unread
                .push(observation("unread").provider_relative_locator);
            let prepared = w
                .repo
                .prepare_completion_in_tx(&mut w.tx, input)
                .await
                .unwrap();
            w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
        }

        // The SQLite step counter cannot observe these Rust searches.
        // Possible omissions matter only once a path is listed again.
        let id = w.start(ScanScope::Inventory).await;
        OMISSION_CANDIDATES.set(0);
        w.prepare(id).await;
        assert_eq!(OMISSION_CANDIDATES.get(), 0);
        w.record(id, vec![observation("unread/0.mkv")], false)
            .await
            .unwrap();
        OMISSION_CANDIDATES.set(0);
        w.prepare(id).await;
        assert_eq!(OMISSION_CANDIDATES.get(), if missing { 0 } else { walks });
    }

    #[tokio::test]
    async fn inventory_hold_path_cannot_retire_its_named_sidecar() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        let walk = w.start(ScanScope::Full).await;
        let main = with_sidecars("primary.mkv", &["other.srt".to_owned()]);
        w.record(walk, vec![main], false).await.unwrap();
        w.finish(walk).await;
        assert_eq!(w.proof().await, (None, None));
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;

        // The role and locator are valid, but naming film would
        // have excluded it from retirement by this very walk.
        w.rejects_completion(
            &pool,
            id,
            "UPDATE scan_observations SET evidence_json=json_set(
                evidence_json,'$.sidecars[0].provider_relative_locator','film.mkv')
             WHERE provider_relative_locator='primary.mkv'",
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_path_invalid_stored_sidecar_role_is_corruption() {
        reject_superseded_sidecar("'$.sidecars[0].role','bogus'").await;
    }

    #[tokio::test]
    async fn inventory_hold_path_invalid_stored_sidecar_time_is_corruption() {
        reject_superseded_sidecar("'$.modified_at','bad-time'").await;
    }

    #[tokio::test]
    async fn inventory_hold_path_oversized_stored_sidecar_proof_is_corruption() {
        // Keep an integer in the JSON, beyond SQLite's signed range but valid as u64.
        reject_superseded_sidecar("'$.size_bytes',json('9223372036854775808')").await;
    }

    #[tokio::test]
    async fn inventory_hold_path_oversized_named_member_is_corruption() {
        reject_superseded_sidecar("'$.sidecars[0].size_bytes',json('9223372036854775808')").await;
    }

    #[tokio::test]
    async fn inventory_hold_path_checks_the_entire_matched_payload() {
        for change in [
            "'$.sidecars[1].provider_relative_locator','../other.srt'",
            "'$.sidecars[1].size_bytes',json('9223372036854775808')",
            "'$.sidecars[1].blake3_hex','bad'",
            "'$.file_key.nlink',-1",
            "'$.hash_source','bad'",
            "'$.content_hash','bad'",
            "'$.unexpected',1",
        ] {
            reject_superseded_sidecar(change).await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_requires_named_sidecar_locators() {
        // Serde can read these four values positionally. SQLite would
        // see a NULL beside film and prevent unrelated retirements.
        reject_superseded_sidecar(
            "'$.sidecars[1]',json_array('other.srt','trailer',lower(hex(zeroblob(32))),1)",
        )
        .await;
        reject_superseded_sidecar("'$.sidecars[1].provider_relative_locator',42").await;
    }

    #[tokio::test]
    async fn inventory_hold_path_checks_matched_payload_limits() {
        reject_superseded_payload("json_remove(evidence_json,'$.probe_snapshot')", false).await;
        reject_superseded_payload(
            "json_insert(evidence_json,'$.sidecars[#]',json_set(
                 json_extract(evidence_json,'$.sidecars[1]'),
                 '$.provider_relative_locator','extra.srt'))",
            false,
        )
        .await;
        reject_superseded_payload(
            "json_set(evidence_json,'$.probe_snapshot',
                 json_extract(evidence_json,'$.probe_snapshot') || 'x')",
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_path_batch_reuses_only_the_direct_proof() {
        let mut w = Walks::new().await;
        w.legacy(with_sidecars("film.mkv", &["other.srt".to_owned()]), true)
            .await;
        let before = w.proof().await;
        assert!(before.0.is_some());
        // No historical match. Relisting compares only the primary facts.
        let changed = sqlx::query(
            "UPDATE scan_observations SET evidence_json=json_set(evidence_json,
                '$.sidecars[0].provider_relative_locator','../other.srt',
                '$.sidecars[0].size_bytes',json('9223372036854775808'))",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        let next = w.start(ScanScope::Inventory).await;
        w.record(next, vec![film(1)], false).await.unwrap();
        assert_eq!(w.proof().await, before);
    }

    async fn reject_superseded_sidecar(change: &str) {
        reject_superseded_payload(&format!("json_set(evidence_json,{change})"), false).await;
    }

    async fn reject_superseded_payload(expression: &str, fill_bytes: bool) {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        let walk = w.start(ScanScope::Full).await;
        let mut paths = vec!["film.mkv".to_owned()];
        paths.extend((1..voom_core::MAX_EVIDENCE_SIDECARS).map(|i| format!("other-{i}.srt")));
        let mut main = with_sidecars("primary.mkv", &paths);
        let proof = main.evidence.as_mut().unwrap();
        proof.sidecars[1].size_bytes = u64::try_from(i64::MAX).unwrap();
        proof.file_key = Some(voom_core::FileKeyFacts {
            dev: u64::MAX,
            ino: 1,
            nlink: 1,
        });
        proof.hash_source = Some(voom_core::HashSource::Reused);
        proof.probe_snapshot = serde_json::Value::Null;
        if fill_bytes {
            proof.probe_snapshot = serde_json::json!("");
            let used = serde_json::to_vec(&*proof).unwrap().len();
            proof.probe_snapshot =
                serde_json::json!("x".repeat(voom_core::MAX_EVIDENCE_BYTES - used));
            assert_eq!(
                proof.to_database_json().unwrap().len(),
                voom_core::MAX_EVIDENCE_BYTES
            );
        }
        w.record(walk, vec![main], false).await.unwrap();
        w.finish(walk).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        // Supersede the source, so only the historical sidecar check
        // can diagnose the damaged evidence on the earlier observation.
        let later = w.start(ScanScope::Full).await;
        w.record(later, vec![observation("primary.mkv")], false)
            .await
            .unwrap();
        w.finish_skipping_film(later).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        let damage = format!(
            "UPDATE scan_observations SET evidence_json={expression}
             WHERE provider_relative_locator='primary.mkv' AND evidence_json IS NOT NULL"
        );
        w.rejects_completion(&pool, id, &damage).await;
    }

    #[tokio::test]
    async fn inventory_hold_path_reads_one_payload_per_matched_observation() {
        let mut w = Walks::new().await;
        let page = usize::try_from(super::super::COMPLETION_LEDGER_PAGE_SIZE).unwrap();
        let many = voom_core::MAX_EVIDENCE_SIDECARS;
        let paths: Vec<_> = (0..many + page - 1)
            .map(|i| format!("part-{i}.mkv"))
            .collect();
        let mut listings: Vec<_> = paths.iter().map(|p| observation(p)).collect();
        listings.push(film(1));
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, listings, false).await.unwrap();
        w.finish(first).await;

        let full = w.start(ScanScope::Full).await;
        let mut matches = vec![with_sidecars("many.mkv", &paths[..many])];
        for (i, path) in paths[many..].iter().enumerate() {
            matches.push(with_sidecars(
                &format!("main-{i}.mkv"),
                std::slice::from_ref(path),
            ));
        }
        // The only protection for the location arrives on the next
        // observation page, still within the same scan and batch.
        matches.push(with_sidecars("last.mkv", &["film.mkv".to_owned()]));
        w.record(full, matches, false).await.unwrap();
        w.finish(full).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        let id = w.start(ScanScope::Inventory).await;
        SIDECAR_PAGES.set((0, 0));
        w.prepare(id).await;
        let (total, largest) = SIDECAR_PAGES.get();
        assert_eq!(total, page + 1, "return the large payload only once");
        assert!(
            largest <= page,
            "limit observations per page, got {largest}"
        );
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_can_move_to_another_root() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let primary = w.location;
        w.move_film("primary.mkv").await;
        w.tx.commit().await.unwrap();
        let other = seed_second_root(&pool).await;
        let owner = NodeId(9_000_002);
        seed_scan_owner(&pool, owner, OTHER_INC).await;
        sqlx::query("UPDATE library_roots SET owner_node_id=? WHERE id=?")
            .bind(i64::try_from(owner.0).unwrap())
            .bind(i64::try_from(other.0).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        // The trailer is the watermark, so the primary is free to move.
        w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.legacy(film(1), false).await;
        w.add_bundle(Some(primary)).await;
        let walk = w.start(ScanScope::Full).await;
        w.record(walk, vec![observation("primary.mkv")], false)
            .await
            .unwrap();
        w.finish(walk).await;
        assert_eq!(w.proof().await, (None, Some(w.location)));
        sqlx::query("UPDATE file_locations SET storage_root_id=?, epoch=epoch+1 WHERE id=?")
            .bind(i64::try_from(other.0).unwrap())
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        // Retirement by the destination's own writer is consistent
        // with the primary protecting the local full walk.
        let original = w.root;
        w.root = other;
        let foreign = w.start_other_full(owner).await;
        w.finish_other_full(owner, foreign, false, primary).await;
        w.root = original;
        w.omit(ScanScope::Inventory).await;
    }

    #[tokio::test]
    async fn inventory_hold_path_cannot_rely_on_a_later_primary() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        w.add_bundle(None).await;
        w.skip_film().await;
        // Its start proves the other immobile asset arrived later.
        let witness = w.start(ScanScope::Inventory).await;
        w.interrupt(witness).await;
        w.tx.commit().await.unwrap();
        seed_rooted_location(&pool, w.root, "primary.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(1)], false).await.unwrap();
        w.prepare(id).await;
        let location = w.location;
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={location}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_counts_departures_before_the_first_source() {
        for (trips, damaged_start) in [(1, false), (2, false), (1, true)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.add_bundle(Some(primary)).await;

            // Reconstruct the starts before indexing. The FK on the mark
            // pins the final root, so model each absence with a retired row.
            let mut earliest = None;
            for trip in 1..=trips {
                let exact = w.start(ScanScope::Full).await;
                earliest.get_or_insert(exact);
                w.interrupt(exact).await;
                w.retire(primary).await;
                if trip < trips {
                    let lower = w.start(ScanScope::Full).await;
                    w.interrupt(lower).await;
                    sqlx::query(
                        "UPDATE file_locations SET retired_at=NULL, epoch=epoch+1 WHERE id=?",
                    )
                    .bind(primary)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                }
            }
            w.legacy(film(1), false).await;
            let walk = w.start(ScanScope::Full).await;
            sqlx::query("UPDATE file_locations SET retired_at=NULL, epoch=epoch+1 WHERE id=?")
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.record(walk, vec![observation("other.mkv")], false)
                .await
                .unwrap();
            w.finish(walk).await;
            assert_eq!(w.proof().await, (None, Some(w.location)));
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            if damaged_start {
                // The exact mark and incarnation survive. Removing its
                // timestamp must not turn a return into a fresh arrival.
                let exact = i64::try_from(earliest.unwrap().0).unwrap();
                w.tx.commit().await.unwrap();
                let affected = with_check_constraints_disabled(&pool, move |connection| {
                    Box::pin(async move {
                        sqlx::query("UPDATE scan_sessions SET started_at=NULL WHERE id=?")
                            .bind(exact)
                            .execute(connection)
                            .await
                    })
                })
                .await
                .unwrap();
                assert_eq!(affected.rows_affected(), 1);
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
            }
            w.rejects_completion(
                &pool,
                id,
                &format!("UPDATE file_locations SET epoch=epoch-1 WHERE id={primary}"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_cannot_mix_rooted_and_legacy_addresses() {
        for damage in [
            "UPDATE file_locations SET legacy_kind='historical' WHERE id=?",
            "UPDATE file_locations SET address_state='unassigned_legacy' WHERE id=?",
            "UPDATE file_locations SET storage_root_id=NULL WHERE id=?",
            "UPDATE file_locations SET provider_relative_locator=NULL WHERE id=?",
            "UPDATE file_locations SET legacy_locator='legacy' WHERE id=?",
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            // Neither the hold nor the mark refers to this primary.
            w.alias("high.mkv").await;
            w.add_bundle(Some(primary)).await;
            w.legacy(film(1), false).await;
            let walk = w.start(ScanScope::Full).await;
            w.record(
                walk,
                vec![observation("other.mkv"), observation("high.mkv")],
                false,
            )
            .await
            .unwrap();
            w.finish(walk).await;
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.tx.commit().await.unwrap();
            let affected = with_check_constraints_disabled(&pool, move |connection| {
                Box::pin(async move { sqlx::query(damage).bind(primary).execute(connection).await })
            })
            .await
            .unwrap();
            assert_eq!(affected.rows_affected(), 1);
            let before = references(&pool).await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.assert_rejection(&pool, id, damage, before).await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_needs_a_valid_rooted_locator() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let primary = w.location;
        w.move_film("primary.mkv").await;
        w.tx.commit().await.unwrap();
        w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.add_bundle(Some(primary)).await;
        w.legacy(film(1), false).await;
        let full = w.start(ScanScope::Full).await;
        w.record(full, vec![observation("primary.mkv")], false)
            .await
            .unwrap();
        w.finish(full).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        // It is never the highest location, so checking marks cannot
        // detect the invalid locator used to explain this sidecar.
        w.rejects_completion(
            &pool,
            id,
            &format!(
                "UPDATE file_locations SET provider_relative_locator='C:/bad' WHERE id={primary}"
            ),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_delivery_after_start_is_proven_by_an_active_hold() {
        for (moves, inherited) in [(0, false), (1, false), (2, false), (2, true)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let first = w.start(ScanScope::Inventory).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.add_bundle(None).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other.clone()], false)
                .await
                .unwrap();
            w.finish(first).await;
            // Neither start saw the primary. Its size mismatch proves
            // a lookup before the second start, so a return costs two.
            let held: Option<i64> = sqlx::query_scalar(
                "SELECT withheld_location_id FROM inventory_entries WHERE provider_relative_locator='other.mkv'",
            ).fetch_one(w.tx.raw_conn()).await.unwrap();
            assert_eq!(held, Some(primary));
            w.retire(primary).await;
            sqlx::query("UPDATE file_locations SET epoch=epoch+? WHERE id=?")
                .bind(moves)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            if inherited {
                // A matching inventory can carry the first lookup
                // across a lower start, without another arrival.
                let repeat = w.start(ScanScope::Inventory).await;
                w.record(repeat, vec![film(1), other], false).await.unwrap();
                w.finish(repeat).await;
            }
            let walk = w.start(ScanScope::Full).await;
            w.skip_both(walk).await;
            if moves == 2 {
                w.accept_possible_hold().await;
            } else {
                w.reject_forged_hold(&pool).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_pay_for_its_first_lookup_and_return() {
        for (later_mark, previous_size) in [
            (false, None),
            (true, None),
            (false, Some(1)),
            (false, Some(2)),
            (true, Some(2)),
        ] {
            for moves in [2, 3] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                w.tx.commit().await.unwrap();
                let other_root = seed_second_root(&pool).await;
                let primary = seed_rooted_location(&pool, other_root, "other.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                // An interrupted start proves allocation before either
                // listing. The first lookup already costs a move.
                let high = w.alias("high.mkv").await;
                if let Some(size) = previous_size {
                    let mut prior = observation("other.mkv");
                    prior.size_bytes = size;
                    w.legacy(prior, false).await;
                } else {
                    let earlier = w.start(ScanScope::Inventory).await;
                    w.interrupt(earlier).await;
                }
                // With identical facts, either a retirement at the
                // path or an inventory omission forces a fresh lookup.
                if previous_size == Some(2) && later_mark {
                    w.alias("other.mkv").await;
                    w.skip_film().await;
                } else {
                    if previous_size == Some(2) {
                        w.omit(ScanScope::Inventory).await;
                    }
                    w.retire(high).await;
                }
                w.add_bundle(None).await;
                let first = w.start(ScanScope::Inventory).await;
                sqlx::query("UPDATE file_locations SET storage_root_id=?,epoch=epoch+1 WHERE id=?")
                    .bind(i64::try_from(w.root.0).unwrap())
                    .bind(primary)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                let mut other = observation("other.mkv");
                other.size_bytes = 2;
                w.record(first, vec![film(1), other], false).await.unwrap();
                w.finish(first).await;
                // The next start excludes the primary again. Even with
                // no later mark, protecting the film needs a return.
                w.retire(primary).await;
                let walk = w.start(ScanScope::Full).await;
                w.skip_both(walk).await;
                sqlx::query(
                    "UPDATE file_locations SET epoch=?,
                    retired_at=CASE WHEN ? THEN NULL ELSE retired_at END WHERE id=?",
                )
                .bind(moves + i64::from(!later_mark))
                .bind(later_mark)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
                if moves == 3 {
                    w.accept_possible_hold().await;
                } else {
                    w.reject_forged_hold(&pool).await;
                }
            }
        }
    }

    impl Walks {
        async fn skip_both(&mut self, walk: ScanSessionId) {
            let mut input = self.completion_input(walk).await;
            for path in ["film.mkv", "other.mkv"] {
                input
                    .unread
                    .push(observation(path).provider_relative_locator);
            }
            let prepared = self
                .repo
                .prepare_completion_in_tx(&mut self.tx, input)
                .await
                .unwrap();
            self.repo
                .complete_in_tx(&mut self.tx, prepared)
                .await
                .unwrap();
        }

        async fn accept_possible_hold(mut self) {
            sqlx::query("UPDATE inventory_entries SET missing=1,withheld_location_id=? WHERE provider_relative_locator='film.mkv'")
                .bind(self.location).execute(self.tx.raw_conn()).await.unwrap();
            self.omit(ScanScope::Inventory).await;
            self.tx.commit().await.unwrap();
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_needs_another_asset() {
        for (alias, new_version) in [(false, false), (true, false), (true, true)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.add_bundle(None).await;
            if alias {
                let location = w.alias("alias.mkv").await;
                if new_version {
                    let version = sqlx::query(
                        "INSERT INTO file_versions(file_asset_id,content_hash,size_bytes,produced_by,created_at)
                         SELECT file_asset_id,'another',size_bytes,'ingest',created_at FROM file_versions
                         WHERE id=(SELECT file_version_id FROM file_locations WHERE id=?)",
                    ).bind(location).execute(w.tx.raw_conn()).await.unwrap().last_insert_rowid();
                    sqlx::query("UPDATE file_locations SET file_version_id=? WHERE id=?")
                        .bind(version)
                        .bind(location)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                }
            }
            w.legacy(film(1), false).await;
            let full = w.start(ScanScope::Full).await;
            if alias {
                w.record(full, vec![observation("alias.mkv")], false)
                    .await
                    .unwrap();
            }
            w.finish_skipping_film(full).await;
            w.reject_forged_hold(&pool).await;
        }
    }

    impl Walks {
        async fn reject_forged_hold(mut self, pool: &sqlx::SqlitePool) {
            let id = self.start(ScanScope::Inventory).await;
            self.prepare(id).await;
            let held = self.location;
            self.rejects_completion(
                pool,
                id,
                &format!(
                    "UPDATE inventory_entries SET missing=1, withheld_location_id={held}
                 WHERE provider_relative_locator='film.mkv'"
                ),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_cannot_survive_its_own_retirement() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.tx.commit().await.unwrap();
        seed_rooted_location(&pool, w.root, "other.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        w.add_bundle(None).await;
        w.legacy(film(1), false).await;
        // This walk retires the only possible primary and skips the film.
        w.skip_film().await;
        w.reject_forged_hold(&pool).await;
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_retirement_belongs_to_the_destination_root() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.tx.commit().await.unwrap();
        let other = seed_second_root(&pool).await;
        let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        // A higher alias is the mark. The location count and highest
        // retired ID alone cannot reveal a change to the primary's root.
        w.alias("high.mkv").await;
        w.add_bundle(None).await;
        w.legacy(film(1), false).await;
        w.skip_film().await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        let held = w.location;
        sqlx::query("UPDATE inventory_entries SET missing=1, withheld_location_id=?")
            .bind(held)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        // A spare move cannot erase attribution to this retiring walk.
        w.rejects_completion(
            &pool,
            id,
            &format!(
                "UPDATE file_locations SET storage_root_id={}, epoch=epoch+1 WHERE id={primary}",
                other.0
            ),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_path_checks_every_retirement_counted_for_the_walk() {
        for (early, missing_root) in [(false, false), (false, true), (true, false), (true, true)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let other = seed_second_root(&pool).await;
            let lower = seed_rooted_location(&pool, w.root, "lower.mkv").await;
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            if !early {
                seed_rooted_location(&pool, w.root, "high.mkv").await;
            }
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            // Before the first listing the primary is the mark. The
            // only link to this writer is the retirement we will damage.
            let earlier = if early {
                let first = w.start(ScanScope::Full).await;
                w.skip_both(first).await;
                Some(first)
            } else {
                None
            };
            // A real primary protects the trailer. In the later case
            // the mark also retires, masking the lower row in the maximum.
            w.add_bundle(Some(primary)).await;
            w.legacy(film(1), false).await;
            let walk = w.start(ScanScope::Full).await;
            w.record(walk, vec![observation("other.mkv")], false)
                .await
                .unwrap();
            w.finish(walk).await;
            assert_eq!(w.proof().await, (None, Some(w.location)));
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            let writer = earlier.unwrap_or(walk);
            let change = if missing_root {
                "storage_root_id=NULL, address_state='unassigned_legacy',
                 provider_relative_locator=NULL, legacy_kind='historical', legacy_locator='lower'"
                    .to_owned()
            } else {
                format!("storage_root_id={}", other.0)
            };
            // No spare move. Changing the root leaves both the count
            // and maximum intact and removes the row from candidates.
            w.rejects_completion(
                &pool,
                id,
                &format!(
                    "UPDATE file_locations SET {change}
                     WHERE id={lower} AND epoch=1 AND retired_by_scan_session_id={}",
                    writer.0
                ),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_cannot_return_after_an_excluding_start() {
        for rename in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.add_bundle(None).await;
            w.legacy(film(1), false).await;
            // The listing witnessed this primary on the root. Even
            // a rename cannot pay for both leaving and coming back.
            if rename {
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='renamed.mkv',
                     epoch=epoch+1 WHERE id=?",
                )
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            }
            w.retire(primary).await;
            w.skip_film().await;
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            let held = w.location;
            w.rejects_completion(
                &pool,
                id,
                &format!("UPDATE inventory_entries SET missing=1, withheld_location_id={held}"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_can_arrive_or_pay_for_a_round_trip() {
        for returning in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let other = seed_second_root(&pool).await;
            let origin = if returning { w.root } else { other };
            let primary = seed_rooted_location(&pool, origin, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.add_bundle(Some(primary)).await;
            let relocate = "UPDATE file_locations SET storage_root_id=?, epoch=epoch+1 WHERE id=?";
            // A higher mark proves allocation, but leaves the primary
            // free to move between roots. It cannot prove local presence.
            let alias = w.alias("later.mkv").await;
            w.legacy(film(1), false).await;
            w.retire(alias).await;
            if returning {
                sqlx::query(relocate)
                    .bind(i64::try_from(other.0).unwrap())
                    .bind(primary)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
            }
            let walk = w.start(ScanScope::Full).await;
            sqlx::query(relocate)
                .bind(i64::try_from(w.root.0).unwrap())
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.record(walk, vec![observation("other.mkv")], false)
                .await
                .unwrap();
            w.finish(walk).await;
            assert_eq!(w.proof().await, (None, Some(w.location)));
            w.retire(primary).await;
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_yield_before_a_lower_start() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.legacy(film(1), false).await;
            w.alias("high.mkv").await;
            let alias = w.alias("away.mkv").await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(primary).await;
            w.retire_alias_at_destination(alias, moves).await;

            // Marks 2,4,3,3. Protecting the film stretches 2 forward
            // through the writer at 3. Alias 4 must have retired at
            // other.mkv before that start unless it could leave and return.
            let walk = w.start(ScanScope::Full).await;
            let mut input = w.completion_input(walk).await;
            for path in ["film.mkv", "high.mkv"] {
                input
                    .unread
                    .push(observation(path).provider_relative_locator);
            }
            let prepared = w
                .repo
                .prepare_completion_in_tx(&mut w.tx, input)
                .await
                .unwrap();
            w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    impl Walks {
        async fn retire_alias_at_destination(&mut self, alias: i64, moves: i64) {
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='other.mkv',
                         epoch=? WHERE id=?",
            )
            .bind(moves)
            .bind(alias)
            .execute(self.tx.raw_conn())
            .await
            .unwrap();
            self.retire(alias).await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_cannot_arrive_across_a_required_visit() {
        for (moves, early) in [(1, true), (2, true), (1, false)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let other = seed_second_root(&pool).await;
            let primary = seed_rooted_location(&pool, other, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let high = w.alias("high.mkv").await;
            w.legacy(film(1), false).await;
            w.retire(high).await;
            let absent = w.start(ScanScope::Inventory).await;
            w.interrupt(absent).await;
            if early {
                w.skip_film().await;
            }

            let alias = w.alias("away.mkv").await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire_alias_at_destination(alias, moves).await;
            sqlx::query("UPDATE file_locations SET storage_root_id=?, epoch=1 WHERE id=?")
                .bind(i64::try_from(w.root.0).unwrap())
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            // The lower start at 1 spends 2's only move on arrival.
            // Extending its later stay back to the early writer blocks
            // every retirement of 4 before 2 is seen. A later writer
            // allows an immediate rename after the witness at 4.
            if early {
                let walk = w.start(ScanScope::Inventory).await;
                w.interrupt(walk).await;
            } else {
                let walk = w.start(ScanScope::Full).await;
                w.skip_both(walk).await;
            }
            w.retire(primary).await;
            w.add_bundle(None).await;
            if moves == 1 && early {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_afford_a_rename_after_return() {
        for moves in [2, 3] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let other = seed_second_root(&pool).await;
            let primary = seed_rooted_location(&pool, other, "away.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let high = w.alias("other.mkv").await;
            w.legacy(film(1), false).await;
            let full = w.start(ScanScope::Full).await;
            w.skip_both(full).await;
            w.retire(high).await;
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            sqlx::query("UPDATE file_locations SET storage_root_id=?, epoch=? WHERE id=?")
                .bind(i64::try_from(w.root.0).unwrap())
                .bind(moves - 1)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let back = w.start(ScanScope::Inventory).await;
            w.interrupt(back).await;
            let alias = w.alias("other.mkv").await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(alias).await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='other.mkv',
                         epoch=epoch+1 WHERE id=?",
            )
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            // Marks 3,3,1,2,4,2. Using 2 in the full writer requires
            // departure and return. It must still rename after 4 leaves.
            if moves == 2 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_release_before_immobile_allocation() {
        for collides in [true, false] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.legacy(film(1), false).await;
            let full = w.start(ScanScope::Full).await;
            w.skip_both(full).await;
            let alias = w.alias("away.mkv").await;
            w.retire(alias).await;
            let high = w.alias("high.mkv").await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(high).await;
            w.add_bundle(None).await;
            // Marks 2,2,4,2. The live primary must have kept its
            // address through allocation of the unwitnessed alias 3.
            if collides {
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='other.mkv' WHERE id=?",
                )
                .bind(alias)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_indexes_nested_retirement_windows() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.add_bundle(None).await;
        w.legacy(film(1), false).await;
        w.skip_film().await;
        for _ in 0..64 {
            let fixed = w.alias("other.mkv").await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(fixed).await;
            // The second visit window lies inside the first. The
            // next lower start closes both before another fixed stay.
            for _ in 0..2 {
                let alias = w.alias("away.mkv").await;
                let seen = w.start(ScanScope::Inventory).await;
                w.interrupt(seen).await;
                w.retire_alias_at_destination(alias, 1).await;
            }
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
        }
        WINDOW_COMPARISONS.set(0);
        w.reject_forged_hold(&pool).await;
        // Three preparations, each checking 64 fixed stays and both
        // extension bounds. Each search must touch logarithmically
        // many windows, not every alias sharing the address.
        let work = WINDOW_COMPARISONS.get();
        assert!((3 * 64 * 3..=3 * 64 * 3 * 8).contains(&work), "{work}");
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_forced_arrival_reserves_the_destination() {
        check_primary_arrival(false).await;
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_forced_return_reserves_the_destination() {
        check_primary_arrival(true).await;
    }

    async fn check_primary_arrival(returning: bool) {
        let cost = if returning { 2 } else { 1 };
        for (witnessed, moves) in [
            (true, cost - 1),
            (true, cost),
            (true, cost + 1),
            (false, cost),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let alias = w.alias("away.mkv").await;
            if returning {
                // Before the listing this exact mark proves the alias
                // was local. Model its temporary absence with retirement
                // since the mark's foreign key pins its final root.
                let early = w.start(ScanScope::Inventory).await;
                w.interrupt(early).await;
                w.retire(alias).await;
            } else {
                w.tx.commit().await.unwrap();
                let other = seed_second_root(&pool).await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                sqlx::query("UPDATE file_locations SET storage_root_id=? WHERE id=?")
                    .bind(i64::try_from(other.0).unwrap())
                    .bind(alias)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
            }
            let high = w.alias("high.mkv").await;
            w.add_bundle(None).await;
            w.legacy(film(1), false).await;
            w.retire(high).await;
            // Marks 3, 1 prove allocation and exclusion of alias 2.
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            // Neither retirement is dated by a walk. The primary
            // could have arrived after the full start.
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.retire(primary).await;
            let arrive = "UPDATE file_locations SET storage_root_id=?, retired_at=NULL,
                provider_relative_locator='other.mkv', epoch=? WHERE id=?";
            let mut walk = None;
            if !witnessed {
                walk = Some(w.start(ScanScope::Full).await);
            }
            sqlx::query(arrive)
                .bind(i64::try_from(w.root.0).unwrap())
                .bind(moves)
                .bind(alias)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let full = match walk {
                Some(id) => id,
                None => w.start(ScanScope::Full).await,
            };
            // The exact mark followed by live state pins the address.
            // A later delivery or a spare rename leaves room for the primary.
            w.skip_both(full).await;
            // Fewer moves cannot make this destination available again.
            if witnessed && moves <= cost {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_fit_before_its_first_required_start() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let predecessor = w.alias("other.mkv").await;
            w.tx.commit().await.unwrap();
            let other = seed_second_root(&pool).await;
            let primary = seed_rooted_location(&pool, other, "away.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let high = w.alias("high.mkv").await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(high).await;
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;

            // Marks 4,2,3 force the primary to spend a move arriving
            // before the start. Its final address only frees up later
            // in that writer, when the predecessor retires.
            sqlx::query("UPDATE file_locations SET storage_root_id=?, epoch=1 WHERE id=?")
                .bind(i64::try_from(w.root.0).unwrap())
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let retiring = w.start(ScanScope::Full).await;
            let mut input = w.completion_input(retiring).await;
            for path in ["film.mkv", "away.mkv"] {
                input
                    .unread
                    .push(observation(path).provider_relative_locator);
            }
            let prepared = w
                .repo
                .prepare_completion_in_tx(&mut w.tx, input)
                .await
                .unwrap();
            w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
            let retired: i64 = sqlx::query_scalar(
                "SELECT retired_by_scan_session_id FROM file_locations WHERE id=?",
            )
            .bind(predecessor)
            .fetch_one(w.tx.raw_conn())
            .await
            .unwrap();
            assert_eq!(retired, i64::try_from(retiring.0).unwrap());

            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='other.mkv',
                         epoch=? WHERE id=?",
            )
            .bind(moves)
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.legacy(film(1), false).await;
            let walk = w.start(ScanScope::Full).await;
            w.skip_both(walk).await;
            w.add_bundle(None).await;
            // A later omission cannot rescue the impossible arrival.
            // A second move can pay for the rename after retirement.
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_cannot_share_a_retirement_address() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let alias = w.alias("alias.mkv").await;
        w.tx.commit().await.unwrap();
        let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE file_locations SET epoch=1 WHERE id=?")
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        w.legacy(film(1), false).await;
        let walk = w.start(ScanScope::Full).await;
        let mut input = w.completion_input(walk).await;
        for path in ["film.mkv", "alias.mkv", "other.mkv"] {
            input
                .unread
                .push(observation(path).provider_relative_locator);
        }
        let prepared = w
            .repo
            .prepare_completion_in_tx(&mut w.tx, input)
            .await
            .unwrap();
        w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
        w.skip_film().await;
        w.add_bundle(None).await;
        sqlx::query(
            "UPDATE inventory_entries SET missing=1, withheld_location_id=?
                     WHERE provider_relative_locator='film.mkv'",
        )
        .bind(w.location)
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        // The two retirements fit at distinct addresses. Moving one
        // retired row keeps the links, totals and live index intact,
        // but both occupants now require the same address and writer.
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            &format!(
                "UPDATE file_locations SET provider_relative_locator='other.mkv' WHERE id={alias}"
            ),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_still_fit_its_own_address() {
        for (replaced, renamed) in [(true, true), (true, false), (false, true), (false, false)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let path = if renamed { "old.mkv" } else { "other.mkv" };
            let primary = seed_rooted_location(&pool, w.root, path).await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            if renamed {
                sqlx::query("UPDATE file_locations SET provider_relative_locator='other.mkv', epoch=epoch+1 WHERE id=?")
                    .bind(primary).execute(w.tx.raw_conn()).await.unwrap();
            }
            if replaced {
                w.retire(primary).await;
                w.alias("other.mkv").await;
            }
            w.add_bundle((!replaced).then_some(primary)).await;
            w.legacy(film(1), false).await;

            // No inventory entry names other.mkv. The alias occupies it
            // by the start only in the corrupt history.
            let full = w.start(ScanScope::Full).await;
            let mut input = w.completion_input(full).await;
            input
                .unread
                .push(observation("other.mkv").provider_relative_locator);
            if replaced {
                input.unread.push(film(1).provider_relative_locator);
            }
            let prepared = w
                .repo
                .prepare_completion_in_tx(&mut w.tx, input)
                .await
                .unwrap();
            w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
            if !replaced {
                w.retire(primary).await;
                w.alias("other.mkv").await;
            }
            assert_eq!(w.proof().await, (None, (!replaced).then_some(w.location)));
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            if replaced {
                let held = w.location;
                w.rejects_completion(
                    &pool,
                    id,
                    &format!("UPDATE inventory_entries SET missing=1, withheld_location_id={held}"),
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_cannot_replace_a_location_in_the_same_writer() {
        for renamed in [false, true] {
            for later in [false, true] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                let old = w.alias(if renamed { "old.mkv" } else { "other.mkv" }).await;
                w.legacy(film(1), false).await;
                if renamed {
                    sqlx::query(
                        "UPDATE file_locations SET provider_relative_locator='other.mkv',
                         epoch=epoch+1 WHERE id=?",
                    )
                    .bind(old)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                }
                // The retiring walk occupies other.mkv through completion,
                // even though there is no inventory row for the address.
                w.skip_film().await;
                w.tx.commit().await.unwrap();
                let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                w.add_bundle(Some(primary)).await;
                if later {
                    let walk = w.start(ScanScope::Full).await;
                    w.record(walk, vec![observation("other.mkv")], false)
                        .await
                        .unwrap();
                    w.finish(walk).await;
                    assert_eq!(w.proof().await, (None, Some(w.location)));
                    w.omit(ScanScope::Inventory).await;
                } else {
                    w.reject_forged_hold(&pool).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_witnessed_predecessor_delays_successor() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let old = w.alias("other.mkv").await;
        w.legacy(film(1), false).await;
        let walk = w.start(ScanScope::Full).await;
        w.skip_both(walk).await;
        let witness = w.start(ScanScope::Inventory).await;
        w.interrupt(witness).await;
        w.retire(old).await;
        w.tx.commit().await.unwrap();
        let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        // An undated retirement leaves the root alone ambiguous.
        // The predecessor's later mark still delays this successor.
        w.retire(primary).await;
        w.add_bundle(None).await;
        w.reject_forged_hold(&pool).await;
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_needs_two_moves_past_an_occupied_destination() {
        for (moves, interruptions) in [(1, 32), (2, 32), (1, 0)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let alias = w.alias("other.mkv").await;
            w.legacy(film(1), false).await;
            let walk = w.start(ScanScope::Full).await;
            w.skip_both(walk).await;

            // The interrupted start still sees the alias as its highest ID.
            // A primary above that mark could have protected the film, but
            // could not have reached other.mkv and retired before this start.
            for _ in 0..interruptions {
                let later = w.start(ScanScope::Inventory).await;
                w.interrupt(later).await;
            }
            w.retire(alias).await;
            let relocate = "UPDATE file_locations SET provider_relative_locator='other.mkv',
                 epoch=epoch+? WHERE id=?";
            // Many earlier IDs could have moved, but are aliases of the
            // film. The search still needs the first distinct asset.
            for _ in 0..32 {
                let id = w.alias("free.mkv").await;
                sqlx::query(relocate)
                    .bind(1)
                    .bind(id)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                w.retire(id).await;
            }
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "free.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.add_bundle(None).await;
            sqlx::query(relocate)
                .bind(moves)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.retire(primary).await;
            PRIMARY_CANDIDATES.set(0);
            if moves == 2 || interruptions == 0 {
                w.accept_possible_hold().await;
            } else {
                w.reject_forged_hold(&pool).await;
            }
            let work = PRIMARY_CANDIDATES.get();
            // At most three preparations, each linear in locations and
            // starts, even with many moves into the same destination.
            let limit = 3 * (6 * 35 + 2 * (3 + interruptions));
            assert!((35..=limit).contains(&work), "{work}");
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_afford_the_last_move() {
        for foreign in [false, true] {
            for spare in [false, true] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                w.tx.commit().await.unwrap();
                let other = seed_second_root(&pool).await;
                let primary = seed_rooted_location(&pool, other, "start.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                w.add_bundle(Some(primary)).await;
                let high = w.alias("high.mkv").await;
                w.legacy(film(1), false).await;
                w.retire(high).await;
                // This lower start proves that protecting the film needs
                // a move to enter the root, even if the walk starts higher.
                let lower = w.start(ScanScope::Inventory).await;
                w.interrupt(lower).await;
                let alias = w.alias("occupied.mkv").await;
                let walk = w.start(ScanScope::Full).await;
                let relocate = "UPDATE file_locations SET storage_root_id=?,
                    provider_relative_locator=?, epoch=epoch+1 WHERE id=?";
                if spare {
                    sqlx::query(relocate)
                        .bind(i64::try_from(w.root.0).unwrap())
                        .bind("free.mkv")
                        .bind(primary)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                }
                let mut observations = vec![observation("occupied.mkv")];
                if spare {
                    observations.push(observation("free.mkv"));
                }
                w.record(walk, observations, false).await.unwrap();
                if spare {
                    w.finish(walk).await;
                } else {
                    w.finish_skipping_film(walk).await;
                }
                // The immobile alias is still here. A one-move arrival
                // could neither occupy this address nor leave for another root.
                let later = w.start(ScanScope::Inventory).await;
                w.interrupt(later).await;
                w.retire(alias).await;
                let destination = if foreign { other } else { w.root };
                sqlx::query(relocate)
                    .bind(i64::try_from(destination.0).unwrap())
                    .bind("occupied.mkv")
                    .bind(primary)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                if spare {
                    assert_eq!(w.proof().await, (None, Some(w.location)));
                    w.omit(ScanScope::Inventory).await;
                } else {
                    w.reject_forged_hold(&pool).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_follow_the_same_walk_start() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let other = seed_second_root(&pool).await;
            let primary = seed_rooted_location(&pool, other, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let alias = w.alias("other.mkv").await;
            let high = w.alias("high.mkv").await;
            let place = "UPDATE file_locations SET storage_root_id=?, epoch=? WHERE id=?";
            // Put the alias on the other root at a different address.
            sqlx::query(
                "UPDATE file_locations SET storage_root_id=?,
                         provider_relative_locator='away.mkv' WHERE id=?",
            )
            .bind(i64::try_from(other.0).unwrap())
            .bind(alias)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.legacy(film(1), false).await;
            w.retire(high).await;
            w.skip_film().await;
            // Marks 4,1,3,3,1 force both arrivals. Alias 3 stays
            // through start 3. Only then can 2 arrive for writer 3.
            let root = i64::try_from(w.root.0).unwrap();
            sqlx::query(
                "UPDATE file_locations SET storage_root_id=?,
                         provider_relative_locator='other.mkv', epoch=1 WHERE id=?",
            )
            .bind(root)
            .bind(alias)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            let full = w.start(ScanScope::Full).await;
            w.retire(alias).await;
            sqlx::query(place)
                .bind(root)
                .bind(moves)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.finish_skipping_film(full).await;
            w.add_bundle(None).await;
            if moves == 2 {
                w.accept_possible_hold().await;
            } else {
                w.reject_forged_hold(&pool).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_must_arrive_before_retiring_outside_inventory() {
        for moves in [1, 2] {
            for (later, extra) in [(false, false), (true, false), (true, true)] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                w.tx.commit().await.unwrap();
                let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                    .bind(moves)
                    .bind(primary)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                let alias = w.alias("away.mkv").await;
                w.legacy(film(1), false).await;
                for step in 0..(2 + usize::from(extra)) {
                    if step == 2 {
                        // An intervening retirement cannot hide the
                        // longer stay spanning both retirement writers.
                        let middle = w.alias("other.mkv").await;
                        sqlx::query("UPDATE file_locations SET epoch=1 WHERE id=?")
                            .bind(middle)
                            .execute(w.tx.raw_conn())
                            .await
                            .unwrap();
                    }
                    let full = w.start(ScanScope::Full).await;
                    let mut input = w.completion_input(full).await;
                    for path in ["film.mkv", "away.mkv"] {
                        input
                            .unread
                            .push(observation(path).provider_relative_locator);
                    }
                    if step == 0 {
                        input
                            .unread
                            .push(observation("other.mkv").provider_relative_locator);
                    }
                    let prepared = w
                        .repo
                        .prepare_completion_in_tx(&mut w.tx, input)
                        .await
                        .unwrap();
                    w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
                }
                if later {
                    let seen = w.start(ScanScope::Inventory).await;
                    w.interrupt(seen).await;
                }
                w.retire(alias).await;
                // No inventory row names this path. Seeing an immobile
                // alias at the retiring start permits a handoff, but a
                // later witness would put it there through retirement.
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='other.mkv'
                             WHERE id=?",
                )
                .bind(alias)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
                w.add_bundle(None).await;
                if later {
                    w.reject_forged_hold(&pool).await;
                } else {
                    w.accept_possible_hold().await;
                }
            }
        }
    }

    impl Walks {
        async fn unread_walk(&mut self, paths: &[&str]) {
            let full = self.start(ScanScope::Full).await;
            let mut input = self.completion_input(full).await;
            for path in paths {
                input
                    .unread
                    .push(observation(path).provider_relative_locator);
            }
            let prepared = self
                .repo
                .prepare_completion_in_tx(&mut self.tx, input)
                .await
                .unwrap();
            self.repo
                .complete_in_tx(&mut self.tx, prepared)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_reserves_a_round_trip_for_late_retirement() {
        for (timely, epoch) in [(false, 3), (false, 4), (true, 3)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='other.mkv'")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let occupant = w.alias("final.mkv").await;
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.legacy(film(1), false).await;
            w.unread_walk(&["film.mkv", "other.mkv", "final.mkv"]).await;
            w.move_film("away.mkv").await;
            let alias = w.alias("film.mkv").await;
            let high = w.start(ScanScope::Inventory).await;
            w.interrupt(high).await;
            w.retire(alias).await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(w.location).await;
            // Marks 3,3,4,3,2,1. Film 3 must yield to 4 yet be
            // local again at mark 3. If 2 still holds final at the
            // lower start, departure and return cost two more moves.
            if !timely {
                let low = w.start(ScanScope::Inventory).await;
                w.interrupt(low).await;
            }
            w.retire(occupant).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv',epoch=? WHERE id=?")
                .bind(epoch).bind(w.location).execute(w.tx.raw_conn()).await.unwrap();
            w.add_bundle(None).await;
            if !timely && epoch == 3 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_last_rename_must_follow_later_occupants() {
        for (timely, window, moves) in [
            (false, false, 1),
            (false, false, 2),
            (true, false, 1),
            (false, true, 1),
            (false, true, 2),
            (true, true, 1),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.legacy(film(1), false).await;
            w.unread_walk(&["film.mkv", "other.mkv"]).await;
            w.move_film("away.mkv").await;
            // Marks 2,2,4,3. Alias 4 must use final by the end,
            // either at start 4 or afterwards before retirement.
            // Earlier allocation of 3 forces film to yield its old
            // address by start 4. Later allocation leaves time to move.
            if !timely {
                w.alias("film.mkv").await;
            }
            let alias = w.alias("final.mkv").await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(alias).await;
            if window {
                sqlx::query("UPDATE file_locations SET epoch=epoch+1 WHERE id=?")
                    .bind(alias)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
            }
            if timely {
                w.alias("film.mkv").await;
            }
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv',epoch=? WHERE id=?")
                .bind(moves).bind(w.location).execute(w.tx.raw_conn()).await.unwrap();
            w.add_bundle(None).await;
            if moves == 1 && !timely {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_must_fit_while_waiting_for_a_rename() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv'")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.location = w.alias("film.mkv").await;
            w.legacy(film(1), false).await;
            w.unread_walk(&["film.mkv", "other.mkv", "final.mkv"]).await;
            // Marks 3,3,4,4. The replacement needs film at the
            // second full start. The final address stays occupied
            // through its writer. Only two moves can bridge the gap.
            w.retire(w.location).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv', epoch=epoch+? WHERE id=?")
                .bind(moves).bind(w.location).execute(w.tx.raw_conn()).await.unwrap();
            w.alias("film.mkv").await;
            w.unread_walk(&["other.mkv", "film.mkv"]).await;
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_arrival_cannot_pay_for_a_later_rename() {
        for moves in [3, 4] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv'")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let successor = w.alias("alias.mkv").await;
            w.location = w.alias("away.mkv").await;
            let prior = w.alias("film.mkv").await;
            w.legacy(film(1), false).await;
            w.retire(prior).await;
            let high = w.alias("high.mkv").await;
            w.unread_walk(&[
                "film.mkv",
                "other.mkv",
                "final.mkv",
                "away.mkv",
                "alias.mkv",
                "high.mkv",
            ])
            .await;
            w.retire(high).await;
            w.retire(successor).await;
            w.retire(w.location).await;
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            // Marks 5,6,2,4,4. Film 4 must arrive after 5 and
            // return after mark 2. At start 4 it cannot yet use
            // final, which the second full writer retires.
            sqlx::query("UPDATE file_locations SET retired_at=NULL WHERE id IN (?,?)")
                .bind(successor)
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='film.mkv' WHERE id=?",
            )
            .bind(successor)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.unread_walk(&["other.mkv", "away.mkv"]).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv',epoch=? WHERE id=?")
                .bind(moves).bind(w.location).execute(w.tx.raw_conn()).await.unwrap();
            w.add_bundle(None).await;
            if moves == 3 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_must_afford_arrival_and_return() {
        for (earlier, moves) in [(true, 2), (true, 3), (false, 2)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='other.mkv'")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "away.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let successor = w.alias("alias.mkv").await;
            let prior = w.alias(if earlier { "film.mkv" } else { "high.mkv" }).await;
            w.legacy(film(1), false).await;
            w.retire(prior).await;
            w.retire(successor).await;
            w.unread_walk(&["film.mkv", "other.mkv", "away.mkv"]).await;
            // Marks 4,2,3,2. The lookup lies between two stays at
            // film. Arriving after 4 costs an additional move before
            // yielding to 3 and returning to the live address.
            sqlx::query("UPDATE file_locations SET provider_relative_locator='film.mkv',retired_at=NULL WHERE id=?")
                .bind(successor).execute(w.tx.raw_conn()).await.unwrap();
            let high = w.start(ScanScope::Inventory).await;
            w.interrupt(high).await;
            w.retire(successor).await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='film.mkv',epoch=? WHERE id=?",
            )
            .bind(moves)
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            if earlier && moves == 2 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_forced_arrival_reserves_the_destination() {
        enum Arrival {
            Forced,
            Delayed,
            Retired,
        }
        use Arrival::{Delayed, Forced, Retired};
        for (arrival, moves, renamed) in [
            (Forced, 0, false),
            (Delayed, 0, false),
            (Retired, 0, false),
            (Retired, 2, false),
            (Retired, 1, true),
            (Retired, 2, true),
            (Delayed, 1, true),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let alias = w.alias("away.mkv").await;
            let high = w.alias("high.mkv").await;
            w.tx.commit().await.unwrap();
            let other = seed_second_root(&pool).await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE file_locations SET storage_root_id=? WHERE id=?")
                .bind(i64::try_from(other.0).unwrap())
                .bind(alias)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.add_bundle(None).await;
            w.legacy(film(1), false).await;
            w.retire(high).await;
            // Marks 3, 1 prove allocation and exclusion of alias 2.
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            // Neither retirement is dated by a walk. The later IDs
            // might first have arrived after the full start.
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.retire(primary).await;
            let arrive = "UPDATE file_locations SET storage_root_id=?,
                provider_relative_locator=?, epoch=? WHERE id=?";
            let mut walk = None;
            if matches!(arrival, Delayed) {
                walk = Some(w.start(ScanScope::Full).await);
            }
            // At the film address even an independent primary cannot
            // restore the displaced occupant. Without an exact start
            // the replacement could wait until after the writer.
            if renamed {
                w.move_film("final.mkv").await;
            }
            w.retire(w.location).await;
            sqlx::query("UPDATE file_locations SET epoch=epoch+? WHERE id=?")
                .bind(moves - i32::from(renamed))
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            sqlx::query(arrive)
                .bind(i64::try_from(w.root.0).unwrap())
                .bind("film.mkv")
                .bind(1)
                .bind(alias)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            if matches!(arrival, Retired) {
                // Even if the alias leaves again before the writer,
                // the film needs a move to get back. Its final rename
                // cannot also have paid for that return.
                let seen = w.start(ScanScope::Inventory).await;
                w.interrupt(seen).await;
                w.retire(alias).await;
                w.alias("high.mkv").await;
            }
            let full = match walk {
                Some(id) => id,
                None => w.start(ScanScope::Full).await,
            };
            // The exact mark followed by live state pins the address.
            // A later delivery or an affordable return leaves room for the film.
            w.skip_both(full).await;
            if !matches!(arrival, Delayed) && moves < 2 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_departure_must_leave_room_for_a_retiree() {
        for (can_wait, moves) in [(false, 1), (false, 2), (true, 1)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let alias = w.alias("alias.mkv").await;
            w.legacy(film(1), false).await;
            w.retire(alias).await;
            if can_wait {
                w.alias("high.mkv").await;
            }
            // Marks 2,1 force a rename and retirement between the
            // starts. With marks 2,3 the alias can wait until after
            // the writer to occupy the film's address.
            w.skip_film().await;
            w.move_film("final.mkv").await;
            sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                .bind(moves)
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='film.mkv',
                          epoch=epoch+1 WHERE id=?",
            )
            .bind(alias)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.add_bundle(None).await;
            if !can_wait && moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_rename_must_beat_the_lower_start() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='other.mkv'")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let primary = w.location;
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.alias("high.mkv").await;
            w.legacy(film(1), false).await;
            let walk = w.start(ScanScope::Full).await;
            w.skip_both(walk).await;
            // Marks 3,3,1,NULL. The film must leave this root by
            // the next start, while its destination is still taken.
            w.retire(w.location).await;
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            w.retire(primary).await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='other.mkv',
                 epoch=epoch+? WHERE id=?",
            )
            .bind(moves)
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_must_reach_the_lookup_before_a_rename() {
        for (returning, moves) in [(false, 1), (false, 2), (true, 1), (true, 2), (true, 3)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.move_film("other.mkv").await;
            w.tx.commit().await.unwrap();
            let other = seed_second_root(&pool).await;
            let held = seed_rooted_location(&pool, other, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            if returning {
                // An earlier exact start also requires a departure.
                sqlx::query("UPDATE file_locations SET storage_root_id=? WHERE id=?")
                    .bind(i64::try_from(w.root.0).unwrap())
                    .bind(held)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                let prior = w.start(ScanScope::Inventory).await;
                w.interrupt(prior).await;
                w.retire(held).await;
            }
            let high = w.alias("high.mkv").await;
            w.legacy(film(1), false).await;
            w.retire(high).await;
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            // Marks 3,1,2 prove that 2 had to spend a move arriving.
            // The held ID must still be able to rename after the writer.
            sqlx::query("UPDATE file_locations SET storage_root_id=?, retired_at=NULL WHERE id=?")
                .bind(i64::try_from(w.root.0).unwrap())
                .bind(held)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.location = held;
            let walk = w.start(ScanScope::Full).await;
            w.skip_both(walk).await;
            w.move_film("away.mkv").await;
            sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                .bind(moves)
                .bind(held)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.add_bundle(None).await;
            if moves < 2 + i32::from(returning) {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_reserves_future_round_trips_before_arrival() {
        for (earlier, moves) in [(false, 2), (false, 3), (true, 2), (true, 3)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='other.mkv'")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "away.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let alias = w.alias("film.mkv").await;
            w.legacy(film(1), false).await;
            // Marks 3,3,1,2 force film 2 to arrive after alias 3
            // vacates the address, then leave and return. An earlier
            // lower start pays for the arrival independently.
            if earlier {
                w.retire(alias).await;
                w.retire(w.location).await;
                let low = w.start(ScanScope::Inventory).await;
                w.interrupt(low).await;
                sqlx::query("UPDATE file_locations SET retired_at=NULL WHERE id=?")
                    .bind(w.location)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
            }
            if earlier {
                w.alias("high.mkv").await;
            }
            w.unread_walk(&["other.mkv", "away.mkv", "film.mkv"]).await;
            if !earlier {
                w.retire(alias).await;
            }
            w.retire(w.location).await;
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            sqlx::query("UPDATE file_locations SET retired_at=NULL,epoch=? WHERE id=?")
                .bind(moves)
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.add_bundle(None).await;
            if moves == 2 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_held_start_proves_earlier_displacement() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(1), false).await;
            w.tx.commit().await.unwrap();
            seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.move_film("away.mkv").await;
            let successor = w.alias("film.mkv").await;
            w.retire(successor).await;
            w.alias("high.mkv").await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='film.mkv',epoch=1 WHERE id=?",
            )
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            // Primary 2 is earlier than alias 3, but mark 4 proves
            // the displacement before the writer independently.
            let full = w.start(ScanScope::Full).await;
            w.skip_both(full).await;
            w.move_film("away.mkv").await;
            sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                .bind(moves)
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_needs_time_at_a_shared_destination() {
        for (primary_epoch, film_epoch, alternate, aliases) in [
            (2, 3, false, 0),
            (3, 3, false, 0),
            (2, 4, false, 0),
            (2, 3, true, 0),
            (2, 3, false, 1),
            (2, 3, false, 64),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let primary = w.location;
            w.move_film("other.mkv").await;
            // The lower ID will still be on this root at mark 1,
            // whereas an alias may release the destination earlier.
            for i in 0..aliases {
                w.alias(&format!("alias-{i}.mkv")).await;
            }
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.alias("high.mkv").await;
            w.legacy(film(1), false).await;
            sqlx::query("UPDATE file_locations SET retired_at=observed_at,epoch=1")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            sqlx::query("UPDATE file_locations SET retired_at=NULL WHERE id<=?")
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            if aliases > 0 {
                sqlx::query(
                    "UPDATE file_locations SET retired_at=observed_at, epoch=2 WHERE id>? AND id<?",
                )
                .bind(primary)
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            }
            w.unread_walk(&["film.mkv", "other.mkv"]).await;
            w.retire(w.location).await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(primary).await;
            // Marks 3, empty, 2, 1, empty. Both arrive after the
            // empty start. The primary must still be local at mark
            // 1, by which point the film must have renamed and retired.
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='final.mkv',
                 epoch=CASE WHEN id<? THEN ? ELSE ? END WHERE id<=?",
            )
            .bind(w.location)
            .bind(primary_epoch)
            .bind(film_epoch)
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            if alternate {
                w.tx.commit().await.unwrap();
                let other = seed_rooted_location(&pool, w.root, "alternate.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                w.retire(other).await;
            }
            w.add_bundle(None).await;
            if primary_epoch == 2 && film_epoch == 3 && !alternate && aliases == 0 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_pay_for_yielding_before_a_round_trip() {
        for (epoch, interference) in [(4, true), (5, true), (4, false)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let primary = w.location;
            w.move_film("other.mkv").await;
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let alias = w.alias("alias.mkv").await;
            w.alias("high.mkv").await;
            w.legacy(film(1), false).await;
            sqlx::query("UPDATE file_locations SET retired_at=observed_at,epoch=1")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let empty = w.start(ScanScope::Inventory).await;
            w.interrupt(empty).await;
            sqlx::query("UPDATE file_locations SET retired_at=NULL WHERE id<=?")
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.unread_walk(&["film.mkv", "other.mkv"]).await;
            w.move_film("away.mkv").await;
            sqlx::query(
                "UPDATE file_locations SET retired_at=NULL,provider_relative_locator=? WHERE id=?",
            )
            .bind(if interference {
                "film.mkv"
            } else {
                "alias.mkv"
            })
            .bind(alias)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            let high = w.start(ScanScope::Inventory).await;
            w.interrupt(high).await;
            w.retire(alias).await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(w.location).await;
            let low = w.start(ScanScope::Inventory).await;
            w.interrupt(low).await;
            w.retire(primary).await;
            // Marks 4, empty, 2, 3, 2, 1, empty. Choosing 1 pins final
            // from the full writer until mark 1. Film 2 pays to arrive,
            // yield to 3 if necessary, then leave and return to final.
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='final.mkv',
                 epoch=CASE WHEN id=? THEN ? ELSE 2 END WHERE id<=?",
            )
            .bind(w.location)
            .bind(epoch)
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            if epoch == 4 && interference {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_leave_a_final_visit_for_a_mobile_film() {
        for delayed in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(1), false).await;
            w.skip_film().await;
            w.move_film("away.mkv").await;
            w.move_film("final.mkv").await;
            w.retire(w.location).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "final.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.add_bundle(None).await;
            // Even a mobile film needs a slot after the lookup. A live
            // primary may visit elsewhere only when it can later move.
            if delayed {
                sqlx::query("UPDATE file_locations SET epoch=1 WHERE id=?")
                    .bind(primary)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                w.accept_possible_hold().await;
            } else {
                w.reject_forged_hold(&pool).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_not_overlap_a_forced_return() {
        for epoch in [3, 4] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let alias = w.alias("other.mkv").await;
            w.legacy(film(1), false).await;
            w.unread_walk(&["film.mkv", "other.mkv"]).await;
            w.retire(alias).await;
            w.retire(w.location).await;
            let empty = w.start(ScanScope::Inventory).await;
            w.interrupt(empty).await;
            sqlx::query("UPDATE file_locations SET retired_at=NULL, epoch=2 WHERE id=?")
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let first = w.start(ScanScope::Inventory).await;
            w.interrupt(first).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "final.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let middle = w.start(ScanScope::Inventory).await;
            w.interrupt(middle).await;
            w.retire(primary).await;
            let last = w.start(ScanScope::Inventory).await;
            w.interrupt(last).await;
            w.retire(w.location).await;
            // Marks 2,2,empty,1,3,1,empty. Both spend two moves to
            // leave and return. Film 1 must span the visit by 3 at
            // final unless it can rename after its second witness.
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='final.mkv',
                         epoch=CASE WHEN id=? THEN ? ELSE 3 END WHERE id<>?",
            )
            .bind(w.location)
            .bind(epoch)
            .bind(alias)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            if epoch == 3 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_needs_room_to_rename_after_the_lookup() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.retire(w.location).await;
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            // Both predecessors could have renamed here before inventory.
            // Only a two-move film could leave after lookup and return.
            sqlx::query("UPDATE file_locations SET epoch=CASE WHEN id=? THEN ? ELSE 2 END")
                .bind(w.location)
                .bind(moves)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.add_bundle(None).await;
            w.legacy(film(1), false).await;
            w.skip_film().await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_reach_the_address_after_dated_retirement() {
        for (film_moves, primary_moves, excluded) in
            [(1, 1, true), (2, 1, true), (1, 2, true), (1, 1, false)]
        {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                .bind(film_moves)
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.legacy(film(1), false).await;
            w.skip_film().await;
            // A lower retiring start forces a primary that protected
            // the film to leave. With no exclusion it can simply wait.
            if excluded {
                w.omit(ScanScope::Full).await;
            }
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "free.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            if !excluded {
                let walk = w.start(ScanScope::Full).await;
                let mut input = w.completion_input(walk).await;
                input
                    .unread
                    .push(observation("free.mkv").provider_relative_locator);
                let prepared = w
                    .repo
                    .prepare_completion_in_tx(&mut w.tx, input)
                    .await
                    .unwrap();
                w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
            }
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='film.mkv',
                 epoch=? WHERE id=?",
            )
            .bind(primary_moves)
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.retire(primary).await;
            w.add_bundle(None).await;
            if excluded && film_moves == 1 && primary_moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_needs_release_before_its_retirement() {
        for moves in [1, 2] {
            for primary_first in [true, false] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                w.tx.commit().await.unwrap();
                let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                w.legacy(film(1), false).await;
                let full = w.start(ScanScope::Full).await;
                w.skip_both(full).await;
                // Both locations retire at film. A lookup there would
                // pin the film through its own retirement. Even a paid
                // return cannot wait beyond the primary's retirement.
                let place = "UPDATE file_locations SET provider_relative_locator=?, epoch=?
                             WHERE id=?";
                let (waiting, arriving) = if primary_first {
                    sqlx::query(place)
                        .bind("away.mkv")
                        .bind(0)
                        .bind(w.location)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                    sqlx::query(place)
                        .bind("film.mkv")
                        .bind(moves)
                        .bind(primary)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                    ("away.mkv", w.location)
                } else {
                    sqlx::query(place)
                        .bind("film.mkv")
                        .bind(1)
                        .bind(w.location)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                    ("other.mkv", primary)
                };
                let walk = w.start(ScanScope::Full).await;
                let mut input = w.completion_input(walk).await;
                input
                    .unread
                    .push(observation(waiting).provider_relative_locator);
                let prepared = w
                    .repo
                    .prepare_completion_in_tx(&mut w.tx, input)
                    .await
                    .unwrap();
                w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
                sqlx::query(place)
                    .bind("film.mkv")
                    .bind(if primary_first { 1 } else { moves })
                    .bind(arriving)
                    .execute(w.tx.raw_conn())
                    .await
                    .unwrap();
                w.omit(ScanScope::Full).await;
                w.add_bundle(None).await;
                if primary_first {
                    w.reject_forged_hold(&pool).await;
                } else {
                    w.accept_possible_hold().await;
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_leave_the_rename_destination_available() {
        for alias_first in [true, false] {
            for releases in [false, true] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                w.legacy(film(1), false).await;
                w.skip_film().await;
                w.move_film("final.mkv").await;
                w.retire(w.location).await;
                if alias_first {
                    w.alias("final.mkv").await;
                }
                w.tx.commit().await.unwrap();
                seed_rooted_location(&pool, w.root, "other.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                if !alias_first {
                    w.alias("final.mkv").await;
                }
                if releases {
                    // Retire the alias and the sole primary together.
                    // Only the first writer can explain the hold.
                    w.unread_walk(&["film.mkv"]).await;
                }
                w.add_bundle(None).await;
                // Primary 3 proves alias 2 already owned final even
                // though neither was in the original walk's mark.
                // Reversing the IDs lets the film rename first.
                if alias_first && !releases {
                    w.reject_forged_hold(&pool).await;
                } else {
                    w.accept_possible_hold().await;
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_checks_allocation_at_the_primary_destination() {
        for (alias_first, moves, permanent, interrupted) in [
            (false, 1, false, false),
            (true, 2, false, false),
            (true, 2, true, false),
            (true, 1, false, false),
            (true, 2, false, true),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(1), false).await;
            w.skip_film().await;
            if interrupted {
                // With marks 1, 1, 1, 2, 1 even a late return by 3
                // cannot make immobile 2 survive the third start.
                let gap = w.start(ScanScope::Inventory).await;
                w.interrupt(gap).await;
            }
            let first = if alias_first {
                Some(w.alias("final.mkv").await)
            } else {
                None
            };
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let alias = if let Some(id) = first {
                id
            } else {
                w.alias("final.mkv").await
            };
            w.retire(primary).await;
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            if !permanent {
                w.retire(alias).await;
            }
            // With marks 1, 1, 2, 1 selecting primary 3 proves alias
            // 2 owned final before the walk. The primary must leave
            // before mark 2 and return after the alias retires. A
            // permanent alias precludes even that return.
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='final.mkv', epoch=? WHERE id=?",
            )
            .bind(moves + 1)
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            if alias_first && (moves == 1 || permanent || interrupted) {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_needs_a_first_move() {
        for (film_moves, primary_moves, alternative) in
            [(1, 1, false), (2, 1, false), (1, 2, false), (1, 1, true)]
        {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let first = w.start(ScanScope::Inventory).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;
            let walk = w.start(ScanScope::Full).await;
            w.skip_both(walk).await;
            // The fresh hold at other pins the primary there until
            // the film can release film. Neither can move first.
            w.move_film("temporary.mkv").await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='film.mkv',
                 epoch=? WHERE id=?",
            )
            .bind(primary_moves)
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='other.mkv',
                 epoch=? WHERE id=?",
            )
            .bind(film_moves)
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            if alternative {
                w.tx.commit().await.unwrap();
                seed_rooted_location(&pool, w.root, "alternate.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
            }
            w.add_bundle(None).await;
            if film_moves == 1 && primary_moves == 1 && !alternative {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_vacate_before_a_successor() {
        for (moves, early) in [(1, true), (2, true), (1, false)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let first = w.start(ScanScope::Inventory).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;
            let full = w.start(ScanScope::Full).await;
            w.skip_both(full).await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='temporary.mkv' WHERE id=?",
            )
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            if early {
                w.alias("other.mkv").await;
            }
            // Film is immobile until this retirement. The primary
            // cannot enter film while its waiting site must yield.
            w.unread_walk(&["temporary.mkv", "other.mkv"]).await;
            if !early {
                w.alias("other.mkv").await;
            }
            sqlx::query("UPDATE file_locations SET provider_relative_locator='film.mkv', epoch=? WHERE id=?")
                .bind(moves)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.add_bundle(None).await;
            if moves == 1 && early {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_leave_for_a_third_address() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let primary = w.location;
            w.move_film("other.mkv").await;
            w.tx.commit().await.unwrap();
            let alias = seed_rooted_location(&pool, w.root, "final.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.location = alias;
            w.location = w.alias("film.mkv").await;
            let first = w.start(ScanScope::Inventory).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;
            w.unread_walk(&["film.mkv", "other.mkv", "final.mkv"]).await;
            w.move_film("temporary.mkv").await;
            w.retire(w.location).await;
            let middle = w.start(ScanScope::Inventory).await;
            w.interrupt(middle).await;
            w.retire(alias).await;
            // Marks 3, 3, 2, 1. The film needs other before mark 2.
            // Primary 1 cannot enter final until after that mark.
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv', epoch=? WHERE id=?")
                .bind(moves)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='other.mkv' WHERE id=?",
            )
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_wait_through_the_selected_writer() {
        for moves in [2, 1] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let primary = w.location;
            w.move_film("other.mkv").await;
            let first = w.start(ScanScope::Inventory).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;

            w.tx.commit().await.unwrap();
            let alias = seed_rooted_location(&pool, w.root, "final.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.location = alias;
            w.location = w.alias("film.mkv").await;
            let high = w.alias("high.mkv").await;
            w.unread_walk(&["film.mkv", "other.mkv", "final.mkv", "high.mkv"])
                .await;
            w.retire(high).await;
            w.retire(w.location).await;
            let middle = w.start(ScanScope::Inventory).await;
            w.interrupt(middle).await;
            w.retire(alias).await;
            w.retire(primary).await;
            // Marks 1, 4, 2, empty. Primary 1 must survive the full
            // writer at mark 4. It cannot release other before mark 2
            // with one move because 2 still occupies final.
            let place = "UPDATE file_locations SET provider_relative_locator=?, epoch=? WHERE id=?";
            sqlx::query(place)
                .bind("other.mkv")
                .bind(2)
                .bind(w.location)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            sqlx::query(place)
                .bind("final.mkv")
                .bind(moves + 1)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_reserve_the_primary_round_trip() {
        for (film_moves, primary_moves) in [(2, 2), (1, 3), (1, 2)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let alias = w.location;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv'")
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.location = w.alias("film.mkv").await;
            let first = w.start(ScanScope::Inventory).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;
            w.unread_walk(&["film.mkv", "other.mkv", "final.mkv"]).await;
            w.retire(w.location).await;
            let middle = w.start(ScanScope::Inventory).await;
            w.interrupt(middle).await;
            w.retire(primary).await;
            let last = w.start(ScanScope::Inventory).await;
            w.interrupt(last).await;
            w.retire(alias).await;
            // Marks 3, 3, 2, 1, empty. Primary 2 must leave after
            // mark 2 and return after alias 1 releases final. With
            // both moves reserved it cannot free other before mark 2.
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='final.mkv', epoch=? WHERE id=?",
            )
            .bind(primary_moves + 1)
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='other.mkv', epoch=? WHERE id=?",
            )
            .bind(film_moves + 1)
            .bind(w.location)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            if film_moves == 1 && primary_moves == 2 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_charges_for_displacement_before_a_late_return() {
        // The competing alias can precede the fresh hold, displace
        // it before lookup or displace it before a later witness.
        for (before_hold, before_lookup, higher) in [
            (true, true, true),
            (true, true, false),
            (false, true, false),
            (false, false, false),
        ] {
            for (moves, displaced) in [(3, true), (2, false), (2, true)] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                w.tx.commit().await.unwrap();
                let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                let path = if displaced { "other.mkv" } else { "alias.mkv" };
                let place = "UPDATE file_locations SET provider_relative_locator=? WHERE id=?";
                let predecessor = if before_hold {
                    sqlx::query(place)
                        .bind("temporary.mkv")
                        .bind(primary)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                    Some(w.alias(path).await)
                } else {
                    None
                };
                // Mark 4 proves immobile 3 existed even when no exact
                // mark witnesses 3 on this root.
                let high = if higher {
                    Some(w.alias("high.mkv").await)
                } else {
                    None
                };
                let first = w.start(ScanScope::Inventory).await;
                if let Some(id) = high {
                    w.retire(id).await;
                }
                if let Some(id) = predecessor {
                    w.retire(id).await;
                    sqlx::query(place)
                        .bind("other.mkv")
                        .bind(primary)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                }
                let mut other = observation("other.mkv");
                other.size_bytes = 2;
                w.record(first, vec![film(1), other], false).await.unwrap();
                w.finish(first).await;
                let successor = if before_hold {
                    None
                } else {
                    if before_lookup {
                        let middle = w.start(ScanScope::Inventory).await;
                        w.interrupt(middle).await;
                    } else {
                        let full = w.start(ScanScope::Full).await;
                        w.skip_both(full).await;
                    }
                    sqlx::query(place)
                        .bind("temporary.mkv")
                        .bind(primary)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                    let alias = w.alias(path).await;
                    let middle = w.start(ScanScope::Inventory).await;
                    w.interrupt(middle).await;
                    Some(alias)
                };
                if before_lookup {
                    w.unread_walk(&["film.mkv", "other.mkv", "temporary.mkv", "alias.mkv"])
                        .await;
                }
                if let Some(id) = successor {
                    w.retire(id).await;
                }
                if !before_lookup {
                    let seen = w.start(ScanScope::Inventory).await;
                    w.interrupt(seen).await;
                }
                w.retire(primary).await;
                let last = w.start(ScanScope::Inventory).await;
                w.interrupt(last).await;
                w.retire(w.location).await;
                // Marks 3,2,1 or 2,2,3,3,1 or 2,2,3,2,1 then empty.
                // Primary 2 needs two moves to leave the root and
                // come back to film after mark 1, plus one to yield
                // to or arrive after alias 3 if it occupied other.
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator='film.mkv',
                        epoch=CASE WHEN id=? THEN ? ELSE 2 END WHERE id<=?",
                )
                .bind(primary)
                .bind(moves + 1)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
                w.add_bundle(None).await;
                if displaced && moves == 2 {
                    w.reject_forged_hold(&pool).await;
                } else {
                    w.accept_possible_hold().await;
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_can_take_over_after_the_start() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let prior = w.alias("other.mkv").await;
        let first = w.start(ScanScope::Inventory).await;
        w.retire(prior).await;
        w.tx.commit().await.unwrap();
        // Marks 2, 3, 3. Primary 3 can be allocated directly at
        // other after 2 releases it and before this inventory writes.
        let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        let mut other = observation("other.mkv");
        other.size_bytes = 2;
        w.record(first, vec![film(1), other], false).await.unwrap();
        w.finish(first).await;
        let full = w.start(ScanScope::Full).await;
        w.skip_both(full).await;
        sqlx::query(
            "UPDATE file_locations SET provider_relative_locator='final.mkv', epoch=1 WHERE id=?",
        )
        .bind(primary)
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        w.add_bundle(None).await;
        w.accept_possible_hold().await;
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_earlier_lookup_can_force_a_paid_arrival() {
        for moves in [2, 1] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(1), false).await;
            w.alias("other.mkv").await;
            w.skip_film().await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.unread_walk(&["other.mkv"]).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.legacy(other, false).await;
            // Marks 1, 2, 3, 3, 3. To protect film at the first full
            // writer, 3 must exist while 2 still holds other. Reaching
            // other for the fresh hold costs a move before the rename.
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='final.mkv', epoch=? WHERE id=?",
            )
            .bind(moves)
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_keeps_the_arrival_cost_after_return() {
        for (displaced, moves) in [(true, 3), (false, 2), (true, 2)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "temporary.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let prior = w
                .alias(if displaced { "other.mkv" } else { "away.mkv" })
                .await;
            let first = w.start(ScanScope::Inventory).await;
            w.retire(prior).await;
            sqlx::query("UPDATE file_locations SET provider_relative_locator='other.mkv',epoch=? WHERE id=?")
                .bind(moves).bind(primary).execute(w.tx.raw_conn()).await.unwrap();
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;
            w.retire(primary).await;
            let lower = w.start(ScanScope::Inventory).await;
            w.interrupt(lower).await;
            sqlx::query("UPDATE file_locations SET retired_at=NULL,epoch=? WHERE id=?")
                .bind(moves)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            // Marks 3,1,2,empty. The only full lookup is after the
            // return. The move to reach other after 3 still counts.
            w.unread_walk(&["film.mkv", "other.mkv"]).await;
            w.retire(primary).await;
            w.retire(w.location).await;
            w.add_bundle(None).await;
            if displaced && moves == 2 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_acquired_after_start_must_cover_the_lookup() {
        for (witnessed, destination) in
            [(true, "film.mkv"), (false, "film.mkv"), (true, "other.mkv")]
        {
            for (moves, displaced) in [(3, true), (2, false), (2, true)] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                let first = w.start(ScanScope::Inventory).await;
                w.tx.commit().await.unwrap();
                let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                let mut other = observation("other.mkv");
                other.size_bytes = 2;
                w.record(first, vec![film(1), other], false).await.unwrap();
                w.finish(first).await;
                sqlx::query("UPDATE file_locations SET provider_relative_locator='temporary.mkv' WHERE id=?")
                    .bind(primary).execute(w.tx.raw_conn()).await.unwrap();
                let alias = w
                    .alias(if displaced { "other.mkv" } else { "away.mkv" })
                    .await;
                let high = if witnessed {
                    let second = w.start(ScanScope::Inventory).await;
                    w.interrupt(second).await;
                    None
                } else {
                    Some(w.alias("high.mkv").await)
                };
                w.unread_walk(&[
                    "film.mkv",
                    "other.mkv",
                    "away.mkv",
                    "temporary.mkv",
                    "high.mkv",
                ])
                .await;
                if let Some(id) = high {
                    w.retire(id).await;
                }
                w.retire(alias).await;
                w.retire(primary).await;
                let lower = w.start(ScanScope::Inventory).await;
                w.interrupt(lower).await;
                w.retire(w.location).await;
                if witnessed {
                    // 1,3,3,1,2,empty forces a trip. 1,4,1,empty
                    // proves displacement without witnessing alias 3.
                    sqlx::query("UPDATE file_locations SET retired_at=NULL WHERE id=?")
                        .bind(primary)
                        .execute(w.tx.raw_conn())
                        .await
                        .unwrap();
                    let back = w.start(ScanScope::Inventory).await;
                    w.interrupt(back).await;
                    w.retire(primary).await;
                }
                // A return to other still needs both moves after
                // displacement. The primary's own return is no rival.
                sqlx::query(
                    "UPDATE file_locations SET provider_relative_locator=?,epoch=? WHERE id=?",
                )
                .bind(destination)
                .bind(moves + 1)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
                w.add_bundle(None).await;
                if moves == 2 && displaced {
                    w.reject_forged_hold(&pool).await;
                } else {
                    w.accept_possible_hold().await;
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_survive_at_an_early_destination() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let primary = w.location;
            w.move_film("other.mkv").await;
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let first = w.start(ScanScope::Inventory).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;
            let earlier = w.alias("final.mkv").await;
            let second = w.start(ScanScope::Inventory).await;
            w.interrupt(second).await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='temporary.mkv' WHERE id=?",
            )
            .bind(primary)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            let later = w.alias("other.mkv").await;
            w.unread_walk(&["film.mkv", "other.mkv", "final.mkv", "temporary.mkv"])
                .await;
            w.retire(later).await;
            let fourth = w.start(ScanScope::Inventory).await;
            w.interrupt(fourth).await;
            w.retire(earlier).await;
            w.retire(w.location).await;
            // 2,3,4,3,empty. The first alias still occupies final
            // when the second displaces the primary at other.
            sqlx::query("UPDATE file_locations SET provider_relative_locator='final.mkv',epoch=? WHERE id=?")
                .bind(moves).bind(primary).execute(w.tx.raw_conn()).await.unwrap();
            w.retire(primary).await;
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_can_arrive_between_start_and_retirement() {
        for through_writer in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let primary = w.location;
            w.move_film("other.mkv").await;
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let first = w.start(ScanScope::Inventory).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;
            let full = w.start(ScanScope::Full).await;
            w.skip_both(full).await;
            // Starts 2, 2, 2, empty. Only an undated retirement can
            // yield film between the third start and its writer.
            let third = w.start(ScanScope::Full).await;
            if !through_writer {
                w.retire(w.location).await;
            }
            sqlx::query("UPDATE file_locations SET provider_relative_locator=?,epoch=1 WHERE id=?")
                .bind(if through_writer {
                    "away.mkv"
                } else {
                    "film.mkv"
                })
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            let mut input = w.completion_input(third).await;
            input
                .unread
                .push(observation("other.mkv").provider_relative_locator);
            let prepared = w
                .repo
                .prepare_completion_in_tx(&mut w.tx, input)
                .await
                .unwrap();
            w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
            w.add_bundle(None).await;
            if through_writer {
                // Damage both links after the valid preparation. Two
                // retirements through the same writer cannot share a site.
                let id = w.start(ScanScope::Inventory).await;
                w.prepare(id).await;
                let held = w.location;
                w.rejects_completion(&pool, id, &format!(
                    "UPDATE file_locations SET provider_relative_locator='film.mkv' WHERE id={primary};
                     UPDATE inventory_entries SET missing=1, withheld_location_id={held}
                     WHERE provider_relative_locator='film.mkv'"
                )).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_needs_a_different_live_address() {
        for alias in [true, false] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let primary = if alias {
                Some(w.alias("primary.mkv").await)
            } else {
                None
            };
            // The old asset at film cannot coexist with its replacement.
            // A second address of that asset still can.
            w.retire(w.location).await;
            w.tx.commit().await.unwrap();
            w.location = seed_rooted_location(&pool, w.root, "film.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.legacy(film(1), false).await;
            w.add_bundle(primary).await;
            if alias {
                let walk = w.start(ScanScope::Full).await;
                w.record(walk, vec![observation("primary.mkv")], false)
                    .await
                    .unwrap();
                w.finish(walk).await;
            } else {
                w.skip_film().await;
            }
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            assert_eq!(w.proof().await, (None, alias.then_some(w.location)));
            w.prepare(id).await;
            if !alias {
                let location = w.location;
                w.rejects_completion(
                    &pool,
                    id,
                    &format!("UPDATE inventory_entries SET withheld_location_id={location}"),
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_lookup_at_the_destination_pins_an_alias() {
        for moves in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let alias = w.alias("away.mkv").await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.retire(primary).await;
            sqlx::query(
                "UPDATE file_locations SET provider_relative_locator='other.mkv',
                 epoch=? WHERE id=?",
            )
            .bind(moves)
            .bind(alias)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
            w.add_bundle(None).await;
            // The size mismatch forces a lookup at the final address.
            let first = w.start(ScanScope::Inventory).await;
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other], false).await.unwrap();
            w.finish(first).await;
            let walk = w.start(ScanScope::Full).await;
            w.skip_both(walk).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_precede_immobile_displacement() {
        for (moves, gone) in [(0, true), (1, false), (1, true), (2, true)] {
            for displaced in [true, false] {
                let (pool, db) = fresh_pool().await;
                let mut w = Walks::from_database(pool.clone(), db).await;
                w.legacy(film(1), false).await;
                w.skip_film().await;
                if moves == 0 {
                    w.retire(w.location).await;
                } else {
                    if moves == 2 {
                        w.move_film("temporary.mkv").await;
                    }
                    w.move_film("away.mkv").await;
                }
                // Marks 1,1,3. If primary 3 proves allocation of 2,
                // a film that left the lookup address must have paid
                // for arrival after 2 as well as its final rename.
                if displaced {
                    let successor = w.alias("film.mkv").await;
                    if gone {
                        w.retire(successor).await;
                    }
                }
                w.tx.commit().await.unwrap();
                seed_rooted_location(&pool, w.root, "other.mkv").await;
                w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                    .await
                    .unwrap();
                if !displaced {
                    let successor = w.alias("film.mkv").await;
                    if gone {
                        w.retire(successor).await;
                    }
                }
                w.add_bundle(None).await;
                if displaced && moves < 2 {
                    w.reject_forged_hold(&pool).await;
                } else {
                    w.accept_possible_hold().await;
                }
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_must_respect_a_witnessed_alias() {
        for alias_first in [true, false] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(1), false).await;
            w.skip_film().await;
            w.move_film("temporary.mkv").await;
            w.move_film("away.mkv").await;
            let alias = if alias_first {
                Some(w.alias("film.mkv").await)
            } else {
                None
            };
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            w.retire(primary).await;
            let alias = match alias {
                Some(id) => id,
                None => w.alias("film.mkv").await,
            };
            let seen = w.start(ScanScope::Inventory).await;
            w.interrupt(seen).await;
            w.retire(alias).await;
            w.add_bundle(None).await;
            // An interrupted start witnesses the unmoved alias. Even
            // a paid arrival cannot displace it if the chosen primary
            // proves it had already been allocated at the full writer.
            if alias_first {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_relisting_does_not_extend_a_retired_alias() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let alias = w.alias("other.mkv").await;
        sqlx::query("UPDATE file_locations SET epoch=1 WHERE id=?")
            .bind(alias)
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let mut other = observation("other.mkv");
        other.size_bytes = 2;
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, vec![film(1), other.clone()], false)
            .await
            .unwrap();
        w.finish(first).await;
        w.retire(alias).await;
        w.tx.commit().await.unwrap();
        seed_rooted_location(&pool, w.root, "other.mkv").await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        let second = w.start(ScanScope::Inventory).await;
        w.record(second, vec![film(1), other], false).await.unwrap();
        w.finish(second).await;
        // Relisting keeps the first ID without another lookup. Its
        // replacement can be the primary at the subsequent full walk.
        let held: i64 = sqlx::query_scalar(
            "SELECT withheld_location_id FROM inventory_entries WHERE provider_relative_locator='other.mkv'",
        )
        .fetch_one(w.tx.raw_conn())
        .await
        .unwrap();
        assert_eq!(held, alias);
        let full = w.start(ScanScope::Full).await;
        w.skip_both(full).await;
        w.add_bundle(None).await;
        w.accept_possible_hold().await;
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_pair_selected_after_relisting_must_have_survived() {
        for (moves, earlier) in [(1, false), (2, false), (1, true), (2, true)] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let first = w.start(ScanScope::Inventory).await;
            w.tx.commit().await.unwrap();
            let primary = seed_rooted_location(&pool, w.root, "other.mkv").await;
            w.tx = crate::test_support::begin_test_immediate_tx(&pool)
                .await
                .unwrap();
            let mut other = observation("other.mkv");
            other.size_bytes = 2;
            w.record(first, vec![film(1), other.clone()], false)
                .await
                .unwrap();
            w.finish(first).await;
            sqlx::query("UPDATE file_locations SET epoch=? WHERE id=?")
                .bind(moves)
                .bind(primary)
                .execute(w.tx.raw_conn())
                .await
                .unwrap();
            w.retire(primary).await;
            let alias = w.alias("other.mkv").await;
            let second = w.start(ScanScope::Inventory).await;
            w.record(second, vec![film(1), other], false).await.unwrap();
            w.finish(second).await;
            if earlier {
                // The interference ends before lookup, but 2 must
                // also have survived the interval leading up to it.
                let seen = w.start(ScanScope::Inventory).await;
                w.interrupt(seen).await;
                w.retire(alias).await;
                w.alias("high.mkv").await;
                let full = w.start(ScanScope::Full).await;
                w.skip_both(full).await;
            } else {
                let full = w.start(ScanScope::Full).await;
                w.skip_both(full).await;
                let seen = w.start(ScanScope::Inventory).await;
                w.interrupt(seen).await;
                w.retire(alias).await;
            }
            // Neither sequence witnesses 2 directly. Choosing 2
            // requires it to survive from the inherited visit through
            // the full writer. Yielding to 3 and returning costs two.
            w.add_bundle(None).await;
            if moves == 1 {
                w.reject_forged_hold(&pool).await;
            } else {
                w.accept_possible_hold().await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_path_primary_indexes_aliases_once_across_walks() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        for index in 0..64 {
            w.alias(&format!("unread/{index}.mkv")).await;
        }
        w.add_bundle(None).await;
        w.legacy(film(1), false).await;
        for _ in 0..40 {
            let walk = w.start(ScanScope::Full).await;
            let mut input = w.completion_input(walk).await;
            input
                .unread
                .push(observation("unread").provider_relative_locator);
            input.unread.push(film(1).provider_relative_locator);
            let prepared = w
                .repo
                .prepare_completion_in_tx(&mut w.tx, input)
                .await
                .unwrap();
            w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
        }
        PRIMARY_CANDIDATES.set(0);
        w.reject_forged_hold(&pool).await;
        // Charge candidate intervals for all three
        // preparations, plus one indexed lookup per tested survival.
        let work = PRIMARY_CANDIDATES.get();
        assert!((3 * 65..=3 * (5 * 65 + 2 * 40)).contains(&work), "{work}");
    }

    #[tokio::test]
    async fn inventory_hold_path_must_survive_before_moving() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        w.skip_film().await;
        w.move_film("away.mkv").await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        // The only possible lookup would first have retired this ID.
        let location = w.location;
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET missing=1, withheld_location_id={location}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_path_retiring_omission_cannot_pick_up_a_replacement() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.selected().await;
        w.omit(ScanScope::Full).await;
        let later = w.alias("film.mkv").await;
        assert_eq!(w.proof().await, (None, None));
        let id = w.start(ScanScope::Inventory).await;
        OMISSION_CANDIDATES.set(0);
        w.prepare(id).await;
        assert_eq!(OMISSION_CANDIDATES.get(), 1, "include the retiring walk");
        // Retirement and missing reconciliation held one writer lock.
        // No other delivery could slip between them.
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={later}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_interval_reject_a_replacement_as_the_retiring_mark() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        let retiring = w.start(ScanScope::Full).await;
        w.finish(retiring).await;
        w.omit(ScanScope::Inventory).await;
        let replacement = w.alias("film.mkv").await;
        assert_eq!(w.proof().await, (None, None));
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        // The first readable absence would now be later than the
        // retirement. Reject corruption before constructing that range.
        sqlx::query("UPDATE scan_sessions SET location_high_watermark_id=? WHERE id=?")
            .bind(replacement)
            .bind(i64::try_from(retiring.0).unwrap())
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        w.tx.commit().await.unwrap();
        let before = references(&pool).await;
        w.tx = crate::test_support::begin_test_immediate_tx(&pool)
            .await
            .unwrap();
        // A later watermark check also fails. Require the earlier
        // interval diagnosis so that it cannot mask an invalid range.
        let input = w.completion_input(id).await;
        let error = w
            .repo
            .prepare_completion_in_tx(&mut w.tx, input)
            .await
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("reversed inventory omission window"),
            "{error}"
        );
        w.assert_rejection(&pool, id, "reversed omission", before)
            .await;
    }

    impl Walks {
        async fn unpublished_full(&mut self) {
            let id = self.start(ScanScope::Full).await;
            self.record(id, vec![film(2)], false).await.unwrap();
            self.finish(id).await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_index_matching_unpublished_full_clears_verification() {
        let mut w = Walks::new().await;
        w.selected().await;
        let carry = w.start(ScanScope::Full).await;
        w.record(carry, vec![film(1)], false).await.unwrap();
        w.interrupt(carry).await;
        assert_eq!(w.proof().await, (None, None));
        w.omit(ScanScope::Inventory).await;
    }

    #[tokio::test]
    async fn inventory_hold_index_omission_shared_batch_requires_an_index_in_both_page_orders() {
        for (omitted, redirect) in [
            ("film.mkv", false),
            ("z.mkv", false),
            ("film.mkv", true),
            ("z.mkv", true),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let other = w.alias("z.mkv").await;
            let first = w.start(ScanScope::Full).await;
            w.record(first, separated_listings(2), false).await.unwrap();
            w.finish(first).await;
            let inventory = w.start(ScanScope::Inventory).await;
            let mut listings = separated_listings(1);
            listings.retain(|o| o.provider_relative_locator.as_str() != omitted);
            w.record(inventory, listings, false).await.unwrap();
            w.finish(inventory).await;
            let carry = w.start(ScanScope::Full).await;
            w.record(carry, vec![observation(omitted)], false)
                .await
                .unwrap();
            w.interrupt(carry).await;
            // Even the padding must have moved on. Only the equal-size
            // hold on the other page forces the older batch to be indexed.
            let remaining: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM inventory_entries WHERE last_session_id=?",
            )
            .bind(i64::try_from(first.0).unwrap())
            .fetch_one(w.tx.raw_conn())
            .await
            .unwrap();
            assert_eq!(remaining, 0);
            let actual: Vec<i64> = sqlx::query_scalar(
                "SELECT withheld_location_id FROM inventory_entries
                 WHERE withheld_location_id IS NOT NULL ORDER BY id",
            )
            .fetch_all(w.tx.raw_conn())
            .await
            .unwrap();
            assert_eq!(actual, [w.location, other]);
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            let damage = if redirect {
                let replacement = if omitted == "film.mkv" {
                    other
                } else {
                    w.location
                };
                format!("UPDATE inventory_entries SET withheld_location_id={replacement}")
            } else {
                LOST_HOLD.to_owned()
            };
            w.rejects_completion(
                &pool,
                id,
                &format!("{damage} WHERE provider_relative_locator='{omitted}'"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_index_omission_shared_batch_allows_two_unindexed_paths() {
        let mut w = Walks::new().await;
        w.alias("z.mkv").await;
        let first = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(first, 0, 'a', separated_listings(2)))
            .await
            .unwrap();
        w.finish(first).await;
        let inventory = w.start(ScanScope::Inventory).await;
        let mut listings = separated_listings(1);
        listings.remove(0);
        w.record(inventory, listings, false).await.unwrap();
        w.finish(inventory).await;
        w.unpublished_full().await;
        assert_eq!(w.proof().await, (None, None));
        w.omit(ScanScope::Inventory).await;
    }

    #[tokio::test]
    async fn inventory_hold_index_omission_legacy_prefix_can_precede_a_later_acquisition() {
        let (pool, db) = fresh_pool().await;
        remove_batch_update_guard(&pool).await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        let first = w.start(ScanScope::Full).await;
        w.repo
            .accepted_batch_in_tx(&mut w.tx, batch(first, 0, 'a', vec![full(1)]))
            .await
            .unwrap();
        w.finish(first).await;
        // The old batch could never have populated the index.
        sqlx::query("UPDATE scan_observation_batches SET published_at_acceptance=0")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        w.unpublished_full().await;
        w.retire(w.location).await;
        let omission = w.start(ScanScope::Full).await;
        let delivery = w.alias("film.mkv").await;
        w.finish(omission).await;
        let carry = w.start(ScanScope::Full).await;
        w.record(carry, vec![film(2)], false).await.unwrap();
        w.interrupt(carry).await;
        assert_eq!(w.proof().await, (None, Some(delivery)));
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        let old = w.location;
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={old}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_index_omission_cannot_acquire_one_id_twice_across_pages() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.alias("z.mkv").await;
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, separated_listings(1), false).await.unwrap();
        w.finish(first).await;
        w.omit(ScanScope::Inventory).await;
        sqlx::query(
            "UPDATE file_locations SET epoch=epoch+4,
            provider_relative_locator='away-' || provider_relative_locator",
        )
        .execute(w.tx.raw_conn())
        .await
        .unwrap();
        let carry = w.start(ScanScope::Full).await;
        w.record(carry, vec![observation("z.mkv")], false)
            .await
            .unwrap();
        w.interrupt(carry).await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        let location = w.location;
        w.rejects_completion(&pool, id,
            &format!("UPDATE inventory_entries SET withheld_location_id={location} WHERE provider_relative_locator='z.mkv'")
        ).await;
    }

    #[tokio::test]
    async fn inventory_hold_index_omission_uses_the_origin_before_a_later_unpublished_full() {
        for selected in [true, false] {
            let mut w = Walks::new().await;
            if selected {
                w.selected().await;
            } else {
                // After the next full sighting, this older source has no
                // independent index witness. A hold can still prove it.
                w.legacy(full(1), true).await;
            }
            let omission = w.start(ScanScope::Full).await;
            w.retire(w.location).await;
            let d = w.alias("film.mkv").await;
            w.finish(omission).await;
            assert_eq!(w.proof().await, (None, Some(d)));
            w.retire(d).await;
            let e = w.alias("film.mkv").await;
            w.unpublished_full().await;
            // E was present by the second full start. D was held by the
            // earlier omission. The unpublished sighting cannot transfer it.
            assert_eq!(w.proof().await, (None, Some(d)));
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.finish(id).await;
            assert_eq!(w.proof().await, (None, Some(e)));
        }
    }

    #[tokio::test]
    async fn inventory_hold_index_unread_cannot_inherit_an_impossible_first_lookup() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(1), false).await;
        w.skip_film().await;
        sqlx::query("UPDATE file_locations SET epoch=epoch+1, provider_relative_locator='z.mkv'")
            .execute(w.tx.raw_conn())
            .await
            .unwrap();
        let mut z = observation("z.mkv");
        z.size_bytes = 2;
        let id = w.start(ScanScope::Inventory).await;
        w.record(id, vec![film(1), z], false).await.unwrap();
        w.prepare(id).await;
        let location = w.location;
        // Either the full walk skipped film and it inherited no hold,
        // or the batch needed two separate fresh acquisitions.
        w.rejects_completion(
            &pool,
            id,
            &format!(
                "UPDATE inventory_entries SET withheld_location_id={location}
             WHERE provider_relative_locator='film.mkv'"
            ),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_index_omission_can_break_an_older_verified_listing_chain() {
        let mut w = Walks::new().await;
        w.selected().await;
        w.legacy(film(1), false).await;
        w.retire(w.location).await;
        w.omit(ScanScope::Full).await;
        let replacement = w.alias("film.mkv").await;
        w.legacy(film(1), false).await;
        assert_eq!(w.proof().await, (None, Some(replacement)));
    }

    #[tokio::test]
    async fn inventory_hold_index_unread_survivor_requires_inheritance_at_a_matching_listing() {
        for verified in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            if verified {
                w.selected().await;
            } else {
                w.legacy(film(1), false).await;
            }
            w.skip_film().await;
            let id = w.start(ScanScope::Inventory).await;
            w.record(id, vec![film(1)], false).await.unwrap();
            w.prepare(id).await;
            // Retiring this sole occupant would have left a witness.
            // A skipped path cannot turn a match into a reappearance.
            let original = w.location;
            w.rejects_completion(
                &pool,
                id,
                &format!(
                    "UPDATE inventory_entries SET verified_at=NULL, withheld_location_id={original}"
                ),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_index_inheritance_cannot_revive_a_cleared_hold() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.legacy(film(2), false).await;
        w.selected().await;
        w.legacy(film(1), false).await;
        w.unpublished_full().await;
        assert_eq!(w.proof().await, (None, None));
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        let location = w.location;
        w.rejects_completion(
            &pool,
            id,
            &format!("UPDATE inventory_entries SET withheld_location_id={location}"),
        )
        .await;
    }

    #[tokio::test]
    async fn inventory_hold_index_later_witness_dates_a_cleared_hold_to_the_shared_batch() {
        for reverse in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.retire(w.location).await;
            let empty = w.start(ScanScope::Inventory).await;
            let lower = w.alias("film.mkv").await;
            let higher = w.alias("z.mkv").await;
            let mut files = separated_listings(2);
            if reverse {
                files.reverse();
            }
            w.record(empty, files, false).await.unwrap();
            w.finish(empty).await;
            w.retire(higher).await;
            let carry = w.start(ScanScope::Full).await;
            w.record(carry, vec![film(2)], false).await.unwrap();
            w.interrupt(carry).await;
            w.retire(lower).await;
            // Neither retirement is attributed. The higher z hold
            // proves film had arrived by the batch, and the later
            // start proves it was still there after that lookup.
            assert_eq!(w.proof().await, (None, Some(lower)));
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                &format!("{LOST_HOLD} WHERE provider_relative_locator='film.mkv'"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_index_carried_id_dates_lower_delivery_before_empty_start() {
        for (reverse, held, published) in [
            (false, true, false),
            (true, true, false),
            (true, false, false),
            (true, false, true),
            (false, false, true),
        ] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.retire(w.location).await;
            let first = w.start(ScanScope::Full).await;
            let mut files = separated_listings(2);
            if reverse {
                files.reverse();
            }
            w.record(first, files, false).await.unwrap();
            w.finish(first).await;
            w.omit(ScanScope::Inventory).await;
            let empty = w.start(ScanScope::Inventory).await;
            let mut carry_files = vec![film(2)];
            let mut rest = separated_listings(1);
            rest.remove(0);
            if held {
                w.alias("z.mkv").await;
            } else {
                w.alias("lower.mkv").await;
                if !published {
                    carry_files.push(observation("lower.mkv"));
                }
            }
            let later = w.alias("film.mkv").await;
            w.retire(later).await;
            if !held {
                w.alias("z.mkv").await;
            }
            w.record(empty, rest, false).await.unwrap();
            w.interrupt(empty).await;
            let carry = w.start(ScanScope::Full).await;
            w.record(carry, carry_files, false).await.unwrap();
            if published {
                let lower = ScanObservation {
                    evidence: full(1).evidence,
                    ..observation("lower.mkv")
                };
                w.record(carry, vec![lower], true).await.unwrap();
                let verified: bool = sqlx::query_scalar(
                    "SELECT verified_at IS NOT NULL AND withheld_location_id IS NULL
                     FROM inventory_entries WHERE provider_relative_locator='lower.mkv'",
                )
                .fetch_one(w.tx.raw_conn())
                .await
                .unwrap();
                assert!(verified);
            }
            w.interrupt(carry).await;

            // z's equal-size hold forces the full batch to be indexed.
            // A carried film hold could only come from omission 2. A
            // higher ID then proves the lower live location already
            // existed at the empty start, even if it has no hold.
            assert_eq!(w.proof().await, (None, None));
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            w.rejects_completion(
                &pool,
                id,
                &format!(
                    "UPDATE inventory_entries SET withheld_location_id={later}
                          WHERE provider_relative_locator='film.mkv'"
                ),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn inventory_hold_index_earlier_batch_makes_the_return_unnecessary() {
        for reverse in [false, true] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            let mut files = separated_listings(2);
            if reverse {
                files.reverse();
            }
            let first = w.start(ScanScope::Full).await;
            w.record(first, files.clone(), false).await.unwrap();
            w.finish(first).await;
            w.legacy(with_sidecars("primary.mkv", &["film.mkv".into()]), false)
                .await;
            let location = w.location;
            assert_eq!(w.proof().await, (None, Some(location)));
            w.move_film("z.mkv").await;
            let third = w.start(ScanScope::Full).await;
            w.record(third, files.clone(), false).await.unwrap();
            w.finish(third).await;
            // Only z can acquire this ID at walk 4. Film can use 2 or 5.
            for protected in ["z.mkv", "film.mkv"] {
                let walk = w.start(ScanScope::Full).await;
                w.record(
                    walk,
                    vec![with_sidecars("primary.mkv", &[protected.into()])],
                    false,
                )
                .await
                .unwrap();
                let mut input = w.completion_input(walk).await;
                input.unread.push(film(1).provider_relative_locator);
                if protected == "film.mkv" {
                    input
                        .unread
                        .push(observation("z.mkv").provider_relative_locator);
                }
                let prepared = w
                    .repo
                    .prepare_completion_in_tx(&mut w.tx, input)
                    .await
                    .unwrap();
                w.repo.complete_in_tx(&mut w.tx, prepared).await.unwrap();
            }
            // Leave no independent evidence of which earlier full batch
            // was indexed. Several intervening batches can only carry.
            files.push(observation("primary.mkv"));
            for _ in 0..12 {
                let carry = w.start(ScanScope::Full).await;
                w.record(carry, files.clone(), false).await.unwrap();
                w.interrupt(carry).await;
            }
            let ids: Vec<i64> = sqlx::query_scalar(
                "SELECT withheld_location_id FROM inventory_entries WHERE withheld_location_id IS NOT NULL ORDER BY id",
            ).fetch_all(w.tx.raw_conn()).await.unwrap();
            assert_eq!(ids, [location, location]);
            let id = w.start(ScanScope::Inventory).await;
            INDEX_TRIALS.set(0);
            INDEX_DEFERRALS.set(0);
            ASSIGNMENT_BUDGET.set(Some(2048));
            w.prepare(id).await;
            let accepted = 2048 - ASSIGNMENT_BUDGET.replace(Some(4096)).unwrap();
            let accepted_trials = INDEX_TRIALS.replace(0);
            let accepted_deferred = INDEX_DEFERRALS.replace(0);
            // A first batch that could not index leaves only A5 and B4.
            w.rejects_completion(
                &pool,
                id,
                "UPDATE scan_observation_batches SET published_at_acceptance=0
                 WHERE scan_session_id=1",
            )
            .await;
            let rejected = 4096 - ASSIGNMENT_BUDGET.replace(None).unwrap();
            // At most one trial per batch, and one deferral per comparison.
            let batches = 5 + 12;
            let comparisons = files.len() * batches;
            assert!(
                (12..=batches).contains(&accepted_trials),
                "{accepted_trials}"
            );
            assert!(
                (12..=comparisons).contains(&accepted_deferred),
                "{accepted_deferred}"
            );
            assert!((24..=2 * batches).contains(&INDEX_TRIALS.get()));
            assert!((24..=2 * comparisons).contains(&INDEX_DEFERRALS.get()));
            assert!((1..=2048).contains(&accepted), "{accepted}");
            assert!((2..=4096).contains(&rejected), "{rejected}");
        }
    }

    #[tokio::test]
    async fn inventory_hold_index_equal_first_size_uses_the_witnessed_version() {
        for size in [1, 2] {
            let (pool, db) = fresh_pool().await;
            let mut w = Walks::from_database(pool.clone(), db).await;
            w.legacy(film(size), false).await;
            let carry = w.start(ScanScope::Full).await;
            w.record(carry, vec![film(2)], false).await.unwrap();
            w.interrupt(carry).await;
            w.retire(w.location).await;
            assert_eq!(w.proof().await, (None, (size == 2).then_some(w.location)));
            let id = w.start(ScanScope::Inventory).await;
            w.prepare(id).await;
            if size == 2 {
                w.rejects_completion(&pool, id, LOST_HOLD).await;
            }
        }
    }

    #[tokio::test]
    async fn inventory_hold_index_later_empty_lookup_after_shared_delivery() {
        let (pool, db) = fresh_pool().await;
        let mut w = Walks::from_database(pool.clone(), db).await;
        w.retire(w.location).await;
        let first = w.start(ScanScope::Inventory).await;
        w.record(first, vec![film(1), observation("z.mkv")], false)
            .await
            .unwrap();
        w.finish(first).await;
        let walk = w.start(ScanScope::Full).await;
        w.alias("film.mkv").await;
        w.alias("z.mkv").await;
        w.finish_skipping_film(walk).await;
        // The higher ID at z rules out an empty film lookup there.
        // A later retirement can explain it before replacement.
        let retirement = w.start(ScanScope::Full).await;
        w.record(retirement, vec![observation("z.mkv")], false)
            .await
            .unwrap();
        w.finish(retirement).await;
        assert_eq!(w.proof().await, (None, None));
        let replacement = w.alias("film.mkv").await;
        let id = w.start(ScanScope::Inventory).await;
        w.prepare(id).await;
        w.rejects_completion(
            &pool,
            id,
            &format!(
                "UPDATE inventory_entries SET withheld_location_id={replacement}
                      WHERE provider_relative_locator='film.mkv'"
            ),
        )
        .await;
    }
}
