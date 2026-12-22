use voom_core::FileVersionId;
use voom_test_support::TempDatabase;

use super::SqlitePolicyInputRepo;
use crate::test_support::{
    self, TEST_FILE_LOCATION_ID, TEST_FILE_VERSION_ID, TEST_STORAGE_ROOT_ID,
    fresh_initialized_pool_at,
};

#[tokio::test]
async fn live_rooted_locations_cover_only_requested_live_versions() {
    let tmp = TempDatabase::new().unwrap();
    let pool = fresh_initialized_pool_at(tmp.path()).await.unwrap();
    test_support::seed_test_storage_root(&pool).await.unwrap();
    test_support::seed_test_rooted_location(&pool)
        .await
        .unwrap();
    let repo = SqlitePolicyInputRepo::new(pool.clone().into());

    let found = repo
        .list_live_rooted_locations_for_versions(&[TEST_FILE_VERSION_ID, FileVersionId(1)])
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].file_location_id, TEST_FILE_LOCATION_ID);
    assert_eq!(found[0].storage_root_id, TEST_STORAGE_ROOT_ID);
    assert!(
        repo.list_live_rooted_locations_for_versions(&[FileVersionId(1)])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        repo.list_live_rooted_locations_for_versions(&[])
            .await
            .unwrap()
            .is_empty()
    );

    sqlx::query("UPDATE file_locations SET retired_at = '1970-01-01T00:00:00Z' WHERE id = ?")
        .bind(i64::try_from(TEST_FILE_LOCATION_ID.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        repo.list_live_rooted_locations_for_versions(&[TEST_FILE_VERSION_ID])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn latest_media_snapshot_is_the_highest_id_per_version() {
    let tmp = TempDatabase::new().unwrap();
    let pool = fresh_initialized_pool_at(tmp.path()).await.unwrap();
    test_support::seed_test_storage_root(&pool).await.unwrap();
    test_support::seed_test_rooted_location(&pool)
        .await
        .unwrap();
    for payload in [r#"{"n":1}"#, r#"{"n":2}"#] {
        sqlx::query(
            "INSERT INTO media_snapshots (file_version_id, probed_at, payload) \
             VALUES (?, '1970-01-01T00:00:00Z', ?)",
        )
        .bind(i64::try_from(TEST_FILE_VERSION_ID.0).unwrap())
        .bind(payload)
        .execute(&pool)
        .await
        .unwrap();
    }
    let repo = SqlitePolicyInputRepo::new(pool.into());

    let latest = repo
        .latest_media_snapshots_for_versions(&[TEST_FILE_VERSION_ID, FileVersionId(1)])
        .await
        .unwrap();

    assert_eq!(latest.len(), 1);
    assert_eq!(latest[&TEST_FILE_VERSION_ID].payload["n"], 2);
    assert!(
        repo.latest_media_snapshots_for_versions(&[])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn latest_media_snapshot_retains_scan_corruption_context() {
    let tmp = TempDatabase::new().unwrap();
    let pool = fresh_initialized_pool_at(tmp.path()).await.unwrap();
    test_support::seed_test_storage_root(&pool).await.unwrap();
    test_support::seed_test_rooted_location(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) \
         VALUES (-1, ?, 'bad-time', 'null')",
    )
    .bind(i64::try_from(TEST_FILE_VERSION_ID.0).unwrap())
    .execute(&pool)
    .await
    .unwrap();
    let repo = SqlitePolicyInputRepo::new(pool.into());

    let error = repo
        .latest_media_snapshots_for_versions(&[TEST_FILE_VERSION_ID])
        .await
        .unwrap_err();

    assert_eq!(error.code(), "DB_UNREACHABLE");
    assert!(
        error.to_string().contains(
            "voom_store::repo::policy::scan_candidates: media_snapshots: u64 conv from -1"
        )
    );
}
