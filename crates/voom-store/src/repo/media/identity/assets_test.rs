use super::super::identity_test_support::*;
use super::super::*;
use super::*;
use crate::test_support::{IdentityRepoTestExt as _, T0};
use serde_json::json;
use time::Duration;

#[tokio::test]
async fn create_get_retire_file_asset() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    assert!(asset.retired_at.is_none());
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let retired = repo
        .retire_file_asset_in_tx(&mut tx, asset.id, T0 + Duration::seconds(5), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(retired.retired_at.is_some());
}

#[tokio::test]
async fn create_file_version_requires_parent_for_transcode() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let err = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "deadbeef".to_owned(),
            size_bytes: 100,
            produced_by: ProducedBy::Transcode,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}

#[tokio::test]
async fn create_file_version_rejects_cross_asset_parent() {
    let (repo, _tmp) = fresh().await;
    let asset_a = repo.create_file_asset(T0).await.unwrap();
    let asset_b = repo.create_file_asset(T0).await.unwrap();
    let v_a = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset_a.id,
            content_hash: "h1".to_owned(),
            size_bytes: 10,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let err = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset_b.id,
            content_hash: "h2".to_owned(),
            size_bytes: 11,
            produced_by: ProducedBy::Transcode,
            produced_from_version_id: Some(v_a.id),
            created_at: T0,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}

#[tokio::test]
async fn create_file_version_accepts_ingest_with_null_parent() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let v = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "hash-a".to_owned(),
            size_bytes: 7,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let got = repo.get_file_version(v.id).await.unwrap().unwrap();
    assert!(got.produced_from_version_id.is_none());
}

#[tokio::test]
async fn create_file_version_accepts_staged_commit_with_parent() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let source = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "hash-source".to_owned(),
            size_bytes: 7,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();

    let committed = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "hash-staged".to_owned(),
            size_bytes: 7,
            produced_by: ProducedBy::StagedCommit,
            produced_from_version_id: Some(source.id),
            created_at: T0,
        })
        .await
        .unwrap();

    let got = repo.get_file_version(committed.id).await.unwrap().unwrap();
    assert_eq!(got.produced_by, ProducedBy::StagedCommit);
    assert_eq!(got.produced_from_version_id, Some(source.id));
}

#[tokio::test]
async fn create_file_version_requires_parent_for_staged_commit() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let err = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "hash-staged".to_owned(),
            size_bytes: 7,
            produced_by: ProducedBy::StagedCommit,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}

#[tokio::test]
async fn create_file_version_in_tx_rejects_null_parent_staged_commit() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();

    let err = repo
        .create_file_version_in_tx(
            &mut tx,
            NewFileVersion {
                file_asset_id: asset.id,
                content_hash: "hash-staged-in-tx".to_owned(),
                size_bytes: 7,
                produced_by: ProducedBy::StagedCommit,
                produced_from_version_id: None,
                created_at: T0,
            },
        )
        .await
        .unwrap_err();
    tx.commit().await.unwrap();

    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}

async fn create_active_file_version(
    repo: &SqliteIdentityRepo,
    asset_id: FileAssetId,
    hash: &str,
    parent_id: Option<FileVersionId>,
) -> FileVersion {
    repo.create_file_version(NewFileVersion {
        file_asset_id: asset_id,
        content_hash: hash.to_owned(),
        size_bytes: 1,
        produced_by: if parent_id.is_some() {
            ProducedBy::Transcode
        } else {
            ProducedBy::Ingest
        },
        produced_from_version_id: parent_id,
        created_at: T0,
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn active_file_version_guard_accepts_exact_live_tip() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = create_active_file_version(&repo, asset.id, "current", None).await;
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();

    repo.require_active_file_versions_in_tx(&mut tx, &[(asset.id, version.id)])
        .await
        .unwrap();
}

#[tokio::test]
async fn active_file_version_guard_rejects_newer_snapshotted_tip() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let planned = create_active_file_version(&repo, asset.id, "planned", None).await;
    let current = create_active_file_version(&repo, asset.id, "current", Some(planned.id)).await;
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.record_media_snapshot_in_tx(
        &mut tx,
        NewMediaSnapshot {
            file_version_id: current.id,
            probed_by: None,
            probed_at: T0,
            payload: json!({"streams": []}),
        },
    )
    .await
    .unwrap();

    let err = repo
        .require_active_file_versions_in_tx(&mut tx, &[(asset.id, planned.id)])
        .await
        .unwrap_err();

    assert!(
        matches!(err, VoomError::StaleIdentityEvidence(ref message)
            if message.contains(&asset.id.to_string())
                && message.contains(&planned.id.to_string())
                && message.contains(&current.id.to_string())
                && message.contains("replan")),
        "got: {err:?}"
    );
}

#[tokio::test]
async fn active_file_version_guard_rejects_newer_unprobed_tip() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let planned = create_active_file_version(&repo, asset.id, "planned", None).await;
    let current = create_active_file_version(&repo, asset.id, "unprobed", Some(planned.id)).await;
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();

    let err = repo
        .require_active_file_versions_in_tx(&mut tx, &[(asset.id, planned.id)])
        .await
        .unwrap_err();

    assert!(
        matches!(err, VoomError::StaleIdentityEvidence(ref message)
            if message.contains(&current.id.to_string())),
        "got: {err:?}"
    );
}

#[tokio::test]
async fn active_file_version_guard_rejects_asset_without_live_version() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let planned = create_active_file_version(&repo, asset.id, "retired", None).await;
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.retire_file_version_in_tx(
        &mut tx,
        planned.id,
        T0 + Duration::seconds(1),
        planned.epoch,
    )
    .await
    .unwrap();

    let err = repo
        .require_active_file_versions_in_tx(&mut tx, &[(asset.id, planned.id)])
        .await
        .unwrap_err();

    assert!(
        matches!(err, VoomError::StaleIdentityEvidence(ref message)
            if message.contains("no live file version")),
        "got: {err:?}"
    );
}

async fn fresh_with_one_live_version() -> (
    SqliteIdentityRepo,
    FileVersion,
    voom_test_support::TempDatabase,
) {
    let (repo, tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "cafef00d".to_owned(),
            size_bytes: 2048,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    (repo, version, tmp)
}

#[tokio::test]
async fn retire_file_version_happy_path_sets_retired_at_and_bumps_epoch() {
    let (repo, version, _tmp) = fresh_with_one_live_version().await;
    assert!(version.retired_at.is_none());
    assert_eq!(version.epoch, 0);

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let retired = repo
        .retire_file_version_in_tx(&mut tx, version.id, T0 + Duration::seconds(3), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert!(retired.retired_at.is_some());
    assert_eq!(retired.epoch, 1);
}

#[tokio::test]
async fn retire_file_version_already_terminal_is_conflict() {
    let (repo, version, _tmp) = fresh_with_one_live_version().await;

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.retire_file_version_in_tx(&mut tx, version.id, T0 + Duration::seconds(1), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let err = repo
        .retire_file_version_in_tx(&mut tx, version.id, T0 + Duration::seconds(2), 1)
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}

#[tokio::test]
async fn retire_file_version_stale_epoch_on_live_row_is_conflict() {
    // Same Phase C trip-wire as the file_locations counterpart.
    let (repo, version, _tmp) = fresh_with_one_live_version().await;
    assert_eq!(version.epoch, 0);

    sqlx::query("UPDATE file_versions SET epoch = epoch + 1 WHERE id = ?")
        .bind(i64::try_from(version.id.0).unwrap())
        .execute(&repo.pool)
        .await
        .unwrap();

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let err = repo
        .retire_file_version_in_tx(&mut tx, version.id, T0 + Duration::seconds(1), 0)
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");

    let still = repo.get_file_version(version.id).await.unwrap().unwrap();
    assert!(still.retired_at.is_none());
    assert_eq!(still.epoch, 1);
}

#[tokio::test]
async fn list_live_file_versions_returns_only_non_retired_in_id_order() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let mut ids = Vec::new();
    for i in 0..3u8 {
        let version = repo
            .create_file_version(NewFileVersion {
                file_asset_id: asset.id,
                content_hash: format!("hash-{i}"),
                size_bytes: 100 + u64::from(i),
                produced_by: ProducedBy::Ingest,
                produced_from_version_id: None,
                created_at: T0,
            })
            .await
            .unwrap();
        ids.push(version.id);
    }

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.retire_file_version_in_tx(&mut tx, ids[1], T0 + Duration::seconds(1), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let live = repo.list_live_file_versions().await.unwrap();
    let live_ids: Vec<_> = live.iter().map(|v| v.id).collect();
    assert_eq!(live_ids, vec![ids[0], ids[2]]);
    assert!(live.iter().all(|v| v.retired_at.is_none()));
}

#[tokio::test]
async fn list_live_file_versions_empty_on_clean_db() {
    let (repo, _tmp) = fresh().await;
    assert!(repo.list_live_file_versions().await.unwrap().is_empty());
}
