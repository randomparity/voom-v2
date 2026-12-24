use crate::StorePool;
use std::error::Error;

use time::OffsetDateTime;
use voom_core::{FileVersionId, LeaseId, MediaSnapshotId};

use super::*;
use crate::test_support::with_check_constraints_disabled;

const NOW: &str = "1970-01-01T00:00:00Z";

struct Fixture {
    pool: sqlx::SqlitePool,
    repo: SqliteAudioSynthesisOperationRepo,
    source_file_version_id: FileVersionId,
    source_media_snapshot_id: MediaSnapshotId,
    lease_id: LeaseId,
    worker_id: u64,
    _tmp: voom_test_support::TempDatabase,
}

async fn fixture() -> Fixture {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap();
    let worker_id = insert_worker(&pool).await;
    let lease_id = insert_lease(&pool, worker_id).await;
    let (source_file_version_id, source_media_snapshot_id) = insert_source(&pool, worker_id).await;
    Fixture {
        pool: pool.clone(),
        repo: SqliteAudioSynthesisOperationRepo::new(pool.into()),
        source_file_version_id,
        source_media_snapshot_id,
        lease_id,
        worker_id,
        _tmp: tmp,
    }
}

async fn insert_worker(pool: &sqlx::SqlitePool) -> u64 {
    sqlx::query(
        "INSERT INTO workers (name, kind, status, registered_at, last_seen_at) \
         VALUES ('synth', 'synthetic', 'active', ?, ?)",
    )
    .bind(NOW)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
    .try_into()
    .unwrap()
}

async fn insert_lease(pool: &sqlx::SqlitePool, worker_id: u64) -> LeaseId {
    let job_id = sqlx::query(
        "INSERT INTO jobs (kind, state, priority, created_at, updated_at) \
         VALUES ('audio-synthesis-test', 'open', 0, ?, ?)",
    )
    .bind(NOW)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let ticket_id = sqlx::query(
        "INSERT INTO tickets \
         (job_id, kind, state, priority, payload, attempt, max_attempts, \
          next_eligible_at, created_at, state_changed_at) \
         VALUES (?, 'audio-synthesis-test', 'leased', 0, '{}', 1, 3, ?, ?, ?)",
    )
    .bind(job_id)
    .bind(NOW)
    .bind(NOW)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    LeaseId(
        sqlx::query(
            "INSERT INTO leases \
             (ticket_id, worker_id, state, acquired_at, expires_at, last_heartbeat_at, \
              ttl_seconds) VALUES (?, ?, 'held', ?, '1970-01-01T01:00:00Z', ?, 3600)",
        )
        .bind(ticket_id)
        .bind(i64::try_from(worker_id).unwrap())
        .bind(NOW)
        .bind(NOW)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    )
}

async fn insert_source(
    pool: &sqlx::SqlitePool,
    worker_id: u64,
) -> (FileVersionId, MediaSnapshotId) {
    let asset_id = sqlx::query("INSERT INTO file_assets (created_at) VALUES (?)")
        .bind(NOW)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
    let file_version_id = FileVersionId(
        sqlx::query(
            "INSERT INTO file_versions \
             (file_asset_id, content_hash, size_bytes, produced_by, created_at) \
             VALUES (?, 'sha256:source', 10, 'external_observed', ?)",
        )
        .bind(asset_id)
        .bind(NOW)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );
    let snapshot_id = MediaSnapshotId(
        sqlx::query(
            "INSERT INTO media_snapshots (file_version_id, probed_by, probed_at, payload) \
             VALUES (?, ?, ?, '{}')",
        )
        .bind(i64::try_from(file_version_id.0).unwrap())
        .bind(i64::try_from(worker_id).unwrap())
        .bind(NOW)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
        .try_into()
        .unwrap(),
    );
    (file_version_id, snapshot_id)
}

impl Fixture {
    fn operation(&self) -> NewAudioSynthesisOperation {
        NewAudioSynthesisOperation {
            operation_key: "synthesis:v1:key".to_owned(),
            planned_operation_id: "node-1".to_owned(),
            source_file_version_id: self.source_file_version_id,
            source_media_snapshot_id: self.source_media_snapshot_id,
            target_codec: "aac".to_owned(),
            target_channels: 2,
            container: "mkv".to_owned(),
            target_path: "/committed/movie.audio-aac.mkv".to_owned(),
        }
    }

    fn claim(&self, generation: u32, token: &str) -> NewAudioSynthesisClaim {
        NewAudioSynthesisClaim {
            operation_key: "synthesis:v1:key".to_owned(),
            expected_generation: generation,
            lease_id: self.lease_id,
            claim_token: token.to_owned(),
            expires_at: OffsetDateTime::from_unix_timestamp(10).unwrap(),
        }
    }
}

fn companions() -> Vec<NewAudioSynthesisCompanion> {
    vec![
        NewAudioSynthesisCompanion {
            companion_id: "companion-1".to_owned(),
            source_snapshot_stream_id: "stream-1".to_owned(),
            source_provider_stream_index: 1,
            result_snapshot_stream_id: "companion-1".to_owned(),
        },
        NewAudioSynthesisCompanion {
            companion_id: "companion-3".to_owned(),
            source_snapshot_stream_id: "stream-3".to_owned(),
            source_provider_stream_index: 3,
            result_snapshot_stream_id: "companion-3".to_owned(),
        },
    ]
}

#[tokio::test]
async fn create_planned_replays_the_exact_ordered_companion_set() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;

    let first = fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let replay = fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();

    assert_eq!(first, replay);
    assert_eq!(first.operation.state, AudioSynthesisOperationState::Planned);
    assert_eq!(
        first
            .companions
            .iter()
            .map(|companion| companion.companion_id.as_str())
            .collect::<Vec<_>>(),
        vec!["companion-1", "companion-3"]
    );
}

#[tokio::test]
async fn an_operation_has_the_settings_of_a_step_only_when_all_are_the_same() {
    let fixture = fixture().await;
    let planned = fixture.operation();
    let stored = fixture
        .repo
        .create_planned(planned.clone(), &companions(), OffsetDateTime::UNIX_EPOCH)
        .await
        .unwrap();
    assert!(stored.has_settings_of(&planned, &companions()));

    let codec = NewAudioSynthesisOperation {
        target_codec: "opus".to_owned(),
        ..planned.clone()
    };
    let channels = NewAudioSynthesisOperation {
        target_channels: 1,
        ..planned.clone()
    };
    let container = NewAudioSynthesisOperation {
        container: "mp4".to_owned(),
        ..planned.clone()
    };
    for changed in [codec, channels, container] {
        assert!(
            !stored.has_settings_of(&changed, &companions()),
            "{changed:?}"
        );
    }
    assert!(!stored.has_settings_of(&planned, &companions()[..1]));
    let mut other_track = companions();
    other_track[1].source_snapshot_stream_id = "stream-4".to_owned();
    assert!(!stored.has_settings_of(&planned, &other_track));
}

#[tokio::test]
async fn malformed_worker_result_preserves_serde_source() {
    let fixture = fixture().await;
    fixture
        .repo
        .create_planned(
            fixture.operation(),
            &companions(),
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    let operation_key = fixture.operation().operation_key.clone();
    with_check_constraints_disabled(&fixture.pool, move |connection| {
        Box::pin(async move {
            sqlx::query(
                "UPDATE audio_synthesis_operations SET worker_result = 'not-json' \
                 WHERE operation_key = ?",
            )
            .bind(operation_key)
            .execute(&mut *connection)
            .await?;
            Ok(())
        })
    })
    .await
    .unwrap();

    let error = fixture
        .repo
        .get_by_key("synthesis:v1:key")
        .await
        .unwrap_err();
    assert_eq!(error.code(), "DB_UNREACHABLE");
    let display = error.to_string();
    let source = error.source().expect("serde source");
    let serde_error = source.downcast_ref::<serde_json::Error>().unwrap();
    assert_eq!(
        display,
        format!("database error: audio synthesis worker_result is invalid JSON: {serde_error}")
    );
}

#[tokio::test]
async fn create_planned_rejects_semantic_or_order_drift() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let mut drifted = fixture.operation();
    drifted.target_channels = 1;

    let error = fixture
        .repo
        .create_planned(drifted, &companions(), now)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("persisted descriptors"));

    let mut unordered = companions();
    unordered.swap(0, 1);
    let error = fixture
        .repo
        .create_planned(fixture.operation(), &unordered, now)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("invalid or unordered"));
}

#[tokio::test]
async fn claim_and_generation_fence_dispatch_paths() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let first_claim = fixture.claim(0, "first");
    fixture.repo.acquire_claim(&first_claim, now).await.unwrap();

    let competing = fixture.claim(0, "competing");
    assert!(fixture.repo.acquire_claim(&competing, now).await.is_err());
    let attempt = fixture
        .repo
        .record_dispatch_attempt(
            &first_claim,
            &NewAudioSynthesisDispatchAttempt {
                dispatch_lease_id: fixture.lease_id,
                worker_id: WorkerId(fixture.worker_id),
                worker_epoch: 7,
                idempotency_key: "synthesis:key:0".to_owned(),
                attempt_directory: "/staging/op/g0".to_owned(),
                staging_path: "/staging/op/g0/result.mkv".to_owned(),
            },
            now,
        )
        .await
        .unwrap();
    fixture
        .repo
        .quarantine_and_advance_generation(&first_claim, attempt.id, now)
        .await
        .unwrap();

    let second_claim = fixture.claim(1, "second");
    fixture
        .repo
        .acquire_claim(&second_claim, now)
        .await
        .unwrap();
    fixture
        .repo
        .assert_live_claim(&second_claim, now)
        .await
        .unwrap();
    let second = fixture
        .repo
        .record_dispatch_attempt(
            &second_claim,
            &NewAudioSynthesisDispatchAttempt {
                dispatch_lease_id: fixture.lease_id,
                worker_id: WorkerId(fixture.worker_id),
                worker_epoch: 8,
                idempotency_key: "synthesis:key:1".to_owned(),
                attempt_directory: "/staging/op/g1".to_owned(),
                staging_path: "/staging/op/g1/result.mkv".to_owned(),
            },
            now,
        )
        .await
        .unwrap();

    assert_eq!(attempt.status, AudioSynthesisDispatchAttemptStatus::Active);
    assert_eq!(second.generation, 1);
    assert_ne!(attempt.staging_path, second.staging_path);
    assert!(
        fixture
            .repo
            .assert_live_claim(&first_claim, now)
            .await
            .is_err()
    );
    let quarantined: String =
        sqlx::query_scalar("SELECT status FROM audio_synthesis_dispatch_attempts WHERE id = ?")
            .bind(i64::try_from(attempt.id.0).unwrap())
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(quarantined, "quarantined");
}

#[tokio::test]
async fn release_claim_contract_releases_the_current_synthesis_claim() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let claim = fixture.claim(0, "current");
    fixture.repo.acquire_claim(&claim, now).await.unwrap();

    fixture.repo.release_claim_exact(&claim).await.unwrap();

    let claim_token: Option<String> = sqlx::query_scalar(
        "SELECT claim_token FROM audio_synthesis_operations WHERE operation_key = ?",
    )
    .bind(&claim.operation_key)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(claim_token, None);
}

#[tokio::test]
async fn release_claim_contract_rejects_stale_and_replaced_synthesis_claims() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let first = fixture.claim(0, "first");
    fixture.repo.acquire_claim(&first, now).await.unwrap();
    let stale_generation = fixture.claim(1, "first");

    let error = fixture
        .repo
        .release_claim_exact(&stale_generation)
        .await
        .unwrap_err();
    assert!(matches!(error, voom_core::VoomError::Conflict(_)));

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
    let error = fixture.repo.release_claim_exact(&first).await.unwrap_err();
    assert!(matches!(error, voom_core::VoomError::Conflict(_)));

    let claim_token: Option<String> = sqlx::query_scalar(
        "SELECT claim_token FROM audio_synthesis_operations WHERE operation_key = ?",
    )
    .bind(&first.operation_key)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(claim_token.as_deref(), Some("replacement"));
}

#[tokio::test]
async fn release_claim_contract_rejects_released_and_committed_synthesis_claims() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let released = fixture.claim(0, "released");
    fixture.repo.acquire_claim(&released, now).await.unwrap();
    fixture.repo.release_claim_exact(&released).await.unwrap();

    let error = fixture
        .repo
        .release_claim_exact(&released)
        .await
        .unwrap_err();
    assert!(matches!(error, voom_core::VoomError::Conflict(_)));

    let committed = fixture.claim(0, "committed");
    fixture.repo.acquire_claim(&committed, now).await.unwrap();
    sqlx::query(
        "UPDATE audio_synthesis_operations SET state = 'committed', finished_at = ? \
         WHERE operation_key = ?",
    )
    .bind(NOW)
    .bind(&committed.operation_key)
    .execute(&fixture.pool)
    .await
    .unwrap();
    let error = fixture
        .repo
        .release_claim_exact(&committed)
        .await
        .unwrap_err();
    assert!(matches!(error, voom_core::VoomError::Conflict(_)));
}

#[tokio::test]
async fn audio_synthesis_dispatch_attempt_status_round_trips_durable_vocabulary() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let claim = fixture.claim(0, "status-vocabulary");
    fixture.repo.acquire_claim(&claim, now).await.unwrap();
    let attempt = fixture
        .repo
        .record_dispatch_attempt(
            &claim,
            &NewAudioSynthesisDispatchAttempt {
                dispatch_lease_id: fixture.lease_id,
                worker_id: WorkerId(fixture.worker_id),
                worker_epoch: 7,
                idempotency_key: "synthesis:status:0".to_owned(),
                attempt_directory: "/staging/op/g0".to_owned(),
                staging_path: "/staging/op/g0/result.mkv".to_owned(),
            },
            now,
        )
        .await
        .unwrap();

    for (stored, expected) in [
        ("active", AudioSynthesisDispatchAttemptStatus::Active),
        ("terminal", AudioSynthesisDispatchAttemptStatus::Terminal),
        (
            "quarantined",
            AudioSynthesisDispatchAttemptStatus::Quarantined,
        ),
        ("quiesced", AudioSynthesisDispatchAttemptStatus::Quiesced),
    ] {
        let (evidence_kind, evidence_at, acknowledged_by) = match expected {
            AudioSynthesisDispatchAttemptStatus::Active
            | AudioSynthesisDispatchAttemptStatus::Quarantined => (None, None, None),
            AudioSynthesisDispatchAttemptStatus::Terminal => {
                (Some("terminal_response"), Some(NOW), None)
            }
            AudioSynthesisDispatchAttemptStatus::Quiesced => (
                Some("operator_acknowledgement"),
                Some(NOW),
                Some("operator"),
            ),
        };
        sqlx::query(
            "UPDATE audio_synthesis_dispatch_attempts \
             SET status = ?, evidence_kind = ?, evidence_at = ?, acknowledged_by = ? \
             WHERE id = ?",
        )
        .bind(stored)
        .bind(evidence_kind)
        .bind(evidence_at)
        .bind(acknowledged_by)
        .bind(i64::try_from(attempt.id.0).unwrap())
        .execute(&fixture.pool)
        .await
        .unwrap();

        let loaded = fixture
            .repo
            .get_dispatch_attempt(attempt.operation_id, attempt.generation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.status, expected);
    }
}

#[test]
fn audio_synthesis_dispatch_attempt_status_is_copy() {
    fn assert_copy<T: Copy>() {}

    assert_copy::<AudioSynthesisDispatchAttemptStatus>();
}

#[tokio::test]
async fn audio_synthesis_dispatch_attempt_status_rejects_unknown_durable_value() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let claim = fixture.claim(0, "invalid-status");
    fixture.repo.acquire_claim(&claim, now).await.unwrap();
    let attempt = fixture
        .repo
        .record_dispatch_attempt(
            &claim,
            &NewAudioSynthesisDispatchAttempt {
                dispatch_lease_id: fixture.lease_id,
                worker_id: WorkerId(fixture.worker_id),
                worker_epoch: 7,
                idempotency_key: "synthesis:invalid-status:0".to_owned(),
                attempt_directory: "/staging/op/g0".to_owned(),
                staging_path: "/staging/op/g0/result.mkv".to_owned(),
            },
            now,
        )
        .await
        .unwrap();
    let attempt_id = i64::try_from(attempt.id.0).unwrap();
    with_check_constraints_disabled(&fixture.pool, move |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE audio_synthesis_dispatch_attempts SET status = ? WHERE id = ?")
                .bind("impossible")
                .bind(attempt_id)
                .execute(&mut *connection)
                .await?;
            Ok(())
        })
    })
    .await
    .unwrap();

    let error = fixture
        .repo
        .get_dispatch_attempt(attempt.operation_id, attempt.generation)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("audio_synthesis_dispatch_attempts.status")
    );
    assert!(error.to_string().contains("impossible"));
}

#[tokio::test]
async fn compatibility_reuse_rejects_corrupt_canonical_lineage() {
    let fixture = fixture().await;
    let record = fixture
        .repo
        .create_planned(
            fixture.operation(),
            &companions()[..1],
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    let companion_id = i64::try_from(record.companions[0].id).unwrap();
    with_check_constraints_disabled(&fixture.pool, move |connection| {
        Box::pin(async move {
            // A corrupt present result index must be decoded before the missing
            // canonical lineage could be classified as absent or retried.
            sqlx::query("UPDATE audio_synthesis_companions SET result_provider_stream_index = -1 WHERE id = ?")
                .bind(companion_id).execute(&mut *connection).await?;
            Ok(())
        })
    }).await.unwrap();
    let error = fixture
        .repo
        .get_by_key(&record.operation.operation_key)
        .await
        .unwrap_err();
    assert!(
        matches!(error, voom_core::VoomError::Database { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("u32 conv from -1"), "{error}");
    let operations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audio_synthesis_operations")
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(
        operations, 1,
        "corrupt canonical evidence cannot create another operation"
    );
}

#[tokio::test]
async fn reset_abandoned_ignores_an_unbound_verification() {
    let fixture = fixture().await;
    let mut tx =
        crate::tx::begin_read_then_write(&StorePool::wrap(&fixture.pool), "test: reset unbound")
            .await
            .unwrap();
    SqliteAudioSynthesisOperationRepo::reset_abandoned_in_tx(
        &mut tx,
        ArtifactVerificationId(1),
        ArtifactHandleId(1),
        fixture.source_file_version_id,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let operations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audio_synthesis_operations")
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(
        operations, 0,
        "a commit with no synthesis producer has nothing to reconcile"
    );
}

#[tokio::test]
async fn typed_worker_identity_round_trips_and_rejects_unrepresentable_values() {
    let fixture = fixture().await;
    let now = OffsetDateTime::UNIX_EPOCH;
    fixture
        .repo
        .create_planned(fixture.operation(), &companions(), now)
        .await
        .unwrap();
    let claim = fixture.claim(0, "typed-worker");
    fixture.repo.acquire_claim(&claim, now).await.unwrap();
    let mut input = NewAudioSynthesisDispatchAttempt {
        dispatch_lease_id: fixture.lease_id,
        worker_id: WorkerId(u64::MAX),
        worker_epoch: 7,
        idempotency_key: "synthesis:typed-worker:0".to_owned(),
        attempt_directory: "/staging/op/g0".to_owned(),
        staging_path: "/staging/op/g0/result.mkv".to_owned(),
    };
    let error = fixture
        .repo
        .record_dispatch_attempt(&claim, &input, now)
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    assert!(
        error
            .to_string()
            .contains("attempt.worker_id: i64 conv from 18446744073709551615")
    );

    input.worker_id = WorkerId(fixture.worker_id);
    let attempt = fixture
        .repo
        .record_dispatch_attempt(&claim, &input, now)
        .await
        .unwrap();
    let worker: WorkerId = attempt.worker_id;
    assert_eq!(worker, input.worker_id);
    let stored = fixture
        .repo
        .get_dispatch_attempt(attempt.operation_id, attempt.generation)
        .await
        .unwrap()
        .unwrap();
    let stored_worker: WorkerId = stored.worker_id;
    assert_eq!(stored_worker, worker);

    // A referenced worker can exist with a corrupt negative ID in SQLite.
    sqlx::query(
        "INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at) \
         VALUES (-1, 'corrupt-worker', 'synthetic', 'active', ?, ?)",
    )
    .bind(NOW)
    .bind(NOW)
    .execute(&fixture.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE audio_synthesis_dispatch_attempts SET worker_id = -1 WHERE id = ?")
        .bind(i64::try_from(attempt.id.0).unwrap())
        .execute(&fixture.pool)
        .await
        .unwrap();
    let error = fixture
        .repo
        .get_dispatch_attempt(attempt.operation_id, attempt.generation)
        .await
        .unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
    assert!(
        error
            .to_string()
            .contains("audio_synthesis_dispatch_attempts.worker_id: u64 conv from -1")
    );
}
