use super::*;
use crate::repo::media::artifacts::{ArtifactLocationKind, NewArtifactLocation};

use crate::repo::media::artifacts::tests::{
    create_staged_handle, failed_verification, pool, sample_new_handle, source_asset_id,
    source_version_and_location, successful_verification, verification_worker,
};
use crate::repo::media::identity::{
    NewFileLocation, NewFileVersion, ProducedBy, SqliteIdentityRepo,
};
use crate::test_support::ArtifactRepoTestExt as _;
use serde_json::json;
use time::OffsetDateTime;
use voom_core::{ErrorCode, FailureClass, FileLocationId, FileVersionId};

async fn pending_record_fixture(
    pool: &sqlx::SqlitePool,
    repo: &SqliteArtifactRepo,
) -> ArtifactCommitRecord {
    let worker_id = verification_worker(pool).await;
    let (source_version_id, _) = source_version_and_location(pool).await;
    let handle = create_staged_handle(repo, source_version_id).await;
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/report.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                location.id,
                worker_id,
                &location.value,
                "report",
                1,
            ),
        )
        .await
        .unwrap();
    let pending = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/report.mkv",
            ),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    pending
}

#[tokio::test]
async fn get_commit_record_rejects_unknown_persisted_error_code() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let pending = pending_record_fixture(&pool, &repo).await;
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    repo.mark_commit_failed_in_tx(
        &mut tx,
        pending.id,
        commit_failure(ErrorCode::CommitFailure, "failed", 2),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE artifact_commit_records SET error_code = 'FUTURE_ERROR' WHERE id = ?")
        .bind(i64::try_from(pending.id.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let error = repo.get_commit_record(pending.id).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(
        error
            .to_string()
            .contains("artifact_commit_records.error_code")
    );
}

#[tokio::test]
async fn pending_commit_report_update_participates_in_caller_transaction() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let pending = pending_record_fixture(&pool, &repo).await;
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    repo.update_pending_commit_report_in_tx(&mut tx, pending.id, &json!({"phase": "changed"}))
        .await
        .unwrap();
    tx.rollback().await.unwrap();

    let reloaded = repo.get_commit_record(pending.id).await.unwrap().unwrap();
    assert_eq!(reloaded.report, pending.report);

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    repo.update_pending_commit_report_in_tx(&mut tx, pending.id, &json!({"phase": "saved"}))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let reloaded = repo.get_commit_record(pending.id).await.unwrap().unwrap();
    assert_eq!(reloaded.report, json!({"phase": "saved"}));
}

#[tokio::test]
async fn commit_records_move_through_terminal_states() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let source_asset_id = identity
        .get_file_version(source_version_id)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let failed_handle = create_staged_handle(&repo, source_version_id).await;
    let recovery_handle = create_staged_handle(&repo, source_version_id).await;
    let staging_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/out.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let failed_staging_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: failed_handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/failed.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let recovery_staging_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: recovery_handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/recovery.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                staging_location.id,
                worker_id,
                &staging_location.value,
                "ok",
                1,
            ),
        )
        .await
        .unwrap();
    let failed_verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                failed_handle.id,
                failed_staging_location.id,
                worker_id,
                &failed_staging_location.value,
                "failed-ok",
                2,
            ),
        )
        .await
        .unwrap();
    let recovery_verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                recovery_handle.id,
                recovery_staging_location.id,
                worker_id,
                &recovery_staging_location.value,
                "recovery-ok",
                3,
            ),
        )
        .await
        .unwrap();
    let committed_version = identity
        .create_file_version_in_tx(
            &mut tx,
            NewFileVersion {
                file_asset_id: source_asset_id,
                content_hash: "committed-hash".to_owned(),
                size_bytes: 1024,
                produced_by: ProducedBy::StagedCommit,
                produced_from_version_id: Some(source_version_id),
                created_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(2),
            },
        )
        .await
        .unwrap();
    let committed_location = identity
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: committed_version.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/committed.mkv",
                ),
                proof: None,
                observed_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(3),
            },
        )
        .await
        .unwrap();

    let committed = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/committed.mkv",
            ),
        )
        .await
        .unwrap();
    let committed = repo
        .mark_commit_committed_in_tx(
            &mut tx,
            committed.id,
            committed_version.id,
            committed_location.id,
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(4),
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(5),
        )
        .await
        .unwrap();

    let failed = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                failed_handle.id,
                source_version_id,
                failed_verification.id,
                "/media/retry.mkv",
            ),
        )
        .await
        .unwrap();
    let failed = repo
        .mark_commit_failed_in_tx(
            &mut tx,
            failed.id,
            commit_failure(ErrorCode::CommitFailure, "rename failed", 6),
        )
        .await
        .unwrap();

    let recovery_required = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                recovery_handle.id,
                source_version_id,
                recovery_verification.id,
                "/media/recovery.mkv",
            ),
        )
        .await
        .unwrap();
    let recovery_required = repo
        .mark_commit_recovery_required_in_tx(
            &mut tx,
            recovery_required.id,
            commit_failure(ErrorCode::CommitFailure, "promotion uncertain", 7),
            "operator must inspect target".to_owned(),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(committed.state, ArtifactCommitState::Committed);
    assert_eq!(committed.result_file_version_id, Some(committed_version.id));
    assert_eq!(
        committed.result_file_location_id,
        Some(committed_location.id)
    );
    assert_eq!(failed.state, ArtifactCommitState::Failed);
    assert_eq!(failed.error_code, Some(ErrorCode::CommitFailure));
    assert_eq!(
        recovery_required.state,
        ArtifactCommitState::RecoveryRequired
    );
    assert_eq!(
        recovery_required.recovery_reason.as_deref(),
        Some("operator must inspect target")
    );

    // The safety gate consults this: a recovery-required commit for the source
    // version is present; an unrelated version has none.
    assert!(
        repo.has_recovery_required_for_source_version(source_version_id)
            .await
            .unwrap()
    );
    assert!(
        !repo
            .has_recovery_required_for_source_version(FileVersionId(999_999))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn commit_pending_uniqueness_blocks_second_owner_but_failed_can_retry() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let other_handle = create_staged_handle(&repo, source_version_id).await;
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/out.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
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
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(handle.id, location.id, worker_id, &location.value, "ok", 1),
        )
        .await
        .unwrap();
    let other_verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                other_handle.id,
                other_location.id,
                worker_id,
                &other_location.value,
                "other",
                2,
            ),
        )
        .await
        .unwrap();

    let pending = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/out.mkv",
            ),
        )
        .await
        .unwrap();
    let same_artifact_err = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/out-2.mkv",
            ),
        )
        .await
        .unwrap_err();
    let same_target_err = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                other_handle.id,
                source_version_id,
                other_verification.id,
                "/media/out.mkv",
            ),
        )
        .await
        .unwrap_err();
    let failed = repo
        .mark_commit_failed_in_tx(
            &mut tx,
            pending.id,
            commit_failure(ErrorCode::CommitFailure, "rename failed", 3),
        )
        .await
        .unwrap();
    let retry = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/out.mkv",
            ),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert!(matches!(
        same_artifact_err,
        voom_core::VoomError::Conflict(_)
    ));
    assert!(matches!(same_target_err, voom_core::VoomError::Conflict(_)));
    assert_eq!(failed.state, ArtifactCommitState::Failed);
    assert_eq!(retry.state, ArtifactCommitState::Pending);
    let records = repo.list_commit_records(handle.id).await.unwrap();
    assert_eq!(records.len(), 2);
}

#[tokio::test]
async fn pending_commit_requires_successful_live_staging_verification_for_same_handle() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let (other_source_version_id, _other_source_location_id) =
        source_version_and_location(&pool).await;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let unlinked_handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let other_handle = create_staged_handle(&repo, source_version_id).await;
    let live_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/live.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let retired_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/retired.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    repo.retire_location(
        retired_location.id,
        OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1),
    )
    .await
    .unwrap();
    let other_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: other_handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/other.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let unlinked_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: unlinked_handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/unlinked.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let failed = repo
        .record_verification_in_tx(
            &mut tx,
            failed_verification(
                handle.id,
                live_location.id,
                worker_id,
                &live_location.value,
                ErrorCode::VerificationFailure,
                1,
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
                "live",
                5,
            ),
        )
        .await
        .unwrap();
    let older_live_success = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                live_location.id,
                worker_id,
                &live_location.value,
                "older-live",
                6,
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
                "latest-live",
                7,
            ),
        )
        .await
        .unwrap();
    let retired = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                retired_location.id,
                worker_id,
                &retired_location.value,
                "retired",
                2,
            ),
        )
        .await
        .unwrap();
    let other = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                other_handle.id,
                other_location.id,
                worker_id,
                &other_location.value,
                "other",
                3,
            ),
        )
        .await
        .unwrap();
    let unlinked = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                unlinked_handle.id,
                unlinked_location.id,
                worker_id,
                &unlinked_location.value,
                "unlinked",
                4,
            ),
        )
        .await
        .unwrap();

    for (verification_id, target) in [
        (failed.id, "/media/failed.mkv"),
        (retired.id, "/media/retired.mkv"),
        (other.id, "/media/other.mkv"),
        (older_live_success.id, "/media/stale-verification.mkv"),
    ] {
        let err = repo
            .create_pending_commit_in_tx(
                &mut tx,
                pending_commit(handle.id, source_version_id, verification_id, target),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, voom_core::VoomError::Conflict(_)));
    }
    for (artifact_handle_id, source_file_version_id, verification_id, target) in [
        (
            handle.id,
            other_source_version_id,
            live_success.id,
            "/media/source-mismatch.mkv",
        ),
        (
            unlinked_handle.id,
            source_version_id,
            unlinked.id,
            "/media/unlinked.mkv",
        ),
    ] {
        let err = repo
            .create_pending_commit_in_tx(
                &mut tx,
                pending_commit(
                    artifact_handle_id,
                    source_file_version_id,
                    verification_id,
                    target,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, voom_core::VoomError::Conflict(_)));
    }
    let _ok = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                latest_live_success.id,
                "/media/latest-ok.mkv",
            ),
        )
        .await
        .unwrap();

    tx.commit().await.unwrap();
}

#[tokio::test]
async fn pending_commit_rejects_retired_source_file_version() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/source-retired.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                location.id,
                worker_id,
                &location.value,
                "source-retired",
                1,
            ),
        )
        .await
        .unwrap();
    identity
        .retire_file_version_in_tx(
            &mut tx,
            source_version_id,
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(2),
            0,
        )
        .await
        .unwrap();

    let err = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/source-retired.mkv",
            ),
        )
        .await
        .unwrap_err();
    tx.commit().await.unwrap();

    assert!(matches!(err, voom_core::VoomError::Conflict(_)));
}

#[tokio::test]
async fn committed_record_requires_result_location_on_staged_commit_child() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let source_asset_id = identity
        .get_file_version(source_version_id)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let staging_location = repo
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
            successful_verification(
                handle.id,
                staging_location.id,
                worker_id,
                &staging_location.value,
                "ok",
                1,
            ),
        )
        .await
        .unwrap();
    let pending = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/out.mkv",
            ),
        )
        .await
        .unwrap();
    let staged_child = identity
        .create_file_version_in_tx(
            &mut tx,
            NewFileVersion {
                file_asset_id: source_asset_id,
                content_hash: "child-hash".to_owned(),
                size_bytes: 1024,
                produced_by: ProducedBy::StagedCommit,
                produced_from_version_id: Some(source_version_id),
                created_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    let wrong_child = identity
        .create_file_version_in_tx(
            &mut tx,
            NewFileVersion {
                file_asset_id: source_asset_id,
                content_hash: "wrong-child-hash".to_owned(),
                size_bytes: 1024,
                produced_by: ProducedBy::StagedCommit,
                produced_from_version_id: Some(source_version_id),
                created_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    let wrong_location = identity
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: wrong_child.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/wrong.mkv",
                ),
                proof: None,
                observed_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    let wrong_path_location = identity
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: staged_child.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/wrong-target.mkv",
                ),
                proof: None,
                observed_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    let wrong_address_location = FileLocationId(
        u64::try_from(
            sqlx::query(
                "INSERT INTO file_locations \
                 (file_version_id, address_state, legacy_kind, legacy_locator, observed_at) \
                 VALUES (?, 'unassigned_legacy', 'object_store_key', 's3://bucket/out.mkv', \
                         '1970-01-01T00:00:00Z')",
            )
            .bind(i64::try_from(staged_child.id.0).unwrap())
            .execute(&mut **tx)
            .await
            .unwrap()
            .last_insert_rowid(),
        )
        .unwrap(),
    );

    for location_id in [
        wrong_location.id,
        wrong_path_location.id,
        wrong_address_location,
    ] {
        let err = repo
            .mark_commit_committed_in_tx(
                &mut tx,
                pending.id,
                staged_child.id,
                location_id,
                OffsetDateTime::UNIX_EPOCH,
                OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, voom_core::VoomError::Conflict(_)));
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn committed_record_rejects_retired_result_file_version() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let source_asset_id = identity
        .get_file_version(source_version_id)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let staging_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/result-retired.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                staging_location.id,
                worker_id,
                &staging_location.value,
                "result-retired",
                1,
            ),
        )
        .await
        .unwrap();
    let pending = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/result-retired.mkv",
            ),
        )
        .await
        .unwrap();
    let result_version = identity
        .create_file_version_in_tx(
            &mut tx,
            NewFileVersion {
                file_asset_id: source_asset_id,
                content_hash: "result-retired-hash".to_owned(),
                size_bytes: 1024,
                produced_by: ProducedBy::StagedCommit,
                produced_from_version_id: Some(source_version_id),
                created_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    let result_location = identity
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: result_version.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/result-retired.mkv",
                ),
                proof: None,
                observed_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    identity
        .retire_file_version_in_tx(
            &mut tx,
            result_version.id,
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(2),
            0,
        )
        .await
        .unwrap();

    let err = repo
        .mark_commit_committed_in_tx(
            &mut tx,
            pending.id,
            result_version.id,
            result_location.id,
            OffsetDateTime::UNIX_EPOCH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap_err();
    tx.commit().await.unwrap();

    assert!(matches!(err, voom_core::VoomError::Conflict(_)));
}

#[tokio::test]
async fn sidecar_commit_helper_links_staged_version_to_source_and_finalizes_pending_record() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let source_asset_id = source_asset_id(&identity, source_version_id).await;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let staging_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/audio.ogg".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                staging_location.id,
                worker_id,
                &staging_location.value,
                "sidecar",
                1,
            ),
        )
        .await
        .unwrap();
    let pending = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/movie.eng.opus.ogg",
            ),
        )
        .await
        .unwrap();

    let committed = repo
        .record_verified_sidecar_commit_rows_in_tx(
            &mut tx,
            NewSidecarArtifactCommit {
                commit_record_id: pending.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/movie.eng.opus.ogg",
                ),
                target_path: "/media/movie.eng.opus.ogg".to_owned(),
                content_hash: "sidecar-hash".to_owned(),
                size_bytes: 2048,
                observed_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(2),
                finished_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(3),
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        committed.commit_record.state,
        ArtifactCommitState::Committed
    );
    assert_eq!(
        committed.commit_record.result_file_version_id,
        Some(committed.file_version_id)
    );
    assert_eq!(
        committed.commit_record.result_file_location_id,
        Some(committed.file_location_id)
    );
    assert_eq!(committed.commit_record.promotion_started_at, None);

    let sidecar_version = identity
        .get_file_version(committed.file_version_id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(sidecar_version.file_asset_id, source_asset_id);
    assert_eq!(sidecar_version.file_asset_id, committed.file_asset_id);
    assert_eq!(sidecar_version.produced_by, ProducedBy::StagedCommit);
    assert_eq!(
        sidecar_version.produced_from_version_id,
        Some(source_version_id)
    );

    let locations = identity
        .list_file_locations_by_version(committed.file_version_id)
        .await
        .unwrap();
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].id, committed.file_location_id);
    assert_eq!(
        locations[0].rooted_address().unwrap(),
        (
            crate::test_support::TEST_STORAGE_ROOT_ID,
            &crate::test_support::test_relative_locator("/media/movie.eng.opus.ogg")
        )
    );
}

#[tokio::test]
async fn sidecar_commit_helper_requires_existing_pending_lineage_record() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let staging_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/audio-no-pending.ogg".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let _verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                staging_location.id,
                worker_id,
                &staging_location.value,
                "sidecar-no-pending",
                1,
            ),
        )
        .await
        .unwrap();

    let err = repo
        .record_verified_sidecar_commit_rows_in_tx(
            &mut tx,
            NewSidecarArtifactCommit {
                commit_record_id: voom_core::ids::ArtifactCommitRecordId(404),
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/no-pending.opus.ogg",
                ),
                target_path: "/media/no-pending.opus.ogg".to_owned(),
                content_hash: "sidecar-no-pending-hash".to_owned(),
                size_bytes: 2048,
                observed_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap_err();
    tx.commit().await.unwrap();

    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}

#[tokio::test]
async fn sidecar_commit_helper_requires_target_path_from_commit_path() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker_id = verification_worker(&pool).await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let staging_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/audio-target-mismatch.ogg".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(
                handle.id,
                staging_location.id,
                worker_id,
                &staging_location.value,
                "sidecar-target-mismatch",
                1,
            ),
        )
        .await
        .unwrap();
    let pending = repo
        .create_pending_commit_in_tx(
            &mut tx,
            pending_commit(
                handle.id,
                source_version_id,
                verification.id,
                "/media/expected.opus.ogg",
            ),
        )
        .await
        .unwrap();
    let before: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM file_assets), \
                (SELECT COUNT(*) FROM file_versions), \
                (SELECT COUNT(*) FROM file_locations)",
    )
    .fetch_one(&mut **tx)
    .await
    .unwrap();

    let err = repo
        .record_verified_sidecar_commit_rows_in_tx(
            &mut tx,
            NewSidecarArtifactCommit {
                commit_record_id: pending.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/other.opus.ogg",
                ),
                target_path: "/media/other.opus.ogg".to_owned(),
                content_hash: "sidecar-target-mismatch-hash".to_owned(),
                size_bytes: 2048,
                observed_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap_err();
    tx.commit().await.unwrap();

    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
    let after: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM file_assets), \
                (SELECT COUNT(*) FROM file_versions), \
                (SELECT COUNT(*) FROM file_locations)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(after, before, "validation must precede sidecar inserts");
}

fn pending_commit(
    artifact_handle_id: voom_core::ArtifactHandleId,
    source_file_version_id: FileVersionId,
    verification_id: voom_core::ids::ArtifactVerificationId,
    target_path: &str,
) -> NewArtifactCommitRecord {
    let provider_relative_locator = crate::test_support::test_relative_locator(target_path);
    NewArtifactCommitRecord {
        artifact_handle_id,
        source_file_version_id,
        verification_id,
        target_path: target_path.to_owned(),
        temp_path: Some(format!("{target_path}.tmp")),
        report: json!({
            "target_path": target_path,
            "rooted_target": {
                "storage_root_id": crate::test_support::TEST_STORAGE_ROOT_ID.0,
                "provider_relative_locator": provider_relative_locator.as_str(),
            },
        }),
        started_at: OffsetDateTime::UNIX_EPOCH,
        placement_intent: CommitPlacementIntent::Retained,
    }
}

fn commit_failure(error_code: ErrorCode, message: &str, second: i64) -> ArtifactCommitFailure {
    ArtifactCommitFailure {
        failure_class: FailureClass::CommitFailure,
        error_code,
        message: message.to_owned(),
        finished_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(second),
    }
}

/// Commit a fresh handle's pending record through the sidecar finalize path,
/// with the given placement intent.
async fn committed_with_intent(
    pool: &sqlx::SqlitePool,
    repo: &SqliteArtifactRepo,
    worker_id: voom_core::WorkerId,
    intent: CommitPlacementIntent,
    name: &str,
) -> ArtifactCommitRecord {
    let (source_version_id, _) = source_version_and_location(pool).await;
    let handle = create_staged_handle(repo, source_version_id).await;
    let staging = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: format!("/staging/{name}"),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let target_path = format!("/media/{name}");
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut tx,
            successful_verification(handle.id, staging.id, worker_id, &staging.value, name, 1),
        )
        .await
        .unwrap();
    let mut new_record =
        pending_commit(handle.id, source_version_id, verification.id, &target_path);
    new_record.placement_intent = intent;
    let pending = repo
        .create_pending_commit_in_tx(&mut tx, new_record)
        .await
        .unwrap();
    assert_eq!(pending.placement_intent, intent);
    assert_eq!(pending.placement_state, None);
    let committed = repo
        .record_verified_sidecar_commit_rows_in_tx(
            &mut tx,
            NewSidecarArtifactCommit {
                commit_record_id: pending.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(&target_path),
                target_path,
                content_hash: format!("{name}-hash"),
                size_bytes: 2048,
                observed_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    committed.commit_record
}

#[tokio::test]
async fn placement_lifecycle_copies_intent_and_marks_placed() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let worker = verification_worker(&pool).await;

    let staged =
        committed_with_intent(&pool, &repo, worker, CommitPlacementIntent::Staged, "a.mkv").await;
    assert_eq!(staged.placement_state, Some(CommitPlacementState::Staged));
    let location = staged.result_file_location_id.unwrap();
    let found = repo
        .get_commit_record_by_result_location(location)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, staged.id);

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let placed = repo
        .mark_result_placed_in_tx(&mut tx, staged.id)
        .await
        .unwrap();
    assert_eq!(placed.placement_state, Some(CommitPlacementState::Placed));
    let again = repo
        .mark_result_placed_in_tx(&mut tx, staged.id)
        .await
        .unwrap_err();
    assert_eq!(again.error_code(), ErrorCode::Conflict);
    tx.commit().await.unwrap();

    // A deliberately retained result is never placed.
    let retained = committed_with_intent(
        &pool,
        &repo,
        worker,
        CommitPlacementIntent::Retained,
        "b.mkv",
    )
    .await;
    assert_eq!(
        retained.placement_state,
        Some(CommitPlacementState::Retained)
    );
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let err = repo
        .mark_result_placed_in_tx(&mut tx, retained.id)
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::Conflict);
    drop(tx);

    assert!(
        repo.get_commit_record_by_result_location(FileLocationId(999_999))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn placement_triggers_reject_invalid_rows() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let pending = pending_record_fixture(&pool, &repo).await;
    let worker = sqlx::query_scalar::<_, i64>("SELECT id FROM workers WHERE name = 'verifier'")
        .fetch_one(&pool)
        .await
        .map(|id| voom_core::WorkerId(u64::try_from(id).unwrap()))
        .unwrap();
    let retained = committed_with_intent(
        &pool,
        &repo,
        worker,
        CommitPlacementIntent::Retained,
        "r.mkv",
    )
    .await;
    let placed =
        committed_with_intent(&pool, &repo, worker, CommitPlacementIntent::Staged, "p.mkv").await;
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    repo.mark_result_placed_in_tx(&mut tx, placed.id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let id = |record: &ArtifactCommitRecord| i64::try_from(record.id.0).unwrap();
    let insert = |intent: Option<&str>, state: Option<&str>| {
        format!(
            "INSERT INTO artifact_commit_records (artifact_handle_id, source_file_version_id, \
             verification_id, target_path, state, report, started_at, placement_intent, \
             placement_state) SELECT artifact_handle_id, source_file_version_id, \
             verification_id, '/media/other.mkv', 'failed', report, started_at, {}, {} \
             FROM artifact_commit_records WHERE id = {}",
            intent.map_or("NULL".to_owned(), |v| format!("'{v}'")),
            state.map_or("NULL".to_owned(), |v| format!("'{v}'")),
            id(&pending),
        )
    };
    let cases = [
        ("insert without an intent", insert(None, None)),
        (
            "insert a non-committed row with a state",
            insert(Some("staged"), Some("staged")),
        ),
        (
            "commit without a state",
            format!(
                "UPDATE artifact_commit_records SET state = 'committed', \
                 result_file_version_id = 1, result_file_location_id = 1, \
                 finished_at = started_at WHERE id = {}",
                id(&pending)
            ),
        ),
        (
            "place a retained result",
            format!(
                "UPDATE artifact_commit_records SET placement_state = 'placed' WHERE id = {}",
                id(&retained)
            ),
        ),
        (
            "change the intent",
            format!(
                "UPDATE artifact_commit_records SET placement_intent = 'staged', \
                 placement_state = 'staged' WHERE id = {}",
                id(&retained)
            ),
        ),
        (
            "leave placed",
            format!(
                "UPDATE artifact_commit_records SET placement_state = 'staged' WHERE id = {}",
                id(&placed)
            ),
        ),
    ];
    for (case, statement) in cases {
        let error = sqlx::query(&statement).execute(&pool).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("placement violates its per-state rule"),
            "{case}: {error}"
        );
    }
}
