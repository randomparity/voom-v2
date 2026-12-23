use super::*;
use crate::repo::media::artifacts::{ArtifactLocationKind, NewArtifactLocation};

use crate::repo::media::artifacts::tests::{
    failed_verification, pool, sample_new_handle, successful_verification, verification_worker,
};
use crate::test_support::ArtifactRepoTestExt as _;
use serde_json::json;
use time::OffsetDateTime;
use voom_core::{ErrorCode, FailureClass, LeaseId, TicketId};

#[tokio::test]
async fn list_verifications_rejects_unknown_persisted_failure_class() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/out.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            failed_verification(
                handle.id,
                location.id,
                worker_id,
                &location.value,
                ErrorCode::VerificationFailure,
                0,
            ),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE artifact_verifications SET failure_class = 'future_failure' WHERE id = ?")
        .bind(i64::try_from(verification.id.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let error = repo.list_verifications(handle.id).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(
        error
            .to_string()
            .contains("artifact_verifications.failure_class")
    );
}

#[tokio::test]
async fn record_verification_persists_success_and_failure_rows() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/out.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let succeeded = repo
        .record_verification_in_tx(
            &mut tx,
            NewArtifactVerification {
                artifact_handle_id: handle.id,
                artifact_location_id: location.id,
                path: "/staging/out.mkv".to_owned(),
                worker_id,
                workflow_ticket_id: None,
                workflow_lease_id: None,
                status: ArtifactVerificationStatus::Succeeded,
                expected_size_bytes: 1024,
                expected_checksum: "abc".to_owned(),
                observed_size_bytes: Some(1024),
                observed_checksum: Some("abc".to_owned()),
                failure_class: None,
                error_code: None,
                message: None,
                report: json!({"hash": "matched"}),
                started_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1),
            },
        )
        .await
        .unwrap();
    let failed = repo
        .record_verification_in_tx(
            &mut tx,
            NewArtifactVerification {
                artifact_handle_id: handle.id,
                artifact_location_id: location.id,
                path: "/staging/out.mkv".to_owned(),
                worker_id,
                workflow_ticket_id: None,
                workflow_lease_id: None,
                status: ArtifactVerificationStatus::Failed,
                expected_size_bytes: 1024,
                expected_checksum: "abc".to_owned(),
                observed_size_bytes: None,
                observed_checksum: None,
                failure_class: Some(FailureClass::ArtifactUnavailable),
                error_code: Some(ErrorCode::ArtifactUnavailable),
                message: Some("read failed".to_owned()),
                report: json!({"attempt": 2}),
                started_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(2),
                finished_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(3),
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(succeeded.status, ArtifactVerificationStatus::Succeeded);
    assert_eq!(failed.status, ArtifactVerificationStatus::Failed);
    let rows = repo.list_verifications(handle.id).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].report, json!({"hash": "matched"}));
    assert_eq!(rows[1].error_code, Some(ErrorCode::ArtifactUnavailable));
}

#[tokio::test]
async fn latest_successful_verification_uses_live_staging_location() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let old_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/old.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    repo.retire_location(
        old_location.id,
        OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(10),
    )
    .await
    .unwrap();
    let live_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/live.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(11),
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let retired_success = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                old_location.id,
                worker_id,
                &old_location.value,
                "retired",
                20,
            ),
        )
        .await
        .unwrap();
    let live_success = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                live_location.id,
                worker_id,
                &live_location.value,
                "live-old",
                21,
            ),
        )
        .await
        .unwrap();
    let latest_live_success = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                live_location.id,
                worker_id,
                &live_location.value,
                "live-new",
                22,
            ),
        )
        .await
        .unwrap();
    let _ignored_failure = repo
        .record_verification_in_tx(
            &mut tx,
            failed_verification(
                handle.id,
                live_location.id,
                worker_id,
                &live_location.value,
                ErrorCode::VerificationFailure,
                23,
            ),
        )
        .await
        .unwrap();

    let latest = repo
        .latest_successful_verification_for_live_staging_in_tx(&mut tx, handle.id)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();

    assert!(retired_success.id.0 < live_success.id.0);
    assert_eq!(latest.id, latest_live_success.id);
    assert_eq!(latest.report, json!({"label": "live-new"}));
}

#[tokio::test]
async fn workflow_verification_is_unique_per_lease_but_allows_ticket_retry() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::LocalPath,
            value: "/media/retry.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    seed_ticket_and_leases(&pool, worker_id).await;

    let mut first = successful_verification(
        handle.id,
        location.id,
        worker_id,
        &location.value,
        "first",
        1,
    );
    first.workflow_ticket_id = Some(TicketId(1));
    first.workflow_lease_id = Some(LeaseId(1));
    let mut half_owned = first.clone();
    half_owned.workflow_lease_id = None;
    let mut invalid_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let invalid = repo
        .record_verification_in_tx(&mut invalid_tx, half_owned)
        .await
        .unwrap_err();
    assert!(matches!(invalid, VoomError::Config(_)));
    invalid_tx.rollback().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let first_verification = repo
        .record_verification_in_tx(&mut tx, first.clone())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let half_owned_update =
        sqlx::query("UPDATE artifact_verifications SET workflow_lease_id = NULL WHERE id = ?")
            .bind(i64::try_from(first_verification.id.0).unwrap())
            .execute(&pool)
            .await
            .unwrap_err();
    assert!(
        half_owned_update
            .to_string()
            .contains("CHECK constraint failed")
    );

    let mut duplicate_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let duplicate = repo
        .record_verification_in_tx(&mut duplicate_tx, first)
        .await
        .unwrap_err();
    assert!(matches!(duplicate, voom_core::VoomError::Database { .. }));
    duplicate_tx.rollback().await.unwrap();

    let mut retry = successful_verification(
        handle.id,
        location.id,
        worker_id,
        &location.value,
        "retry",
        2,
    );
    retry.workflow_ticket_id = Some(TicketId(1));
    retry.workflow_lease_id = Some(LeaseId(2));
    let mut retry_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    repo.record_verification_in_tx(&mut retry_tx, retry)
        .await
        .unwrap();
    retry_tx.commit().await.unwrap();

    assert_eq!(repo.list_verifications(handle.id).await.unwrap().len(), 2);
}

async fn seed_ticket_and_leases(pool: &sqlx::SqlitePool, worker_id: WorkerId) {
    sqlx::query(
        "INSERT INTO tickets \
         (id, kind, state, priority, payload, attempt, max_attempts, \
          next_eligible_at, created_at, state_changed_at) \
         VALUES (1, 'verify', 'succeeded', 0, '{}', 1, 3, \
          '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
    )
    .execute(pool)
    .await
    .unwrap();
    for id in [1_i64, 2] {
        sqlx::query(
            "INSERT INTO leases \
             (id, ticket_id, worker_id, state, acquired_at, expires_at, \
              last_heartbeat_at, ttl_seconds, release_reason, released_at) \
             VALUES (?, 1, ?, 'released', '1970-01-01T00:00:00Z', \
             '1970-01-01T00:00:01Z', '1970-01-01T00:00:00Z', 1, \
             'test', '1970-01-01T00:00:01Z')",
        )
        .bind(id)
        .bind(i64::try_from(worker_id.0).unwrap())
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn verification_location_must_belong_to_same_handle() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let other_handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let other_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: other_handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/other.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let err = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                other_location.id,
                worker_id,
                &other_location.value,
                "mismatch",
                30,
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, voom_core::VoomError::Conflict(_)));

    let latest = repo
        .latest_successful_verification_for_live_staging_in_tx(&mut tx, handle.id)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert!(
        latest.is_none(),
        "a verification cannot borrow another handle's live staging location"
    );
}

#[tokio::test]
async fn verification_path_must_match_location_value() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/live.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let err = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                location.id,
                worker_id,
                "/staging/other.mkv",
                "wrong-path",
                31,
            ),
        )
        .await
        .unwrap_err();
    tx.commit().await.unwrap();

    assert!(matches!(err, voom_core::VoomError::Conflict(_)));
}
