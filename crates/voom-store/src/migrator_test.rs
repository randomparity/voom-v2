//! Migration upgrade-path tests. Migration 0042's preflight guard must fail
//! the whole migration transaction while any non-terminal byte-touching media
//! workflow ticket carries a payload without the nested `media_dispatch`
//! envelope, and must stay silent otherwise. Migration 0044 must backfill a
//! placement for every populated commit record (ADR 0103). Migration 0046 must
//! preserve every extraction ledger row (ADR 0148). Migration 0047 must
//! release only abandoned extraction targets (ADR 0150). Migration 0048 must
//! drop the destructive commit gate's tables only while they are empty
//! (ADR 0152). Pattern follows the
//! migration-0037 guard tests in `init_test.rs`.

use std::borrow::Cow;

use sqlx::migrate::{Migration, MigrationType, Migrator};
use voom_test_support::TempDatabase;

/// Apply the embedded migrations through physical version `last`, so a test
/// can seed rows in the older shape and then run the real upgrade path.
async fn apply_through_version(pool: &sqlx::SqlitePool, last: i64) {
    let embedded = crate::test_support::embedded_migrator();
    let prefix = Migrator {
        migrations: Cow::Owned(
            embedded
                .migrations
                .iter()
                .filter(|m| m.version <= last)
                .map(|m| {
                    Migration::new(
                        m.version,
                        Cow::Borrowed(m.description.as_ref()),
                        MigrationType::Simple,
                        Cow::Borrowed(m.sql.as_ref()),
                        false,
                    )
                })
                .collect(),
        ),
        ignore_missing: false,
        locking: true,
        no_tx: false,
    };
    let mut conn = pool.acquire().await.unwrap();
    prefix.run(&mut *conn).await.unwrap();
}

async fn pool_one_behind() -> (sqlx::SqlitePool, TempDatabase) {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 4).await;
    (pool, tmp)
}

const T0: &str = "1970-01-01T00:00:00Z";

/// Seed one workflow ticket with the given state and rendered payload.
async fn seed_ticket(pool: &sqlx::SqlitePool, id: i64, state: &str, rendered: &str) {
    let payload = format!(
        "{{\"workflow_id\":\"wf\",\"plan_id\":\"p\",\"node_id\":\"n\",\
         \"operation\":\"transcode_video\",\"rendered_payload\":{rendered}}}"
    );
    sqlx::query(
        "INSERT INTO tickets \
         (id, job_id, kind, state, priority, payload, next_eligible_at, \
          created_at, state_changed_at) \
         VALUES (?, NULL, 'transcode_video', ?, 0, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(state)
    .bind(payload)
    .bind(T0)
    .bind(T0)
    .bind(T0)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn migration_0042_guard_rejects_unrenderable_media_tickets_before_any_mutation() {
    let (pool, _tmp) = pool_one_behind().await;
    // Pre-0042 renderer output: path-shaped fields, no media_dispatch envelope.
    seed_ticket(
        &pool,
        1,
        "leased",
        "{\"operation\":\"transcode_video\",\"source_storage_root_id\":7,\
          \"source_location_id\":9,\"source_file_version_id\":9000001,\
          \"staging_root\":\"/tmp/stage\"}",
    )
    .await;

    let err = crate::init::init_on(&pool).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("_0042_no_unrenderable_media_workflow_tickets"),
        "guard must name itself: {err}"
    );

    // Nothing was mutated: migration 0042 is not recorded and the ticket row
    // is untouched.
    let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(applied, 4);
    let state: String = sqlx::query_scalar("SELECT state FROM tickets WHERE id = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "leased");
}

#[tokio::test]
async fn migration_0042_applies_once_every_media_ticket_is_drainable() {
    let (pool, _tmp) = pool_one_behind().await;
    // Terminal byte-touching tickets never block.
    seed_ticket(&pool, 1, "succeeded", "{\"operation\":\"transcode_video\"}").await;
    seed_ticket(&pool, 2, "failed", "{\"operation\":\"remux\"}").await;
    // A pending byte-touching ticket already carrying the envelope passes.
    seed_ticket(
        &pool,
        3,
        "pending",
        "{\"operation\":\"transcode_video\",\
          \"media_dispatch\":{\"operation\":\"transcode_video\",\"schema\":3}}",
    )
    .await;
    // Non-byte-touching operations are out of scope.
    sqlx::query(
        "INSERT INTO tickets \
         (id, job_id, kind, state, priority, payload, next_eligible_at, \
          created_at, state_changed_at) \
         VALUES (4, NULL, 'scan_library', 'ready', 0, \
                 '{\"workflow_id\":\"wf\",\"plan_id\":\"p\",\"node_id\":\"n\",\
                    \"operation\":\"scan_library\",\"rendered_payload\":\
                    {\"operation\":\"scan_library\",\"source_storage_root_id\":7}}', \
                 ?, ?, ?)",
    )
    .bind(T0)
    .bind(T0)
    .bind(T0)
    .execute(&pool)
    .await
    .unwrap();

    let report = crate::init::init_on(&pool).await.unwrap();
    assert_eq!(report.migrations_applied, 24);

    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        applied,
        vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
            25, 26, 27, 28
        ]
    );
}

/// Seed one commit record with its own handle, staging location, and
/// verification; `result_locator` adds a result version and location.
async fn seed_commit_record(
    pool: &sqlx::SqlitePool,
    id: i64,
    state: &str,
    target_path: &str,
    result_locator: Option<&str>,
) {
    for statement in [
        "INSERT INTO artifact_handles (id, privacy_class, durability_class, \
         allowed_access_modes, mutability, file_version_id, created_at) \
         VALUES (?1, 'internal', 'staging', '[]', 'immutable', 1, '1970-01-01T00:00:00Z')",
        "INSERT INTO artifact_locations (id, artifact_handle_id, kind, value, observed_at) \
         VALUES (?1, ?1, 'staging', '/staging/' || ?1, '1970-01-01T00:00:00Z')",
        "INSERT INTO artifact_verifications (id, artifact_handle_id, artifact_location_id, \
         path, worker_id, status, expected_size_bytes, expected_checksum, \
         observed_size_bytes, observed_checksum, report, started_at, finished_at) \
         VALUES (?1, ?1, ?1, '/staging/' || ?1, 1, 'succeeded', 10, 'sum', 10, 'sum', '{}', \
         '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    ] {
        sqlx::query(statement).bind(id).execute(pool).await.unwrap();
    }
    let result_id = result_locator.map(|_| id + 100);
    if let Some(locator) = result_locator {
        sqlx::query(
            "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, \
             produced_by, produced_from_version_id, created_at) \
             VALUES (?1, 1, 'result-' || ?1, 10, 'staged_commit', 1, '1970-01-01T00:00:00Z')",
        )
        .bind(result_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO file_locations (id, file_version_id, address_state, storage_root_id, \
             provider_relative_locator, observed_at) \
             VALUES (?1, ?1, 'rooted', 9000001, ?2, '1970-01-01T00:00:00Z')",
        )
        .bind(result_id)
        .bind(locator)
        .execute(pool)
        .await
        .unwrap();
    }
    let (failure, finished) = match state {
        "failed" => (Some("commit_failure"), Some(T0)),
        "committed" => (None, Some(T0)),
        _ => (None, None),
    };
    sqlx::query(
        "INSERT INTO artifact_commit_records (id, artifact_handle_id, source_file_version_id, \
         verification_id, target_path, result_file_version_id, result_file_location_id, state, \
         failure_class, error_code, message, report, started_at, finished_at) \
         VALUES (?1, ?1, 1, ?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7, '{}', '1970-01-01T00:00:00Z', ?8)",
    )
    .bind(id)
    .bind(target_path)
    .bind(result_id)
    .bind(state)
    .bind(failure)
    .bind(failure.map(|_| "COMMIT_FAILURE"))
    .bind(failure.map(|_| "seeded failure"))
    .bind(finished)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn migration_0044_backfills_placement_for_populated_commit_records() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 6).await;
    crate::test_support::seed_test_storage_root(&pool)
        .await
        .unwrap();
    for statement in [
        "INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at) VALUES \
         (1, 'worker', 'synthetic', 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
        "INSERT INTO file_assets (id, created_at) VALUES (1, '1970-01-01T00:00:00Z')",
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
         created_at) VALUES (1, 1, 'source', 10, 'ingest', '1970-01-01T00:00:00Z')",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    // A workflow commit still in flight keeps its intent and no state.
    seed_commit_record(
        &pool,
        1,
        "pending",
        "/root/.committed/transcode/a.mkv",
        None,
    )
    .await;
    // A manual commit outside the working dirs was deliberately left in place.
    seed_commit_record(&pool, 2, "committed", "/root/b.mkv", Some("b.mkv")).await;
    // A workflow result still in its working dir awaits the move.
    seed_commit_record(
        &pool,
        3,
        "committed",
        "/root/.committed/transcode/c.mkv",
        Some(".committed/transcode/c.mkv"),
    )
    .await;
    // A workflow result whose location promotion already repointed was moved.
    seed_commit_record(
        &pool,
        4,
        "committed",
        "/root/.committed/remux/d.mkv",
        Some("out/d.mkv"),
    )
    .await;
    // A failed commit records its intent but never a state.
    seed_commit_record(&pool, 5, "failed", "/root/.committed/audio/e.mka", None).await;

    let report = crate::init::init_on(&pool).await.unwrap();
    assert_eq!(report.migrations_applied, 22);

    let rows: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, placement_intent, placement_state FROM artifact_commit_records ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let expected = [
        (1, "staged", None),
        (2, "retained", Some("retained")),
        (3, "staged", Some("staged")),
        (4, "staged", Some("placed")),
        (5, "staged", None),
    ]
    .map(|(id, intent, state)| (id, intent.to_owned(), state.map(str::to_owned)));
    assert_eq!(rows, expected);

    let index: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' \
         AND name = 'artifact_commit_records_by_result_location'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(index, 1);
}

#[tokio::test]
async fn migration_0045_preserves_legacy_batches_and_checks_insert_time_publication() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 7).await;
    crate::test_support::seed_test_storage_root(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO node_incarnations
             (incarnation_id, node_id, status, started_at, last_seen_at)
         VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 9000001, 'active',
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
         INSERT INTO scan_sessions
             (id, storage_root_id, root_epoch, owner_node_id, owner_incarnation_id, status,
              idle_timeout_seconds, progress_deadline_at, requested_at, started_at,
              next_sequence, batch_count, observation_count)
         VALUES (1, 9000001, 1, 9000001, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'running',
                 300, '1970-01-01T00:05:00Z', '1970-01-01T00:00:00Z', '1970-01-01T00:00:01Z',
                 1, 1, 1);
         INSERT INTO scan_observation_batches
             (scan_session_id, sequence, request_hash, observation_count, accepted_at,
              cumulative_observation_count)
         VALUES (1, 0, printf('%064x', 1), 1, '1970-01-01T00:00:02Z', 1);
         INSERT INTO scan_observations
             (scan_session_id, batch_sequence, ordinal, provider_relative_locator,
              provider_object_identity, size_bytes, modified_at, stability_started_at,
              stability_confirmed_at)
         VALUES (1, 0, 0, 'one.mkv', 'one', 1, '1970-01-01T00:00:00Z',
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:01Z');",
    )
    .execute(&pool)
    .await
    .unwrap();

    let upgrade = crate::init::init_on(&pool).await.unwrap();
    assert_eq!(upgrade.migrations_applied, 21);
    let repeat = crate::init::init_on(&pool).await.unwrap();
    assert_eq!(repeat.migrations_applied, 0);
    // Upgrading a running session must preserve its original reconciliation authority.
    let scope: (String, Option<String>) =
        sqlx::query_as("SELECT scope,target_locator FROM scan_sessions WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(scope, ("full".to_owned(), None));
    let legacy: (String, String, i64) = sqlx::query_as(
        "SELECT b.request_hash, o.provider_relative_locator, b.published_at_acceptance
         FROM scan_observation_batches b JOIN scan_observations o
         ON o.scan_session_id = b.scan_session_id AND o.batch_sequence = b.sequence
         WHERE b.scan_session_id = 1 AND b.sequence = 0 AND o.ordinal = 0",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(legacy, (format!("{:064x}", 1), "one.mkv".to_owned(), 0));

    sqlx::query(
        "UPDATE scan_sessions SET next_sequence = 2, batch_count = 2, observation_count = 2
         WHERE id = 1",
    )
    .execute(&pool)
    .await
    .unwrap();
    let insert = "INSERT INTO scan_observation_batches
        (scan_session_id, sequence, previous_sequence, request_hash, observation_count,
         accepted_at, cumulative_observation_count, published_at_acceptance)
        VALUES (1, 1, 0, printf('%064x', 2), 1, '1970-01-01T00:00:03Z', 2, ?)";
    let error = sqlx::query(insert)
        .bind(2)
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("CHECK constraint failed"));
    sqlx::query(insert).bind(1).execute(&pool).await.unwrap();
    for sql in [
        "UPDATE scan_observation_batches SET published_at_acceptance = 0 WHERE sequence = 1",
        "DELETE FROM scan_observation_batches WHERE sequence = 1",
    ] {
        let error = sqlx::query(sql).execute(&pool).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("scan observation batch rows are immutable")
        );
    }
}

/// Seed one extraction ledger row in every table of the family: a claimed
/// prepared operation (two outputs, one dispatch attempt and path) and a
/// committed operation whose output carries lineage.
const EXTRACTION_LEDGER_SEED: &str = "
INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at)
VALUES (1, 'probe', 'synthetic', 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
INSERT INTO jobs (id, kind, state, priority, created_at, updated_at)
VALUES (1, 'audio-extract-test', 'open', 0, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
INSERT INTO tickets (id, job_id, kind, state, priority, payload, attempt, max_attempts,
                     next_eligible_at, created_at, state_changed_at)
VALUES (1, 1, 'audio-extract-test', 'leased', 0, '{}', 1, 3, '1970-01-01T00:00:00Z',
        '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
INSERT INTO leases (id, ticket_id, worker_id, state, acquired_at, expires_at,
                    last_heartbeat_at, ttl_seconds)
VALUES (1, 1, 1, 'held', '1970-01-01T00:00:00Z', '1970-01-01T01:00:00Z',
        '1970-01-01T00:00:00Z', 3600);
INSERT INTO media_works (id, kind, display_title, created_at)
VALUES (1, 'movie', 'Movie', '1970-01-01T00:00:00Z');
INSERT INTO media_variants (id, media_work_id, label, created_at)
VALUES (1, 1, 'main', '1970-01-01T00:00:00Z');
INSERT INTO asset_bundles (id, media_variant_id, display_name, created_at)
VALUES (1, 1, 'Movie', '1970-01-01T00:00:00Z');
INSERT INTO file_assets (id, created_at) VALUES (1, '1970-01-01T00:00:00Z');
INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, created_at)
VALUES (1, 1, 'blake3:source', 10, 'external_observed', '1970-01-01T00:00:00Z'),
       (2, 1, 'blake3:result', 5, 'external_observed', '1970-01-01T00:00:00Z');
INSERT INTO media_snapshots (id, file_version_id, probed_by, probed_at, payload)
VALUES (1, 1, 1, '1970-01-01T00:00:00Z', '{}');
INSERT INTO audio_extract_operations
    (id, operation_key, operation_id, source_file_version_id, source_bundle_id,
     source_media_snapshot_id, state, dispatch_generation, claim_lease_id, claim_token,
     claim_expires_at, worker_result, created_at, finished_at)
VALUES (7, 'extract:prepared', 'op-7', 1, 1, 1, 'prepared', 2, 1, 'token',
        '1970-01-01T01:00:00Z', '{\"ok\":true}', '1970-01-01T00:00:00Z', NULL),
       (8, 'extract:committed', NULL, 1, 1, 1, 'committed', 0, NULL, NULL,
        NULL, NULL, '1970-01-01T00:00:00Z', '1970-01-01T00:00:09Z');
INSERT INTO audio_extract_operations
    (id, operation_key, source_file_version_id, source_bundle_id, source_media_snapshot_id,
     state, recovery_failure_class, recovery_error_code, recovery_message, created_at)
VALUES (9, 'extract:recovery', 1, 1, 1, 'recovery_required', 'commit_failure',
        'COMMIT_FAILURE', 'unresolved member', '1970-01-01T00:00:00Z');
INSERT INTO audio_extract_operation_outputs
    (id, operation_id, ordinal, output_id, source_snapshot_stream_id,
     source_provider_stream_index, bundle_role, target_path, staging_path,
     expected_size_bytes, expected_checksum, result_facts)
VALUES (70, 7, 0, 'out-0', 'stream-0', 0, 'commentary_audio', '/t/a0.ogg', '/s/a0.ogg',
        5, 'blake3:a0', '{\"codec\":\"opus\"}'),
       (71, 7, 1, 'out-1', 'stream-1', 1, 'external_audio', '/t/a1.ogg', NULL,
        NULL, NULL, NULL),
       (80, 8, 0, NULL, 'stream-0', 0, 'external_audio', '/t/b0.ogg', NULL,
        NULL, NULL, NULL);
INSERT INTO audio_extract_dispatch_attempts
    (id, operation_id, generation, worker_id, worker_epoch, idempotency_key,
     attempt_directory, status, evidence_kind, evidence_at, acknowledged_by, created_at)
VALUES (90, 7, 2, 1, 3, 'idem-90', 'operation-7/generation-2', 'terminal',
        'terminal_response', '1970-01-01T00:00:05Z', NULL, '1970-01-01T00:00:01Z');
INSERT INTO audio_extract_dispatch_attempt_paths (attempt_id, ordinal, path)
VALUES (90, 0, '/s/a0.ogg');
INSERT INTO audio_extract_output_lineage
    (id, operation_output_id, source_file_version_id, source_media_snapshot_id,
     source_snapshot_stream_id, source_provider_stream_index, result_file_version_id,
     recorded_at)
VALUES (60, 80, 1, 1, 'stream-0', 0, 2, '1970-01-01T00:00:09Z');
";

const EXTRACTION_FAMILY: [&str; 5] = [
    "audio_extract_operations",
    "audio_extract_operation_outputs",
    "audio_extract_dispatch_attempts",
    "audio_extract_dispatch_attempt_paths",
    "audio_extract_output_lineage",
];

async fn table_sql(pool: &sqlx::SqlitePool, table: &str) -> String {
    sqlx::query_scalar("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?")
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0046_preserves_extraction_ledger_and_admits_abandoned() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 8).await;
    sqlx::raw_sql(EXTRACTION_LEDGER_SEED)
        .execute(&pool)
        .await
        .unwrap();
    let mut child_sql = Vec::new();
    for table in EXTRACTION_FAMILY {
        sqlx::raw_sql(&format!(
            "CREATE TABLE before_{table} AS SELECT * FROM {table}"
        ))
        .execute(&pool)
        .await
        .unwrap();
        child_sql.push(table_sql(&pool, table).await);
    }

    // Stop at 0046: migration 0047 then rebuilds the outputs table.
    apply_through_version(&pool, 9).await;

    // Every ledger row survives byte-for-byte with its ID, and no child DDL moved.
    for (table, before_sql) in EXTRACTION_FAMILY.iter().zip(&child_sql) {
        let differing: i64 = sqlx::query_scalar(&format!(
            "SELECT (SELECT COUNT(*) FROM (SELECT * FROM {table} EXCEPT SELECT * FROM before_{table})) \
                  + (SELECT COUNT(*) FROM (SELECT * FROM before_{table} EXCEPT SELECT * FROM {table}))"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(differing, 0, "{table} rows changed across migration 0046");
        if *table != "audio_extract_operations" {
            assert_eq!(
                &table_sql(&pool, table).await,
                before_sql,
                "{table} DDL changed"
            );
        }
    }
    let violations: Vec<(String,)> =
        sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(violations.is_empty(), "{violations:?}");
    for index in [
        "audio_extract_operations_by_source",
        "audio_extract_operations_by_state",
    ] {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = ?",
        )
        .bind(index)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "missing index {index}");
    }

    // Abandoned is terminal: it needs finished_at and cannot hold a claim, while
    // non-terminal states still refuse finished_at.
    let insert = "INSERT INTO audio_extract_operations
        (operation_key, source_file_version_id, source_bundle_id, source_media_snapshot_id,
         state, claim_lease_id, claim_token, claim_expires_at, created_at, finished_at)
        VALUES (?, 1, 1, 1, ?, ?, ?, ?, '1970-01-01T00:00:00Z', ?)";
    let lease = (Some(1_i64), Some("token"), Some("1970-01-01T01:00:00Z"));
    let none = (None, None, None);
    for (key, state, claim, finished, accepted) in [
        (
            "a-ok",
            "abandoned",
            none,
            Some("1970-01-01T00:00:10Z"),
            true,
        ),
        ("a-open", "abandoned", none, None, false),
        (
            "a-claimed",
            "abandoned",
            lease,
            Some("1970-01-01T00:00:10Z"),
            false,
        ),
        ("planned-finished", "planned", none, Some(T0), false),
        ("staged-finished", "staged", none, Some(T0), false),
        ("prepared-finished", "prepared", lease, Some(T0), false),
        ("p-ok", "planned", none, None, true),
    ] {
        let result = sqlx::query(insert)
            .bind(key)
            .bind(state)
            .bind(claim.0)
            .bind(claim.1)
            .bind(claim.2)
            .bind(finished)
            .execute(&pool)
            .await;
        match (accepted, result) {
            (true, result) => {
                result.unwrap();
            }
            (false, Err(error)) => {
                assert!(
                    error.to_string().contains("CHECK constraint failed"),
                    "{error}"
                );
            }
            (false, Ok(_)) => panic!("{key} must violate a CHECK"),
        }
    }

    let error = sqlx::query("UPDATE audio_extract_operations SET finished_at = ? WHERE id = 9")
        .bind(T0)
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("CHECK constraint failed"),
        "{error}"
    );

    // The cascade still binds the rebuilt parent.
    sqlx::query("DELETE FROM audio_extract_operations WHERE id = 7")
        .execute(&pool)
        .await
        .unwrap();
    let orphaned: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM audio_extract_operation_outputs WHERE operation_id = 7) \
              + (SELECT COUNT(*) FROM audio_extract_dispatch_attempts WHERE operation_id = 7) \
              + (SELECT COUNT(*) FROM audio_extract_dispatch_attempt_paths WHERE attempt_id = 90)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(orphaned, 0);
}

/// An abandoned operation (only representable from physical version 9) whose
/// output 100 holds `/t/c0.ogg`.
const ABANDONED_SEED: &str = "
INSERT INTO audio_extract_operations
    (id, operation_key, source_file_version_id, source_bundle_id, source_media_snapshot_id,
     state, dispatch_generation, created_at, finished_at)
VALUES (10, 'extract:abandoned', 1, 1, 1, 'abandoned', 1, '1970-01-01T00:00:00Z',
        '1970-01-01T00:00:10Z');
INSERT INTO audio_extract_operation_outputs
    (id, operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index,
     bundle_role, target_path)
VALUES (100, 10, 0, 'stream-0', 0, 'external_audio', '/t/c0.ogg');
";

#[tokio::test]
async fn migration_0047_releases_abandoned_targets_and_preserves_ledger() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 9).await;
    for seed in [EXTRACTION_LEDGER_SEED, ABANDONED_SEED] {
        sqlx::raw_sql(seed).execute(&pool).await.unwrap();
    }
    let mut table_ddl = Vec::new();
    for table in EXTRACTION_FAMILY {
        sqlx::raw_sql(&format!(
            "CREATE TABLE before_{table} AS SELECT * FROM {table}"
        ))
        .execute(&pool)
        .await
        .unwrap();
        table_ddl.push(table_sql(&pool, table).await);
    }

    let upgrade = crate::init::init_on(&pool).await.unwrap();
    assert_eq!(upgrade.migrations_applied, 19);

    // Every pre-existing column of every row survives with its ID.
    for (table, before_sql) in EXTRACTION_FAMILY.iter().zip(&table_ddl) {
        let columns: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT name FROM pragma_table_info('before_{table}') ORDER BY cid"
        ))
        .fetch_all(&pool)
        .await
        .unwrap();
        let columns = columns.join(", ");
        let differing: i64 = sqlx::query_scalar(&format!(
            "SELECT (SELECT COUNT(*) FROM (SELECT {columns} FROM {table} \
                     EXCEPT SELECT * FROM before_{table})) \
                  + (SELECT COUNT(*) FROM (SELECT * FROM before_{table} \
                     EXCEPT SELECT {columns} FROM {table}))"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(differing, 0, "{table} rows changed across migration 0047");
        if *table != "audio_extract_operation_outputs" {
            assert_eq!(
                &table_sql(&pool, table).await,
                before_sql,
                "{table} DDL changed"
            );
        }
    }
    let reserved: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT id, target_reserved FROM audio_extract_operation_outputs ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(reserved, vec![(70, 1), (71, 1), (80, 1), (100, 0)]);
    let violations: Vec<(String,)> =
        sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(violations.is_empty(), "{violations:?}");

    // A released target can be reserved again by a live operation; a reserved one cannot.
    let output = "INSERT INTO audio_extract_operation_outputs
        (operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index,
         bundle_role, target_path, target_reserved)
        VALUES (9, ?, 'stream-0', 0, 'external_audio', ?, ?)";
    sqlx::query(output)
        .bind(0)
        .bind("/t/c0.ogg")
        .bind(1)
        .execute(&pool)
        .await
        .unwrap();
    let duplicate = sqlx::query(output)
        .bind(1)
        .bind("/t/a0.ogg")
        .bind(1)
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(
        duplicate.to_string().contains("UNIQUE constraint failed"),
        "{duplicate}"
    );

    // Only an abandoned operation's outputs are released, and a release is final.
    let released = "audio extraction output target released without an abandoned operation";
    let error = sqlx::query(output)
        .bind(2)
        .bind("/t/d0.ogg")
        .bind(0)
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(error.to_string().contains(released), "{error}");
    for update in [
        "UPDATE audio_extract_operation_outputs SET target_reserved = 0 WHERE id = 70",
        "UPDATE audio_extract_operation_outputs SET target_reserved = 1 WHERE id = 100",
    ] {
        let error = sqlx::query(update).execute(&pool).await.unwrap_err();
        assert!(error.to_string().contains(released), "{update}: {error}");
    }
}

#[tokio::test]
async fn migration_0048_drops_empty_destructive_commit_tables() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 10).await;

    let upgrade = crate::init::init_on(&pool).await.unwrap();
    assert_eq!(upgrade.migrations_applied, 18);
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_schema WHERE name IN \
         ('commit_intents', 'commit_intent_scope_members')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn migration_0048_refuses_to_drop_a_populated_commit_intents_table() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 10).await;
    sqlx::query(
        "INSERT INTO commit_intents (target, closure_initial, accepted_evidence_ids, state, \
         started_at) VALUES ('{}', '{}', '[]', 'pending', ?)",
    )
    .bind(T0)
    .execute(&pool)
    .await
    .unwrap();

    let err = crate::init::init_on(&pool).await.unwrap_err();
    assert!(
        err.to_string().contains("_0048_no_commit_intent_rows"),
        "guard must name itself: {err}"
    );
    let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(applied, 10);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM commit_intents")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

/// Foreign keys whose parent is `workers` or `node_incarnations`, as
/// `(child table, child columns in key order)`, read from the live schema.
async fn delete_target_foreign_keys(pool: &sqlx::SqlitePool) -> Vec<(String, Vec<String>)> {
    let rows: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT m.name, f.id, f.\"from\" FROM sqlite_schema m, \
         pragma_foreign_key_list(m.name) f \
         WHERE m.type = 'table' AND f.\"table\" IN ('workers', 'node_incarnations') \
         ORDER BY m.name, f.id, f.seq",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut keys: Vec<(String, i64, Vec<String>)> = Vec::new();
    for (table, id, column) in rows {
        match keys.last_mut() {
            Some((t, i, cols)) if *t == table && *i == id => cols.push(column),
            _ => keys.push((table, id, vec![column])),
        }
    }
    keys.into_iter().map(|(t, _, c)| (t, c)).collect()
}

/// A delete on `workers` or `node_incarnations` probes each child by its key
/// columns. Every such probe must be an index search; a SCAN means the delete
/// walks the whole child table (issue #1035).
#[tokio::test]
async fn migration_0050_indexes_every_workers_and_incarnation_foreign_key() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 11).await;

    let unindexed = |plans: Vec<(String, Vec<String>, String)>| -> Vec<String> {
        plans
            .into_iter()
            .filter(|(_, _, detail)| !detail.starts_with("SEARCH"))
            .map(|(table, cols, _)| format!("{table}({})", cols.join(", ")))
            .collect()
    };
    // SQLite does not look for a newer schema before it explains a statement, so a connection from
    // before the upgrade can still give the old plan.
    let probe_plans = |url: String| async move {
        let pool = crate::test_support::create_uninitialized_pool(&url)
            .await
            .unwrap();
        let mut plans = Vec::new();
        for (table, cols) in delete_target_foreign_keys(&pool).await {
            let predicate = cols
                .iter()
                .map(|c| format!("{c} = 0"))
                .collect::<Vec<_>>()
                .join(" AND ");
            let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!(
                "EXPLAIN QUERY PLAN SELECT 1 FROM {table} WHERE {predicate}"
            ))
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("plan for {table}: {e}"));
            let detail = rows.into_iter().next().unwrap().3;
            plans.push((table, cols, detail));
        }
        plans
    };

    let before = unindexed(probe_plans(url.clone()).await);
    assert!(
        before.len() >= 9,
        "pre-0050 schema should expose the unindexed set, got {before:?}"
    );

    let upgrade = crate::init::init_on(&pool).await.unwrap();
    assert_eq!(upgrade.migrations_applied, 17);
    let after = unindexed(probe_plans(url.clone()).await);
    assert!(after.is_empty(), "FK probes still scan: {after:?}");

    for index in [
        "artifact_commit_intents_by_artifact_handle",
        "artifact_commit_intents_by_verification",
    ] {
        let tbl: String = sqlx::query_scalar(
            "SELECT tbl_name FROM sqlite_schema WHERE type = 'index' AND name = ?",
        )
        .bind(index)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tbl, "artifact_commit_intents");
    }
}

/// Migration 0058 rebuilds the table of replaced originals and learns when an undo happened.
#[tokio::test]
async fn migration_0058_keeps_every_replacement() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 19).await;
    for (id, values) in [
        (1, "'undone', 0, NULL, 4, 1, '2026-01-01T00:00:00Z'"),
        (2, "'held', 0, 'a new file', 3, 1, '2026-01-02T00:00:00Z'"),
        (3, "'replacing', 1, 'the share is gone', 2, 2, NULL"),
    ] {
        sqlx::query(&format!(
            "INSERT INTO original_swaps (id, state, stuck, reason, epoch, file_asset_id, held_at, \
                 original_version_id, converted_version_id, check_ticket_id, storage_root_id, \
                 original_locator, held_locator, converted_root_id, converted_locator, \
                 title_locator, undone_locator, requested_at, changed_at) \
             VALUES ({id}, {values}, 11, 12, 13, 14, 'a', 'b', 15, 'c', 'd', 'e', \
                 '2026-01-01T00:00:00Z', '2026-01-03T00:00:00Z')"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    let old = "SELECT json_group_array(json_array(id, state, stuck, reason, epoch, \
               file_asset_id, held_at, original_version_id, converted_version_id, \
               check_ticket_id, storage_root_id, original_locator, held_locator, \
               converted_root_id, converted_locator, title_locator, undone_locator, \
               requested_at, changed_at)) FROM original_swaps";
    let before: String = sqlx::query_scalar(old).fetch_one(&pool).await.unwrap();
    crate::init::init_on(&pool).await.unwrap();
    let after: String = sqlx::query_scalar(old).fetch_one(&pool).await.unwrap();
    assert_eq!(after, before);

    let new = "SELECT undone_at, deletion_tried_at, deletion_requested \
               FROM original_swaps ORDER BY id";
    let new: Vec<(Option<String>, Option<String>, i64)> =
        sqlx::query_as(new).fetch_all(&pool).await.unwrap();
    let undone_at = Some("2026-01-03T00:00:00Z".to_owned());
    assert_eq!(
        new,
        [(undone_at, None, 0), (None, None, 0), (None, None, 0)]
    );
}

#[tokio::test]
async fn migration_0060_leaves_prior_inventory_ungrouped() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 21).await;
    crate::test_support::seed_test_storage_root(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO node_incarnations (incarnation_id,node_id,status,started_at,last_seen_at)
         VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',9000001,'active','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
         INSERT INTO scan_sessions(id,storage_root_id,root_epoch,owner_node_id,owner_incarnation_id,status,
         idle_timeout_seconds,progress_deadline_at,requested_at,started_at,next_sequence,batch_count,observation_count,scope)
         VALUES (1,9000001,1,9000001,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','running',300,
         '1970-01-01T00:05:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:01Z',1,1,1,'inventory');
         INSERT INTO scan_observation_batches(scan_session_id,sequence,request_hash,observation_count,accepted_at,cumulative_observation_count,published_at_acceptance)
         VALUES (1,0,printf('%064x',1),1,'1970-01-01T00:00:02Z',1,1);
         INSERT INTO scan_observations(scan_session_id,batch_sequence,ordinal,provider_relative_locator,provider_object_identity,size_bytes,
         modified_at,stability_started_at,stability_confirmed_at) VALUES (1,0,0,'one.mkv','one',1,'1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
         INSERT INTO inventory_entries(storage_root_id,provider_relative_locator,last_session_id) VALUES (9000001,'one.mkv',1);"
    ).execute(&pool).await.unwrap();
    assert_eq!(
        crate::init::init_on(&pool)
            .await
            .unwrap()
            .migrations_applied,
        7
    );
    let state: (String, String, Option<i64>, Option<i64>, i64) = sqlx::query_as(
        "SELECT i.provider_relative_locator,o.provider_object_identity,
                i.membership_session_id,s.scoped_lease_id,(SELECT count(*) FROM inventory_groups)
         FROM inventory_entries i JOIN scan_sessions s ON s.id=i.last_session_id
         JOIN scan_observations o ON o.scan_session_id=s.id
             AND o.provider_relative_locator=i.provider_relative_locator WHERE i.id=1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, ("one.mkv".into(), "one".into(), None, None, 0));
}

#[tokio::test]
async fn migration_0062_keeps_issues_with_their_links_and_admits_low_quality() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 23).await;
    let issue = "INSERT INTO issues (id, kind, severity, priority, priority_source, status, \
                 suppressed_until, title, body, created_at, updated_at, resolved_at, epoch, dedupe_key)";
    sqlx::raw_sql(&format!(
        "{issue} VALUES \
            (3, 'terminal_failure', 'high', 'normal', 'system', 'open', NULL, 'a', 'b', '{T0}', \
             '{T0}', NULL, 0, 'one'), \
            (7, 'policy_noncompliant', 'low', 'someday', 'policy', 'resolved', NULL, 'c', 'd', \
             '{T0}', '{T0}', '{T0}', 4, NULL); \
         INSERT INTO issue_links (id, issue_id, link_type, target_type, target_id, created_at) \
             VALUES (5, 3, 'ticket', 'ticket', 11, '{T0}'), (9, 7, 'lease', 'lease', 12, '{T0}'); \
         INSERT INTO media_works (id, kind, display_title, created_at) \
             VALUES (1, 'movie', 'm', '{T0}'); \
         INSERT INTO policy_input_sets (id, slug, display_name, source_kind, schema_version, \
             created_at) VALUES (1, 's', 's', 'test', 1, '{T0}'); \
         INSERT INTO policy_issue_inputs (id, policy_input_set_id, ordinal, media_work_id, kind, \
             severity, priority, state, reason, provenance, existing_issue_id) \
             VALUES (2, 1, 0, 1, 'k', 'low', 'low', 'open', 'r', '{{}}', 7), \
                    (4, 1, 1, 1, 'k', 'low', 'low', 'open', 'r', '{{}}', NULL); \
         INSERT INTO quality_checks (id, file_version_id, original_version_id, requested_at) \
             VALUES (6, 2, 1, '{T0}');"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let kept = ["issues", "issue_links", "policy_issue_inputs"];
    for table in kept {
        sqlx::raw_sql(&format!(
            "CREATE TABLE before_{table} AS SELECT * FROM {table}"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    let links = table_sql(&pool, "issue_links").await;
    let refused = format!(
        "{issue} VALUES (20, 'low_quality', 'low', 'low', 'system', 'open', NULL, 'a', 'b', \
         '{T0}', '{T0}', NULL, 0, 'one')"
    );
    sqlx::raw_sql(&refused).execute(&pool).await.unwrap_err();

    apply_through_version(&pool, 24).await;

    for table in kept {
        let differing: i64 = sqlx::query_scalar(&format!(
            "SELECT (SELECT COUNT(*) FROM (SELECT * FROM {table} EXCEPT SELECT * FROM before_{table})) \
                  + (SELECT COUNT(*) FROM (SELECT * FROM before_{table} EXCEPT SELECT * FROM {table}))"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(differing, 0, "{table}");
    }
    assert_eq!(table_sql(&pool, "issue_links").await, links);
    let violations: Vec<(String,)> =
        sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(violations.is_empty(), "{violations:?}");
    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type = 'index' AND tbl_name = 'issues' \
         AND sql IS NOT NULL ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        indexes,
        [
            "issues_by_kind",
            "issues_by_status_priority",
            "issues_dedupe_key_unique"
        ]
    );
    let same_key = sqlx::raw_sql(&refused).execute(&pool).await.unwrap_err();
    assert!(same_key.to_string().contains("UNIQUE"), "{same_key}");
    sqlx::raw_sql(&refused.replace("'one'", "'two'"))
        .execute(&pool)
        .await
        .unwrap();
    let old: (Option<String>, i64, Option<String>) =
        sqlx::query_as("SELECT limits, needs_review, verdict FROM quality_checks WHERE id = 6")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(old, (None, 0, None));
}

#[tokio::test]
async fn migration_0063_keeps_video_profiles_and_admits_film() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    apply_through_version(&pool, 24).await;
    let set = async |mode: &str| {
        sqlx::query(
            "UPDATE video_profiles SET deinterlace = ? \
             WHERE id = (SELECT MIN(id) FROM video_profiles)",
        )
        .bind(mode)
        .execute(&pool)
        .await
        .map(|done| done.rows_affected())
    };
    assert_eq!(set("auto").await.unwrap(), 1);
    set("film").await.unwrap_err();
    // The column is the last one afterwards, so the rows are compared by name.
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('video_profiles') ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    let rows = format!("SELECT {} FROM video_profiles", columns.join(", "));
    sqlx::raw_sql(&format!("CREATE TABLE before_profiles AS {rows}"))
        .execute(&pool)
        .await
        .unwrap();

    apply_through_version(&pool, 25).await;

    let differing: i64 = sqlx::query_scalar(&format!(
        "SELECT (SELECT COUNT(*) FROM ({rows} EXCEPT SELECT * FROM before_profiles)) \
              + (SELECT COUNT(*) FROM (SELECT * FROM before_profiles EXCEPT {rows}))"
    ))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(differing, 0);
    let kept: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM video_profiles WHERE deinterlace = 'auto'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kept, 1);
    let columns_after: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('video_profiles') ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(columns_after, columns);
    assert_eq!(set("film").await.unwrap(), 1);
    set("on").await.unwrap_err();
}

#[tokio::test]
async fn migration_0066_does_not_fabricate_verification_authority() {
    let (pool, _tmp) = pool_one_behind().await;
    apply_through_version(&pool, 25).await;
    crate::test_support::seed_test_storage_root(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO node_incarnations (incarnation_id,node_id,status,started_at,last_seen_at)
         VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',9000001,'active','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
         INSERT INTO scan_sessions(id,storage_root_id,root_epoch,owner_node_id,owner_incarnation_id,status,
         idle_timeout_seconds,progress_deadline_at,requested_at,started_at,scope,target_locator)
         VALUES (1,9000001,1,9000001,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','running',300,
         '1970-01-01T00:05:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:01Z','verify','old.mkv');"
    ).execute(&pool).await.unwrap();
    assert_eq!(
        crate::init::init_on(&pool)
            .await
            .unwrap()
            .migrations_applied,
        3
    );
    let row: (String, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT s.target_locator, s.scoped_lease_id, m.session_id
         FROM scan_sessions s LEFT JOIN verification_membership m ON s.id=m.session_id
         WHERE s.id=1 AND scope='verify'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, ("old.mkv".into(), None, None));
}

#[tokio::test]
async fn migration_0067_preserves_request_history() {
    let (pool, _tmp) = pool_one_behind().await;
    apply_through_version(&pool, 26).await;
    crate::test_support::seed_test_storage_root(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO scan_sessions(storage_root_id,root_epoch,owner_node_id,status,
         idle_timeout_seconds,progress_deadline_at,requested_at) VALUES
         (9000001,1,9000001,'requested',30,'1970-01-01T00:00:30Z','1970-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    // Existing roots and active sessions do not opt into new work on upgrade.
    assert_eq!(
        crate::init::init_on(&pool)
            .await
            .unwrap()
            .migrations_applied,
        2
    );
    let prior: (String, Option<i64>) =
        sqlx::query_as("SELECT status, request_id FROM scan_sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(prior, ("requested".into(), None));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM scan_requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let queue = || {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO scan_requests(storage_root_id,scope,idle_timeout_seconds,status)
         VALUES(9000001,'inventory',30,'waiting') RETURNING id",
        )
        .fetch_one(&pool)
    };
    let first = queue().await.unwrap();
    assert!(
        queue()
            .await
            .unwrap_err()
            .as_database_error()
            .unwrap()
            .is_unique_violation()
    );
    sqlx::query("UPDATE scan_requests SET status='cancelled' WHERE id=?")
        .bind(first)
        .execute(&pool)
        .await
        .unwrap();
    assert!(queue().await.unwrap() > first);
}

#[tokio::test]
async fn migration_0068_preserves_existing_queue() {
    let (pool, _tmp) = pool_one_behind().await;
    apply_through_version(&pool, 27).await;
    crate::test_support::seed_test_storage_root(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO scan_requests(storage_root_id,scope,idle_timeout_seconds,status)
         VALUES(9000001,'inventory',30,'waiting')",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        crate::init::init_on(&pool)
            .await
            .unwrap()
            .migrations_applied,
        1
    );
    let row: (String, i64) = sqlx::query_as(
        "SELECT status,(SELECT count(*) FROM sqlite_master
         WHERE name IN ('verification_limits','inventory_drains')) FROM scan_requests",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        ("waiting".into(), 0),
        "the evidence migration keeps existing requests without adding scheduling"
    );
    assert_eq!(
        crate::init::init_on(&pool)
            .await
            .unwrap()
            .migrations_applied,
        0
    );
}

#[tokio::test]
async fn migration_0068_binds_only_existing_timestamps() {
    use crate::repo::scan::sessions::SqliteScanSessionRepo;
    let (pool, _tmp) = pool_one_behind().await;
    apply_through_version(&pool, 27).await;
    crate::test_support::seed_test_rooted_location(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO node_incarnations (incarnation_id,node_id,status,started_at,last_seen_at)
         VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',9000001,'active','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z');
         INSERT INTO scan_sessions(id,storage_root_id,root_epoch,owner_node_id,owner_incarnation_id,status,
         idle_timeout_seconds,progress_deadline_at,requested_at,started_at,next_sequence,batch_count,observation_count,scope,
         terminal_at,location_high_watermark_id)
         SELECT value,9000001,1,9000001,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','succeeded',300,
         '1970-01-01T00:05:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:01Z',1,1,iif(value IN (0,4),1,iif(value=3,4,3)),
         iif(value=3,'inventory','full'),'1970-01-01T00:00:03Z',9000001 FROM json_each('[0,1,2,3,4]');
         INSERT INTO scan_observation_batches(scan_session_id,sequence,request_hash,observation_count,accepted_at,cumulative_observation_count,published_at_acceptance)
         SELECT id,0,printf('%064x',id),observation_count,'1970-01-01T00:00:02Z',observation_count,1 FROM scan_sessions;
         INSERT INTO scan_observations(scan_session_id,batch_sequence,ordinal,provider_relative_locator,provider_object_identity,size_bytes,
         modified_at,stability_started_at,stability_confirmed_at,evidence_json)
         SELECT s.id,0,k.value,CASE WHEN s.id=0 OR k.value=3 THEN 'zero.mkv' WHEN s.id=4 OR k.value=2 THEN 'future.mkv' WHEN k.value=0 THEN 'one.mkv' ELSE 'workflow-fixture.mkv' END,'movie',1,
         '1970-01-01T00:00:00Z','1970-01-01T00:00:00Z','1970-01-01T00:00:00Z',
         CASE WHEN s.id<>3 THEN json_object('size_bytes',1,'modified_at','1970-01-01T00:00:00Z','content_hash','blake3:'||printf('%064x',1),'probe_snapshot',json('{}'),'sidecars',json('[]')) END
         FROM scan_sessions s CROSS JOIN json_each('[0,1,2,3]') k WHERE k.value<s.observation_count;
         INSERT INTO inventory_entries(storage_root_id,provider_relative_locator,last_session_id,verified_at)
         VALUES (9000001,'one.mkv',3,'1970-01-01T00:00:02Z'),(9000001,'workflow-fixture.mkv',3,NULL),
                (9000001,'future.mkv',3,'1970-01-01T00:00:02Z'),(9000001,'zero.mkv',3,'1970-01-01T00:00:02Z');"
    ).execute(&pool).await.unwrap();
    // The unverified sighting differs in size from the seeded live file.
    // Its first inventory lookup must withhold that file on both schemas.
    sqlx::query("UPDATE inventory_entries SET withheld_location_id=9000001 WHERE id=2")
        .execute(&pool)
        .await
        .unwrap();
    crate::init::init_on(&pool).await.unwrap();
    let publishers: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT verified_session_id FROM inventory_entries ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    // The third entry has a newer observation after its last sighting.
    // Backfill stops at that sighting, even on a contradictory catalog.
    assert_eq!(publishers, [Some(2), None, Some(2), Some(0)]);
    let repo = SqliteScanSessionRepo::new(pool.clone().into());
    let root = voom_core::StorageRootId(9_000_001);
    let page = repo.inventory_page(root, None, 2).await.unwrap();
    assert!(page[0].verified_at.is_some());
    assert!(page[1].verified_at.is_none());
    // A linked zero publisher is still invalid.
    assert!(matches!(
        repo.inventory_page(root, Some(voom_core::InventoryEntryId(3)), 1)
            .await,
        Err(voom_core::VoomError::Database { .. })
    ));
    sqlx::query("UPDATE inventory_entries SET withheld_location_id=NULL,verified_session_id=2,verified_at='1970-01-01T00:00:02Z' WHERE id=2")
        .execute(&pool).await.unwrap();
    assert!(matches!(
        repo.inventory_page(root, None, 2).await,
        Err(voom_core::VoomError::Database { .. })
    ));
}
