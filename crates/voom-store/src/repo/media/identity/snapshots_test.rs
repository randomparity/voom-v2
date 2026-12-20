use super::super::identity_test_support::*;
use super::super::*;
use super::*;
use crate::test_support::{IdentityRepoTestExt as _, T0};
use serde_json::json;

async fn media_snapshot(
    repo: &SqliteIdentityRepo,
    content_hash: &str,
) -> (FileVersionId, MediaSnapshotId) {
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: content_hash.to_owned(),
            size_bytes: 1,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let snapshot = repo
        .record_media_snapshot_in_tx(
            &mut tx,
            NewMediaSnapshot {
                file_version_id: version.id,
                probed_by: None,
                probed_at: T0,
                payload: json!({"streams": []}),
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (version.id, snapshot.id)
}

#[test]
fn get_media_snapshot_file_versions_in_tx_uses_one_json_bind() {
    assert!(MEDIA_SNAPSHOT_FILE_VERSION_QUERY_SQL.contains("json_each(?)"));
    assert_eq!(
        MEDIA_SNAPSHOT_FILE_VERSION_QUERY_SQL
            .chars()
            .filter(|character| *character == '?')
            .count(),
        1
    );
}

#[test]
fn get_media_snapshot_file_versions_in_tx_prepares_sorted_unique_ids() {
    let query = MediaSnapshotFileVersionQuery::new([
        MediaSnapshotId(3),
        MediaSnapshotId(1),
        MediaSnapshotId(3),
    ])
    .unwrap();

    assert_eq!(query.encoded_ids.as_deref(), Some("[1,3]"));
}

#[tokio::test]
async fn get_media_snapshot_file_versions_in_tx_empty_query_executes_no_sql() {
    let (repo, _tmp) = fresh().await;
    let query = MediaSnapshotFileVersionQuery::new([]).unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE media_snapshots RENAME TO unavailable_media_snapshots")
        .execute(&mut **tx)
        .await
        .unwrap();

    let rows = repo
        .get_media_snapshot_file_versions_in_tx(&mut tx, &query)
        .await
        .unwrap();

    assert!(rows.is_empty());
}

#[tokio::test]
async fn get_media_snapshot_file_versions_in_tx_nonempty_query_executes_sql() {
    let (repo, _tmp) = fresh().await;
    let query = MediaSnapshotFileVersionQuery::new([MediaSnapshotId(1)]).unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE media_snapshots RENAME TO unavailable_media_snapshots")
        .execute(&mut **tx)
        .await
        .unwrap();

    let err = repo
        .get_media_snapshot_file_versions_in_tx(&mut tx, &query)
        .await
        .unwrap_err();

    assert_eq!(err.code(), "DB_UNREACHABLE");
    assert!(err.to_string().contains("media snapshot provenance lookup"));
}

#[tokio::test]
async fn get_media_snapshot_file_versions_in_tx_deduplicates_and_orders_rows() {
    let (repo, _tmp) = fresh().await;
    let (first_version_id, first_snapshot_id) = media_snapshot(&repo, "first-query").await;
    let (second_version_id, second_snapshot_id) = media_snapshot(&repo, "second-query").await;
    let query = MediaSnapshotFileVersionQuery::new([
        second_snapshot_id,
        MediaSnapshotId(999_999),
        first_snapshot_id,
        second_snapshot_id,
    ])
    .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();

    let rows = repo
        .get_media_snapshot_file_versions_in_tx(&mut tx, &query)
        .await
        .unwrap();

    assert_eq!(
        rows,
        [
            (first_snapshot_id, first_version_id),
            (second_snapshot_id, second_version_id),
        ]
    );
}

#[tokio::test]
async fn get_media_snapshot_file_versions_in_tx_accepts_more_than_one_thousand_ids() {
    let (repo, _tmp) = fresh().await;
    let snapshot_ids: Vec<MediaSnapshotId> = (1..=1_001).map(MediaSnapshotId).collect();
    let query = MediaSnapshotFileVersionQuery::new(snapshot_ids).unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();

    let rows = repo
        .get_media_snapshot_file_versions_in_tx(&mut tx, &query)
        .await
        .unwrap();

    assert!(rows.is_empty());
}

#[tokio::test]
async fn record_and_list_media_snapshot() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let v = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "h".to_owned(),
            size_bytes: 1,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let snap = repo
        .record_media_snapshot_in_tx(
            &mut tx,
            NewMediaSnapshot {
                file_version_id: v.id,
                probed_by: None,
                probed_at: T0,
                payload: json!({"streams": []}),
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let list = repo.list_media_snapshots_by_version(v.id).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, snap.id);
}

#[tokio::test]
async fn active_version_snapshot_pair_selects_newest_rows() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let first = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "first".to_owned(),
            size_bytes: 1,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let active = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "active".to_owned(),
            size_bytes: 2,
            produced_by: ProducedBy::Transcode,
            produced_from_version_id: Some(first.id),
            created_at: T0,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.record_media_snapshot_in_tx(
        &mut tx,
        NewMediaSnapshot {
            file_version_id: first.id,
            probed_by: None,
            probed_at: T0,
            payload: json!({"marker": "old-version"}),
        },
    )
    .await
    .unwrap();
    repo.record_media_snapshot_in_tx(
        &mut tx,
        NewMediaSnapshot {
            file_version_id: active.id,
            probed_by: None,
            probed_at: T0,
            payload: json!({"marker": "old-snapshot"}),
        },
    )
    .await
    .unwrap();
    let latest = repo
        .record_media_snapshot_in_tx(
            &mut tx,
            NewMediaSnapshot {
                file_version_id: active.id,
                probed_by: None,
                probed_at: T0,
                payload: json!({"marker": "latest-snapshot", "streams": null}),
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let (version, snapshot) = repo
        .get_active_version_with_snapshot(asset.id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(version.id, active.id);
    assert_eq!(snapshot.id, latest.id);
    assert_eq!(snapshot.payload["marker"], "latest-snapshot");
    assert!(snapshot.payload["streams"].is_null());
}

#[tokio::test]
async fn active_version_snapshot_pair_does_not_fall_back_to_older_version() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let first = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "first".to_owned(),
            size_bytes: 1,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.record_media_snapshot_in_tx(
        &mut tx,
        NewMediaSnapshot {
            file_version_id: first.id,
            probed_by: None,
            probed_at: T0,
            payload: json!({"marker": "old-version"}),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    repo.create_file_version(NewFileVersion {
        file_asset_id: asset.id,
        content_hash: "active-without-snapshot".to_owned(),
        size_bytes: 2,
        produced_by: ProducedBy::Transcode,
        produced_from_version_id: Some(first.id),
        created_at: T0,
    })
    .await
    .unwrap();

    let pair = repo
        .get_active_version_with_snapshot(asset.id)
        .await
        .unwrap();

    assert!(pair.is_none());
}

#[tokio::test]
async fn shared_snapshot_decoder_preserves_values() {
    let (repo, _tmp) = fresh().await;
    for profile in [SnapshotDecode::Identity, SnapshotDecode::ScanCandidates] {
        for worker in [None, Some(i64::MAX)] {
            for payload in ["null", "[1,true]", r#"{"streams":[]}"#] {
                let row = sqlx::query(
                    "SELECT ? AS id, ? AS file_version_id, ? AS probed_by, \
                     '1970-01-01T00:00:00Z' AS probed_at, ? AS payload",
                )
                .bind(i64::MAX)
                .bind(0_i64)
                .bind(worker)
                .bind(payload)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
                let snapshot = row_to_media_snapshot(&row, profile).unwrap();
                assert_eq!(snapshot.id.0, u64::try_from(i64::MAX).unwrap());
                assert_eq!(snapshot.file_version_id, FileVersionId(0));
                assert_eq!(
                    snapshot.probed_by,
                    worker.map(|v| WorkerId(v.try_into().unwrap()))
                );
                assert_eq!(snapshot.probed_at, T0);
                assert_eq!(
                    snapshot.payload,
                    serde_json::from_str::<JsonValue>(payload).unwrap()
                );
            }
        }
    }
}

#[tokio::test]
async fn shared_snapshot_decoder_preserves_corruption_precedence_and_context() {
    let (repo, _tmp) = fresh().await;
    let timestamp = "1970-01-01T00:00:00Z";
    for profile in [SnapshotDecode::Identity, SnapshotDecode::ScanCandidates] {
        for (id, version, worker, at, payload, first) in [
            (-1, 2, None, timestamp, "null", "id"),
            (1, -2, None, timestamp, "null", "file_version_id"),
            (1, 2, Some(-3), timestamp, "null", "v"),
            (1, 2, None, "bad-time", "null", "time"),
            (1, 2, None, timestamp, "{", "json"),
            (-1, -2, Some(-3), "bad-time", "null", "id"),
            (1, -2, Some(-3), "bad-time", "null", "file_version_id"),
            (1, 2, Some(-3), "bad-time", "null", "v"),
            (-1, -2, Some(-3), "bad-time", "{", "combined"),
            (1, 2, None, "bad-time", "{", "time-json"),
        ] {
            let row = sqlx::query(
                "SELECT ? AS id, ? AS file_version_id, ? AS probed_by, \
                 ? AS probed_at, ? AS payload",
            )
            .bind(i64::from(id))
            .bind(i64::from(version))
            .bind(worker.map(i64::from))
            .bind(at)
            .bind(payload)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
            let error = row_to_media_snapshot(&row, profile).unwrap_err();
            assert_eq!(error.code(), "DB_UNREACHABLE");
            let expected = match (profile, first) {
                (SnapshotDecode::Identity, "combined" | "time-json") | (_, "json") => {
                    "parse media_snapshots.payload".to_owned()
                }
                (_, "time" | "time-json") => "parse iso8601".to_owned(),
                (SnapshotDecode::Identity, field) => {
                    format!("voom_store::repo::media::identity::snapshots: {field}: u64 conv")
                }
                (SnapshotDecode::ScanCandidates, _) => {
                    "voom_store::repo::policy::scan_candidates: media_snapshots: u64 conv"
                        .to_owned()
                }
            };
            assert!(
                error.to_string().contains(&expected),
                "{profile:?}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn shared_snapshot_decoder_extracts_all_columns_before_conversion() {
    let (repo, _tmp) = fresh().await;
    for profile in [SnapshotDecode::Identity, SnapshotDecode::ScanCandidates] {
        let row = sqlx::query(
            "SELECT -1 AS id, 2 AS file_version_id, NULL AS probed_by, \
             'bad-time' AS probed_at, X'FF' AS payload",
        )
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let error = row_to_media_snapshot(&row, profile).unwrap_err();
        assert!(error.to_string().contains("media_snapshots row decode"));
        assert!(!error.to_string().contains("parse media_snapshots.payload"));
        assert_eq!(error.code(), "DB_UNREACHABLE");
    }
}
