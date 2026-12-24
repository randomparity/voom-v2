use crate::StorePool;
use std::error::Error as _;
use std::num::TryFromIntError;

use time::OffsetDateTime;
use voom_core::{BundleId, FileVersionId, LeaseId, MediaSnapshotId, WorkerId};

use super::*;

const NOW: &str = "1970-01-01T00:00:00Z";

struct Fixture {
    pool: sqlx::SqlitePool,
    repo: SqliteAudioExtractOperationRepo,
    source_file_version_id: FileVersionId,
    source_bundle_id: BundleId,
    source_media_snapshot_id: MediaSnapshotId,
    lease_id: LeaseId,
    worker_id: WorkerId,
    _tmp: voom_test_support::TempDatabase,
}

async fn fixture() -> Fixture {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap();
    let worker_id = WorkerId(
        sqlx::query(
            "INSERT INTO workers \
         (name, kind, status, registered_at, last_seen_at) \
         VALUES ('probe', 'synthetic', 'active', ?, ?)",
        )
        .bind(NOW)
        .bind(NOW)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );
    let job_id = sqlx::query(
        "INSERT INTO jobs (kind, state, priority, created_at, updated_at) \
         VALUES ('audio-extract-test', 'open', 0, ?, ?)",
    )
    .bind(NOW)
    .bind(NOW)
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let ticket_id = sqlx::query(
        "INSERT INTO tickets \
         (job_id, kind, state, priority, payload, attempt, max_attempts, \
          next_eligible_at, created_at, state_changed_at) \
         VALUES (?, 'audio-extract-test', 'leased', 0, '{}', 1, 3, ?, ?, ?)",
    )
    .bind(job_id)
    .bind(NOW)
    .bind(NOW)
    .bind(NOW)
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let lease_id = LeaseId(
        sqlx::query(
            "INSERT INTO leases \
             (ticket_id, worker_id, state, acquired_at, expires_at, last_heartbeat_at, \
              ttl_seconds) \
             VALUES (?, ?, 'held', ?, '1970-01-01T01:00:00Z', ?, 3600)",
        )
        .bind(ticket_id)
        .bind(i64::try_from(worker_id.0).unwrap())
        .bind(NOW)
        .bind(NOW)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );
    let work_id = sqlx::query(
        "INSERT INTO media_works (kind, display_title, created_at) \
         VALUES ('movie', 'Movie', ?)",
    )
    .bind(NOW)
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let variant_id = sqlx::query(
        "INSERT INTO media_variants (media_work_id, label, created_at) VALUES (?, 'main', ?)",
    )
    .bind(work_id)
    .bind(NOW)
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let source_bundle_id = BundleId(
        sqlx::query(
            "INSERT INTO asset_bundles (media_variant_id, display_name, created_at) \
             VALUES (?, 'Movie', ?)",
        )
        .bind(variant_id)
        .bind(NOW)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );
    let asset_id = sqlx::query("INSERT INTO file_assets (created_at) VALUES (?)")
        .bind(NOW)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
    let source_file_version_id = FileVersionId(
        sqlx::query(
            "INSERT INTO file_versions \
             (file_asset_id, content_hash, size_bytes, produced_by, created_at) \
             VALUES (?, 'blake3:source', 10, 'external_observed', ?)",
        )
        .bind(asset_id)
        .bind(NOW)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );
    let source_media_snapshot_id = MediaSnapshotId(
        sqlx::query(
            "INSERT INTO media_snapshots (file_version_id, probed_by, probed_at, payload) \
             VALUES (?, ?, ?, '{}')",
        )
        .bind(i64::try_from(source_file_version_id.0).unwrap())
        .bind(i64::try_from(worker_id.0).unwrap())
        .bind(NOW)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );
    Fixture {
        pool: pool.clone(),
        repo: SqliteAudioExtractOperationRepo::new(pool.into()),
        source_file_version_id,
        source_bundle_id,
        source_media_snapshot_id,
        lease_id,
        worker_id,
        _tmp: tmp,
    }
}

impl Fixture {
    fn operation(&self) -> NewAudioExtractOperation {
        NewAudioExtractOperation {
            operation_key: "extract:v1:key".to_owned(),
            operation_id: Some("op-1".to_owned()),
            source_file_version_id: self.source_file_version_id,
            source_bundle_id: self.source_bundle_id,
            source_media_snapshot_id: self.source_media_snapshot_id,
        }
    }

    fn claim(&self, generation: u32, token: &str) -> NewAudioExtractClaim {
        NewAudioExtractClaim {
            operation_key: "extract:v1:key".to_owned(),
            expected_generation: generation,
            lease_id: self.lease_id,
            claim_token: token.to_owned(),
            expires_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
        }
    }
}

fn outputs() -> Vec<NewAudioExtractOutput> {
    vec![
        NewAudioExtractOutput {
            output_id: Some("out-1".to_owned()),
            source_snapshot_stream_id: "stream-1".to_owned(),
            source_provider_stream_index: 1,
            bundle_role: "commentary_audio".to_owned(),
            target_path: "/committed/audio-1.ogg".to_owned(),
        },
        NewAudioExtractOutput {
            output_id: Some("out-2".to_owned()),
            source_snapshot_stream_id: "stream-2".to_owned(),
            source_provider_stream_index: 2,
            bundle_role: "external_audio".to_owned(),
            target_path: "/committed/audio-2.ogg".to_owned(),
        },
    ]
}

#[tokio::test]
async fn create_planned_persists_ordered_outputs_and_replays_exact_input() {
    let fixture = fixture().await;
    let now = OffsetDateTime::from_unix_timestamp(0).unwrap();

    let first = fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let replay = fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();

    assert_eq!(first, replay);
    assert_eq!(first.operation.state, AudioExtractOperationState::Planned);
    assert_eq!(
        first
            .outputs
            .iter()
            .map(|output| output.output_id.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("out-1"), Some("out-2")]
    );
}

#[tokio::test]
async fn create_planned_rejects_id_above_sqlite_range_before_binding() {
    let fixture = fixture().await;
    let mut operation = fixture.operation();
    operation.source_file_version_id = FileVersionId(u64::MAX);
    let operation_key = operation.operation_key.clone();

    let error = fixture
        .repo
        .create_planned(
            operation,
            &outputs(),
            OffsetDateTime::from_unix_timestamp(0).unwrap(),
        )
        .await
        .unwrap_err();

    assert_eq!(error.code(), "DB_UNREACHABLE");
    assert!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<TryFromIntError>())
            .is_some(),
        "oversized ID must fail checked conversion before SQLite binding: {error:?}"
    );
    assert!(
        error
            .to_string()
            .contains("audio_extract_operations.source_file_version_id")
    );
    let inserted: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audio_extract_operations WHERE operation_key = ?")
            .bind(operation_key)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(inserted, 0, "failed conversion must not insert a row");
}

#[tokio::test]
async fn get_exact_by_key_rejects_negative_persisted_operation_id() {
    let fixture = fixture().await;
    let mut operation = fixture.operation();
    operation.operation_key = "extract:v1:negative-id".to_owned();
    sqlx::query(
        "INSERT INTO audio_extract_operations \
         (id, operation_key, operation_id, source_file_version_id, source_bundle_id, \
          source_media_snapshot_id, state, created_at) \
         VALUES (-1, ?, ?, ?, ?, ?, 'planned', ?)",
    )
    .bind(&operation.operation_key)
    .bind(&operation.operation_id)
    .bind(i64::try_from(operation.source_file_version_id.0).unwrap())
    .bind(i64::try_from(operation.source_bundle_id.0).unwrap())
    .bind(i64::try_from(operation.source_media_snapshot_id.0).unwrap())
    .bind(NOW)
    .execute(&fixture.pool)
    .await
    .unwrap();

    let result = fixture.repo.get_exact_by_key(&operation, &[]).await;
    let Err(error) = result else {
        panic!("negative persisted ID must not wrap to u64");
    };

    assert_eq!(error.code(), "DB_UNREACHABLE");
    assert!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<TryFromIntError>())
            .is_some(),
        "negative persisted ID must retain TryFromIntError: {error:?}"
    );
    assert!(error.to_string().contains("audio_extract_operations.id"));
}

#[tokio::test]
async fn create_planned_rejects_semantic_drift_for_an_existing_key() {
    let fixture = fixture().await;
    let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let mut drifted = outputs();
    drifted[1].target_path = "/committed/drifted.ogg".to_owned();

    let error = fixture
        .repo
        .create_planned(fixture.operation(), &drifted, now)
        .await
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("does not match persisted descriptor")
    );
}

#[tokio::test]
async fn claim_fences_competing_tokens_until_expiry() {
    let fixture = fixture().await;
    let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let claim = NewAudioExtractClaim {
        operation_key: "extract:v1:key".to_owned(),
        expected_generation: 0,
        lease_id: fixture.lease_id,
        claim_token: "claim-one".to_owned(),
        expires_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
    };
    fixture.repo.acquire_claim(&claim, now).await.unwrap();

    let mut competing = claim.clone();
    competing.claim_token = "claim-two".to_owned();
    let error = fixture
        .repo
        .acquire_claim(&competing, OffsetDateTime::from_unix_timestamp(5).unwrap())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("claim is held"));

    competing.expires_at = OffsetDateTime::from_unix_timestamp(20).unwrap();
    fixture
        .repo
        .acquire_claim(&competing, OffsetDateTime::from_unix_timestamp(11).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn release_claim_contract_releases_the_current_extract_claim() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let claim = fixture.claim(0, "current");
    fixture.repo.acquire_claim(&claim, now).await.unwrap();

    fixture.repo.release_claim_if_current(&claim).await.unwrap();

    let claim_token: Option<String> = sqlx::query_scalar(
        "SELECT claim_token FROM audio_extract_operations WHERE operation_key = ?",
    )
    .bind(&claim.operation_key)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(claim_token, None);
}

#[tokio::test]
async fn release_claim_contract_ignores_stale_and_replaced_extract_claims() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let first = fixture.claim(0, "first");
    fixture.repo.acquire_claim(&first, now).await.unwrap();
    let stale_generation = fixture.claim(1, "first");

    fixture
        .repo
        .release_claim_if_current(&stale_generation)
        .await
        .unwrap();

    let claim_token: Option<String> = sqlx::query_scalar(
        "SELECT claim_token FROM audio_extract_operations WHERE operation_key = ?",
    )
    .bind(&first.operation_key)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(claim_token.as_deref(), Some("first"));

    let mut replacement = fixture.claim(0, "replacement");
    replacement.expires_at = OffsetDateTime::from_unix_timestamp(20).unwrap();
    fixture
        .repo
        .acquire_claim(
            &replacement,
            OffsetDateTime::from_unix_timestamp(11).unwrap(),
        )
        .await
        .unwrap();
    fixture.repo.release_claim_if_current(&first).await.unwrap();

    let claim_token: Option<String> = sqlx::query_scalar(
        "SELECT claim_token FROM audio_extract_operations WHERE operation_key = ?",
    )
    .bind(&first.operation_key)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(claim_token.as_deref(), Some("replacement"));
}

#[tokio::test]
async fn release_claim_contract_ignores_released_and_committed_extract_claims() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let released = fixture.claim(0, "released");
    fixture.repo.acquire_claim(&released, now).await.unwrap();
    fixture
        .repo
        .release_claim_if_current(&released)
        .await
        .unwrap();
    fixture
        .repo
        .release_claim_if_current(&released)
        .await
        .unwrap();

    let committed = fixture.claim(0, "committed");
    fixture.repo.acquire_claim(&committed, now).await.unwrap();
    sqlx::query(
        "UPDATE audio_extract_operations SET state = 'committed', finished_at = ? \
         WHERE operation_key = ?",
    )
    .bind(NOW)
    .bind(&committed.operation_key)
    .execute(&fixture.pool)
    .await
    .unwrap();

    fixture
        .repo
        .release_claim_if_current(&committed)
        .await
        .unwrap();
}

#[tokio::test]
async fn lease_heartbeat_cannot_resurrect_an_expired_operation_claim() {
    let fixture = fixture().await;
    let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let claim = NewAudioExtractClaim {
        operation_key: "extract:v1:key".to_owned(),
        expected_generation: 0,
        lease_id: fixture.lease_id,
        claim_token: "claim-one".to_owned(),
        expires_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
    };
    fixture.repo.acquire_claim(&claim, now).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();

    let error = SqliteAudioExtractOperationRepo::renew_claims_for_lease_in_tx(
        &mut tx,
        fixture.lease_id,
        OffsetDateTime::from_unix_timestamp(20).unwrap(),
        OffsetDateTime::from_unix_timestamp(11).unwrap(),
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("cannot renew an expired"));
    tx.rollback().await.unwrap();
    let expires_at: String = sqlx::query_scalar(
        "SELECT claim_expires_at FROM audio_extract_operations WHERE operation_key = ?",
    )
    .bind("extract:v1:key")
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        OffsetDateTime::parse(&expires_at, &time::format_description::well_known::Rfc3339).unwrap(),
        OffsetDateTime::from_unix_timestamp(10).unwrap()
    );
}

#[tokio::test]
async fn claim_assertion_preserves_heartbeat_extended_expiry() {
    let fixture = fixture().await;
    let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let claim = NewAudioExtractClaim {
        operation_key: "extract:v1:key".to_owned(),
        expected_generation: 0,
        lease_id: fixture.lease_id,
        claim_token: "claim-one".to_owned(),
        expires_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
    };
    fixture.repo.acquire_claim(&claim, now).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    SqliteAudioExtractOperationRepo::renew_claims_for_lease_in_tx(
        &mut tx,
        fixture.lease_id,
        OffsetDateTime::from_unix_timestamp(20).unwrap(),
        OffsetDateTime::from_unix_timestamp(5).unwrap(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    fixture
        .repo
        .assert_live_claim(&claim, OffsetDateTime::from_unix_timestamp(11).unwrap())
        .await
        .unwrap();

    let expires_at: String = sqlx::query_scalar(
        "SELECT claim_expires_at FROM audio_extract_operations WHERE operation_key = ?",
    )
    .bind("extract:v1:key")
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        OffsetDateTime::parse(&expires_at, &time::format_description::well_known::Rfc3339).unwrap(),
        OffsetDateTime::from_unix_timestamp(20).unwrap()
    );
}

#[tokio::test]
async fn dispatch_attempt_and_paths_are_durable_before_send() {
    let fixture = fixture().await;
    let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let claim = NewAudioExtractClaim {
        operation_key: "extract:v1:key".to_owned(),
        expected_generation: 0,
        lease_id: fixture.lease_id,
        claim_token: "claim-one".to_owned(),
        expires_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
    };
    fixture.repo.acquire_claim(&claim, now).await.unwrap();

    let attempt = fixture
        .repo
        .record_dispatch_attempt(
            &claim,
            NewAudioExtractDispatchAttempt {
                worker_id: fixture.worker_id,
                worker_epoch: 0,
                idempotency_key: "audio-extract:key:0".to_owned(),
                attempt_directory: "/staging/attempt-0".to_owned(),
                paths: vec![
                    "/staging/attempt-0/out-1.ogg".to_owned(),
                    "/staging/attempt-0/out-2.ogg".to_owned(),
                ],
            },
            now,
        )
        .await
        .unwrap();

    let stored_paths: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM audio_extract_dispatch_attempt_paths \
         WHERE attempt_id = ? ORDER BY ordinal",
    )
    .bind(i64::try_from(attempt.id.0).unwrap())
    .fetch_all(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(stored_paths, attempt.paths);
    assert_eq!(attempt.status, AudioExtractDispatchAttemptStatus::Active);
}

#[tokio::test]
async fn terminal_dispatch_advance_fences_stale_generation_completion() {
    let fixture = fixture().await;
    let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let claim = NewAudioExtractClaim {
        operation_key: "extract:v1:key".to_owned(),
        expected_generation: 0,
        lease_id: fixture.lease_id,
        claim_token: "claim-one".to_owned(),
        expires_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
    };
    fixture.repo.acquire_claim(&claim, now).await.unwrap();
    let attempt = fixture
        .repo
        .record_dispatch_attempt(
            &claim,
            NewAudioExtractDispatchAttempt {
                worker_id: fixture.worker_id,
                worker_epoch: 0,
                idempotency_key: "audio-extract:key:0".to_owned(),
                attempt_directory: "/staging/attempt-0".to_owned(),
                paths: vec!["/staging/attempt-0/out-1.ogg".to_owned()],
            },
            now,
        )
        .await
        .unwrap();

    fixture
        .repo
        .mark_dispatch_terminal(
            &claim,
            attempt.id,
            OffsetDateTime::from_unix_timestamp(1).unwrap(),
        )
        .await
        .unwrap();
    fixture
        .repo
        .advance_terminal_generation(
            &claim,
            attempt.id,
            OffsetDateTime::from_unix_timestamp(1).unwrap(),
        )
        .await
        .unwrap();

    let operation = fixture
        .repo
        .get_exact_by_key(&fixture.operation(), &outputs())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(operation.operation.dispatch_generation, 1);
    let stale_error = fixture
        .repo
        .mark_dispatch_terminal(
            &claim,
            attempt.id,
            OffsetDateTime::from_unix_timestamp(2).unwrap(),
        )
        .await
        .unwrap_err();
    assert!(
        stale_error
            .to_string()
            .contains("lost its claim or is not active")
    );
}

#[tokio::test]
async fn quarantined_dispatch_requires_expiry_and_exact_operator_acknowledgement() {
    let fixture = fixture().await;
    let now = OffsetDateTime::from_unix_timestamp(0).unwrap();
    fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let claim = NewAudioExtractClaim {
        operation_key: "extract:v1:key".to_owned(),
        expected_generation: 0,
        lease_id: fixture.lease_id,
        claim_token: "claim-one".to_owned(),
        expires_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
    };
    fixture.repo.acquire_claim(&claim, now).await.unwrap();
    let attempt = fixture
        .repo
        .record_dispatch_attempt(
            &claim,
            NewAudioExtractDispatchAttempt {
                worker_id: fixture.worker_id,
                worker_epoch: 7,
                idempotency_key: "audio-extract:key:0".to_owned(),
                attempt_directory: "/staging/attempt-0".to_owned(),
                paths: vec!["/staging/attempt-0/out-1.ogg".to_owned()],
            },
            now,
        )
        .await
        .unwrap();
    fixture
        .repo
        .quarantine_dispatch(
            &claim,
            attempt.id,
            OffsetDateTime::from_unix_timestamp(1).unwrap(),
        )
        .await
        .unwrap();

    let live_error = fixture
        .repo
        .acknowledge_quiescence(
            &AudioExtractQuiescenceAcknowledgement {
                operation_key: "extract:v1:key".to_owned(),
                generation: 0,
                attempt_id: attempt.id,
                worker_id: fixture.worker_id,
                worker_epoch: 7,
                idempotency_key: "audio-extract:key:0".to_owned(),
                acknowledged_by: "operator".to_owned(),
            },
            OffsetDateTime::from_unix_timestamp(5).unwrap(),
        )
        .await
        .unwrap_err();
    assert!(live_error.to_string().contains("does not exactly match"));

    let exact = AudioExtractQuiescenceAcknowledgement {
        operation_key: "extract:v1:key".to_owned(),
        generation: 0,
        attempt_id: attempt.id,
        worker_id: fixture.worker_id,
        worker_epoch: 7,
        idempotency_key: "audio-extract:key:0".to_owned(),
        acknowledged_by: "operator".to_owned(),
    };
    let mut mismatches = Vec::new();
    let mut wrong = exact.clone();
    wrong.operation_key = "extract:v1:wrong".to_owned();
    mismatches.push(wrong);
    let mut wrong = exact.clone();
    wrong.generation = 1;
    mismatches.push(wrong);
    let mut wrong = exact.clone();
    wrong.worker_id = WorkerId(fixture.worker_id.0 + 1);
    mismatches.push(wrong);
    let mut wrong = exact.clone();
    wrong.worker_epoch = 8;
    mismatches.push(wrong);
    let mut wrong = exact.clone();
    wrong.idempotency_key = "audio-extract:wrong:0".to_owned();
    mismatches.push(wrong);
    for mismatch in mismatches {
        let error = fixture
            .repo
            .acknowledge_quiescence(&mismatch, OffsetDateTime::from_unix_timestamp(11).unwrap())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("does not exactly match"));
    }

    fixture
        .repo
        .acknowledge_quiescence(&exact, OffsetDateTime::from_unix_timestamp(11).unwrap())
        .await
        .unwrap();
    let stored = fixture
        .repo
        .get_dispatch_attempt(AudioExtractOperationId(1), 0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, AudioExtractDispatchAttemptStatus::Quiesced);
}

#[tokio::test]
async fn abort_membership_rejects_orphaned_output() {
    let fixture = fixture().await;
    let mut connection = fixture.pool.acquire().await.unwrap();
    connection.close_on_drop();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    // A damaged membership must never become permission for single-intent abort.
    sqlx::query("INSERT INTO audio_extract_operation_outputs (operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index, bundle_role, target_path, artifact_handle_id, artifact_location_id, verification_id, commit_record_id) VALUES (999, 0, 'stream', 0, 'external_audio', '/orphan-output', 1, 1, 1, 42)")
        .execute(&mut *connection).await.unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *connection)
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx_on(&mut connection)
        .await
        .unwrap();
    // Each surviving ID must independently prevent false standalone classification.
    for (commit, handle, verification) in [(42, 1, 1), (42, 2, 2), (43, 1, 2), (43, 2, 1)] {
        let error = SqliteAudioExtractOperationRepo::has_extraction_binding_for_abort_in_tx(
            &mut tx,
            ArtifactCommitRecordId(commit),
            ArtifactHandleId(handle),
            ArtifactVerificationId(verification),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "DB_UNREACHABLE");
        assert!(
            error.to_string().contains("audio_extract_operations"),
            "{error}"
        );
    }
    tx.rollback().await.unwrap();
}

/// Force the planned operation into `state` at `generation`, claimed under `token`.
async fn force_claimed_state(fixture: &Fixture, state: &str, generation: u32, token: &str) -> u64 {
    let now = OffsetDateTime::UNIX_EPOCH;
    let record = fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    sqlx::query("UPDATE audio_extract_operations SET dispatch_generation = ? WHERE id = ?")
        .bind(i64::from(generation))
        .bind(i64::try_from(record.operation.id.0).unwrap())
        .execute(&fixture.pool)
        .await
        .unwrap();
    fixture
        .repo
        .acquire_claim(&fixture.claim(generation, token), now)
        .await
        .unwrap();
    let (finished, recovery) = match state {
        "committed" => (Some(NOW), None),
        "recovery_required" => (None, Some("commit_failure")),
        _ => (None, None),
    };
    sqlx::query(
        "UPDATE audio_extract_operations SET state = ?, finished_at = ?, \
         recovery_failure_class = ?, recovery_error_code = ?, recovery_message = ? WHERE id = ?",
    )
    .bind(state)
    .bind(finished)
    .bind(recovery)
    .bind(recovery)
    .bind(recovery)
    .bind(i64::try_from(record.operation.id.0).unwrap())
    .execute(&fixture.pool)
    .await
    .unwrap();
    record.operation.id.0
}

async fn abandon(fixture: &Fixture, operation_id: u64, generation: u32) -> Result<(), VoomError> {
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let result = SqliteAudioExtractOperationRepo::abandon_operation_in_tx(
        &mut tx,
        AudioExtractOperationId(operation_id),
        generation,
        OffsetDateTime::from_unix_timestamp(20).unwrap(),
    )
    .await;
    tx.commit().await.unwrap();
    result
}

async fn reserved_targets(fixture: &Fixture) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audio_extract_operation_outputs WHERE target_reserved = 1",
    )
    .fetch_one(&fixture.pool)
    .await
    .unwrap()
}

/// Plan (or replay) `operation`, claim it at generation 0, mark it prepared and
/// abandon it. Returns the abandoned operation's key.
async fn abandon_planned(fixture: &Fixture, operation: NewAudioExtractOperation) -> String {
    let now = OffsetDateTime::UNIX_EPOCH;
    let record = fixture
        .repo
        .create_planned(operation, &outputs(), now)
        .await
        .unwrap();
    let mut claim = fixture.claim(0, "live");
    claim
        .operation_key
        .clone_from(&record.operation.operation_key);
    fixture.repo.acquire_claim(&claim, now).await.unwrap();
    sqlx::query("UPDATE audio_extract_operations SET state = 'prepared' WHERE id = ?")
        .bind(i64::try_from(record.operation.id.0).unwrap())
        .execute(&fixture.pool)
        .await
        .unwrap();
    abandon(fixture, record.operation.id.0, 0).await.unwrap();
    record.operation.operation_key
}

fn target_paths(record: &AudioExtractOperationRecord) -> Vec<String> {
    record
        .outputs
        .iter()
        .map(|output| output.target_path.clone())
        .collect()
}

#[tokio::test]
async fn replanning_an_abandoned_extraction_walks_to_a_fresh_key() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    assert_eq!(
        abandon_planned(&fixture, fixture.operation()).await,
        "extract:v1:key"
    );

    // The same extraction is admitted again under the next epoch, and retries replay it.
    let replanned = fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    assert_eq!(
        replanned.operation.operation_key,
        "extract:v1:key#abandoned-1"
    );
    assert_eq!(
        replanned.operation.state,
        AudioExtractOperationState::Planned
    );
    assert_eq!(
        target_paths(&replanned),
        ["/committed/audio-1.ogg", "/committed/audio-2.ogg"]
    );
    let replay = fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    assert_eq!(replay, replanned);

    assert_eq!(
        abandon_planned(&fixture, fixture.operation()).await,
        "extract:v1:key#abandoned-1"
    );
    let third = fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    assert_eq!(third.operation.operation_key, "extract:v1:key#abandoned-2");
    assert_eq!(reserved_targets(&fixture).await, 2);

    // A live successor is still exactly replayed: a drift under it is refused.
    let mut drifted = outputs();
    drifted[0].bundle_role = "external_audio".to_owned();
    let error = fixture
        .repo
        .create_planned(fixture.operation(), &drifted, now)
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Conflict(_)), "{error:?}");

    // An abandoned row is history: a re-plan that changes only fields outside the
    // key hash walks past it.
    abandon_planned(&fixture, fixture.operation()).await;
    let changed = fixture
        .repo
        .create_planned(fixture.operation(), &drifted, now)
        .await
        .unwrap();
    assert_eq!(
        changed.operation.operation_key,
        "extract:v1:key#abandoned-3"
    );
    assert_eq!(changed.outputs[0].bundle_role, "external_audio");
}

#[tokio::test]
async fn reserved_target_is_a_typed_conflict_until_its_holder_is_abandoned() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    let holder = fixture
        .repo
        .create_planned(fixture.operation(), &outputs(), now)
        .await
        .unwrap();
    let mut other = fixture.operation();
    other.operation_key = "extract:v1:other-snapshot".to_owned();

    let error = fixture
        .repo
        .create_planned(other.clone(), &outputs(), now)
        .await
        .unwrap_err();
    let VoomError::Conflict(message) = &error else {
        panic!("{error:?}")
    };
    assert!(message.contains("/committed/audio-1.ogg"), "{message}");
    assert!(
        message.contains(&format!(
            "extraction operation {} (planned)",
            holder.operation.id
        )),
        "{message}"
    );
    let operations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audio_extract_operations")
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(operations, 1, "a refused plan inserts nothing");

    // Once the holder is abandoned, the other key is admitted over the same targets.
    abandon_planned(&fixture, fixture.operation()).await;
    let admitted = fixture
        .repo
        .create_planned(other, &outputs(), now)
        .await
        .unwrap();
    assert_eq!(
        admitted.operation.operation_key,
        "extract:v1:other-snapshot"
    );
    assert_eq!(target_paths(&admitted), target_paths(&holder));
}

async fn operation_row(fixture: &Fixture) -> (String, Option<i64>, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT state, claim_lease_id, finished_at, recovery_failure_class \
         FROM audio_extract_operations WHERE operation_key = 'extract:v1:key'",
    )
    .fetch_one(&fixture.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn abandon_operation_releases_claim_at_exact_generation() {
    for state in ["prepared", "recovery_required"] {
        let fixture = fixture().await;
        let id = force_claimed_state(&fixture, state, 3, "live").await;

        abandon(&fixture, id, 3).await.unwrap();
        assert_eq!(
            reserved_targets(&fixture).await,
            0,
            "{state} targets released"
        );

        // The terminal row holds no claim or recovery evidence and reads back typed.
        assert_eq!(
            operation_row(&fixture).await,
            (
                "abandoned".to_owned(),
                None,
                Some("1970-01-01T00:00:20.000000000Z".to_owned()),
                None
            )
        );
        let record = fixture
            .repo
            .get_exact_by_key(&fixture.operation(), &outputs())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.operation.state,
            AudioExtractOperationState::Abandoned
        );
    }
}

#[tokio::test]
async fn abandon_operation_refuses_stale_generation_and_ineligible_states() {
    // A delayed abandonment must never terminate a newer generation's work.
    let stale = fixture().await;
    let id = force_claimed_state(&stale, "prepared", 3, "live").await;
    for (target, generation) in [(id, 2), (id, 4), (id + 1, 3)] {
        let error = abandon(&stale, target, generation).await.unwrap_err();
        assert!(matches!(error, VoomError::Conflict(_)), "{error:?}");
    }
    assert_eq!(operation_row(&stale).await.0, "prepared");
    assert_eq!(reserved_targets(&stale).await, 2);

    for state in ["planned", "staged", "committed"] {
        let fixture = fixture().await;
        let id = force_claimed_state(&fixture, state, 0, "live").await;
        let before = operation_row(&fixture).await;
        let error = abandon(&fixture, id, 0).await.unwrap_err();
        assert!(
            matches!(error, VoomError::Conflict(_)),
            "{state}: {error:?}"
        );
        assert_eq!(operation_row(&fixture).await, before, "{state} changed");
        assert_eq!(
            reserved_targets(&fixture).await,
            2,
            "{state} released targets"
        );
    }

    let repeated = fixture().await;
    let id = force_claimed_state(&repeated, "prepared", 0, "live").await;
    abandon(&repeated, id, 0).await.unwrap();
    let error = abandon(&repeated, id, 0).await.unwrap_err();
    assert!(matches!(error, VoomError::Conflict(_)), "{error:?}");
}

#[tokio::test]
async fn abandoned_operation_cannot_be_reclaimed() {
    let fixture = fixture().await;
    let id = force_claimed_state(&fixture, "prepared", 0, "live").await;
    abandon(&fixture, id, 0).await.unwrap();

    // A released claim on a non-committed row is otherwise claimable.
    let error = fixture
        .repo
        .acquire_claim(&fixture.claim(0, "late"), OffsetDateTime::UNIX_EPOCH)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("claim is held or generation changed")
    );
    assert_eq!(operation_row(&fixture).await.1, None);
}

#[tokio::test]
async fn commit_association_reports_abandoned_operation_as_conflict() {
    let fixture = fixture().await;
    let id = force_claimed_state(&fixture, "prepared", 0, "live").await;
    let mut connection = fixture.pool.acquire().await.unwrap();
    connection.close_on_drop();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE audio_extract_operation_outputs SET artifact_handle_id = 1, \
         artifact_location_id = 1, verification_id = 1, commit_record_id = 42 \
         WHERE operation_id = ? AND ordinal = 0",
    )
    .bind(i64::try_from(id).unwrap())
    .execute(&mut *connection)
    .await
    .unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *connection)
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx_on(&mut connection)
        .await
        .unwrap();
    SqliteAudioExtractOperationRepo::abandon_operation_in_tx(
        &mut tx,
        AudioExtractOperationId(id),
        0,
        OffsetDateTime::UNIX_EPOCH,
    )
    .await
    .unwrap();

    let error = SqliteAudioExtractOperationRepo::operation_for_commit_in_tx(
        &mut tx,
        ArtifactCommitRecordId(42),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, VoomError::Conflict(_)), "{error:?}");
    assert!(error.to_string().contains("is abandoned"), "{error}");

    // A missing claim on a live state stays corruption, not a domain answer.
    sqlx::query(
        "UPDATE audio_extract_operations SET state = 'prepared', finished_at = NULL WHERE id = ?",
    )
    .bind(i64::try_from(id).unwrap())
    .execute(&mut **tx)
    .await
    .unwrap();
    let error = SqliteAudioExtractOperationRepo::operation_for_commit_in_tx(
        &mut tx,
        ArtifactCommitRecordId(42),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "DB_UNREACHABLE", "{error:?}");
    tx.rollback().await.unwrap();

    // An abandoned row that still holds a claim violates the schema; it is corrupt.
    crate::test_support::with_check_constraints_disabled(&fixture.pool, |connection| {
        Box::pin(async move {
            sqlx::query(
                "UPDATE audio_extract_operations SET state = 'abandoned', finished_at = ? \
                 WHERE id = ?",
            )
            .bind(NOW)
            .bind(i64::try_from(id).unwrap())
            .execute(&mut *connection)
            .await
            .map(|_| ())
        })
    })
    .await
    .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let error = SqliteAudioExtractOperationRepo::operation_for_commit_in_tx(
        &mut tx,
        ArtifactCommitRecordId(42),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "DB_UNREACHABLE", "{error:?}");
    assert!(error.to_string().contains("still holds a claim"), "{error}");
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn unknown_persisted_state_is_a_database_error() {
    let fixture = fixture().await;
    force_claimed_state(&fixture, "planned", 0, "live").await;
    crate::test_support::with_check_constraints_disabled(&fixture.pool, |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE audio_extract_operations SET state = 'abandoned_later'")
                .execute(&mut *connection)
                .await
                .map(|_| ())
        })
    })
    .await
    .unwrap();

    let error = fixture
        .repo
        .get_exact_by_key(&fixture.operation(), &outputs())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "DB_UNREACHABLE", "{error:?}");
    assert!(error.to_string().contains("not in vocab"), "{error}");
}

#[tokio::test]
async fn get_by_id_reads_the_operation_and_misses_unknown_ids() {
    let fixture = fixture().await;
    let id = force_claimed_state(&fixture, "prepared", 2, "live").await;
    let by_key = fixture
        .repo
        .get_exact_by_key(&fixture.operation(), &outputs())
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&fixture.pool)
        .await
        .unwrap();
    let by_id =
        SqliteAudioExtractOperationRepo::get_by_id_in_tx(&mut tx, AudioExtractOperationId(id))
            .await
            .unwrap();
    assert_eq!(by_id, by_key);
    // Group abandonment resolves by id with or without a live claim.
    for missing in [id + 1, u64::MAX] {
        let found = SqliteAudioExtractOperationRepo::get_by_id_in_tx(
            &mut tx,
            AudioExtractOperationId(missing),
        )
        .await;
        assert_eq!(found.unwrap(), None, "{missing}");
    }
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn create_planned_waits_for_a_concurrent_writer_instead_of_failing_busy() {
    let fixture = fixture().await;
    let mut holder =
        crate::tx::begin_read_then_write(&StorePool::wrap(&fixture.pool), "test: holder")
            .await
            .unwrap();
    sqlx::query("UPDATE workers SET last_seen_at = last_seen_at")
        .execute(&mut **holder)
        .await
        .unwrap();
    let repo = fixture.repo.clone();
    let operation = fixture.operation();
    let planned = tokio::spawn(async move {
        repo.create_planned(operation, &outputs(), OffsetDateTime::UNIX_EPOCH)
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !planned.is_finished(),
        "create_planned must wait for the writer"
    );
    holder.commit().await.unwrap();
    planned.await.unwrap().unwrap();
}
