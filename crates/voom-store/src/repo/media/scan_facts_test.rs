use super::super::identity::{DiscoveredFile, IngestOutcome, SqliteIdentityRepo};
use super::super::original_swaps::{
    NewOriginalSwap, OriginalSwap, OriginalSwapState, SqliteOriginalSwapRepo,
};
use super::*;
use crate::test_support::{T0, fresh_initialized_pool_at};
use sqlx::SqlitePool;
use voom_core::{FileVersionId, TicketId};

async fn fresh() -> (
    SqliteIdentityRepo,
    SqlitePool,
    voom_test_support::TempDatabase,
) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = fresh_initialized_pool_at(tmp.path()).await.unwrap();
    (SqliteIdentityRepo::new(pool.clone().into()), pool, tmp)
}

/// Ingest a fresh local file and return its (version, location) ids.
async fn ingest(
    repo: &SqliteIdentityRepo,
    pool: &SqlitePool,
    path: &str,
    content_hash: &str,
    size_bytes: u64,
) -> (FileVersionId, FileLocationId) {
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    let outcome = repo
        .record_discovered_file_in_tx(
            &mut tx,
            DiscoveredFile {
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(path),
                content_hash: content_hash.to_owned(),
                size_bytes,
                observed_at: T0,
                proof: None,
            },
            None,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let IngestOutcome::NewFileAsset {
        file_version_id,
        file_location_id,
        ..
    } = outcome
    else {
        panic!("expected NewFileAsset");
    };
    (file_version_id, file_location_id)
}

#[tokio::test]
async fn record_and_find_hardlink_by_dev_ino() {
    let (repo, pool, _tmp) = fresh().await;
    let (version_id, location_id) = ingest(&repo, &pool, "/srv/a.mkv", "hash-1", 1024).await;

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    record_scan_fact_in_tx(&mut tx, location_id, 42, 7, 2, T0)
        .await
        .unwrap();
    // A different path with the same (dev, ino) is a hardlink to the recorded
    // location.
    let found = find_linked_location_in_tx(
        &mut tx,
        42,
        7,
        crate::test_support::TEST_STORAGE_ROOT_ID,
        &crate::test_support::test_relative_locator("/srv/b.mkv"),
        ("hash-1", 1024),
    )
    .await
    .unwrap()
    .expect("a different path with the same dev/ino resolves to the recorded location");
    // The same path re-scanned is not a hardlink — it is excluded.
    assert!(
        find_linked_location_in_tx(
            &mut tx,
            42,
            7,
            crate::test_support::TEST_STORAGE_ROOT_ID,
            &crate::test_support::test_relative_locator("/srv/a.mkv"),
            ("hash-1", 1024),
        )
        .await
        .unwrap()
        .is_none()
    );
    tx.commit().await.unwrap();

    assert_eq!(found.file_location_id, location_id);
    assert_eq!(found.file_version_id, version_id);
}

#[tokio::test]
async fn no_match_for_unknown_dev_ino_or_copy_on_different_inode() {
    let (repo, pool, _tmp) = fresh().await;
    let (_v, location_id) = ingest(&repo, &pool, "/srv/a.mkv", "hash-1", 1024).await;

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    record_scan_fact_in_tx(&mut tx, location_id, 42, 7, 1, T0)
        .await
        .unwrap();
    // A byte-identical copy has the same hash but a different inode: no match.
    assert!(
        find_linked_location_in_tx(
            &mut tx,
            42,
            8,
            crate::test_support::TEST_STORAGE_ROOT_ID,
            &crate::test_support::test_relative_locator("/srv/copy.mkv"),
            ("hash-1", 1024),
        )
        .await
        .unwrap()
        .is_none()
    );
    // A different device with the same inode number is also not a hardlink.
    assert!(
        find_linked_location_in_tx(
            &mut tx,
            99,
            7,
            crate::test_support::TEST_STORAGE_ROOT_ID,
            &crate::test_support::test_relative_locator("/srv/other.mkv"),
            ("hash-1", 1024),
        )
        .await
        .unwrap()
        .is_none()
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn attach_hardlink_adds_second_live_location_to_same_version() {
    let (repo, pool, _tmp) = fresh().await;
    let (version_id, first_location) = ingest(&repo, &pool, "/srv/a.mkv", "hash-1", 1024).await;

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    record_scan_fact_in_tx(&mut tx, first_location, 42, 7, 2, T0)
        .await
        .unwrap();
    // A second path with the same (dev, ino) attaches to the existing version.
    let second_location = repo
        .attach_local_hardlink_location_in_tx(
            &mut tx,
            version_id,
            crate::test_support::TEST_STORAGE_ROOT_ID,
            &crate::test_support::test_relative_locator("/srv/b.mkv"),
            T0,
        )
        .await
        .unwrap();
    record_scan_fact_in_tx(&mut tx, second_location, 42, 7, 2, T0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_ne!(second_location, first_location);
    // Both locations are live on the one version.
    let locations = repo
        .list_live_file_locations_by_version(version_id)
        .await
        .unwrap();
    assert_eq!(locations.len(), 2);
    // The lookup returns the earliest live location for the shared inode.
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let found = find_linked_location_in_tx(
        &mut tx,
        42,
        7,
        crate::test_support::TEST_STORAGE_ROOT_ID,
        &crate::test_support::test_relative_locator("/srv/c.mkv"),
        ("hash-1", 1024),
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(found.file_location_id, first_location);
}

/// The version that a file with inode 7 and the bytes "hash-1" belongs to when it is seen at a new
/// path.
async fn linked_version(pool: &SqlitePool) -> Option<FileVersionId> {
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    find_linked_location_in_tx(
        &mut tx,
        42,
        7,
        crate::test_support::TEST_STORAGE_ROOT_ID,
        &crate::test_support::test_relative_locator("/srv/moved.mkv"),
        ("hash-1", 1024),
    )
    .await
    .unwrap()
    .map(|found| found.file_version_id)
}

/// A file with inode 7 and the bytes "hash-1", with other bytes at its path now.
async fn replaced_file(
    repo: &SqliteIdentityRepo,
    pool: &SqlitePool,
    path: &str,
) -> (FileVersionId, FileLocationId) {
    let (version, location) = ingest(repo, pool, path, "hash-1", 1024).await;
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    record_scan_fact_in_tx(&mut tx, location, 42, 7, 1, T0)
        .await
        .unwrap();
    repo.retire_file_location_in_tx(&mut tx, location, T0, 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (version, location)
}

#[tokio::test]
async fn a_replaced_file_is_found_by_its_inode_but_a_live_record_comes_first() {
    let (repo, pool, _tmp) = fresh().await;
    let (replaced, _) = replaced_file(&repo, &pool, "/srv/a.mkv").await;
    assert_eq!(linked_version(&pool).await, Some(replaced));

    let (live, location) = ingest(&repo, &pool, "/srv/b.mkv", "hash-1", 1024).await;
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    record_scan_fact_in_tx(&mut tx, location, 42, 7, 1, T0)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(linked_version(&pool).await, Some(live));
}

#[tokio::test]
async fn of_two_replaced_files_the_last_one_is_found_by_its_inode() {
    let (repo, pool, _tmp) = fresh().await;
    let (last, location) = replaced_file(&repo, &pool, "/srv/a.mkv").await;
    let (earlier, _) = replaced_file(&repo, &pool, "/srv/b.mkv").await;
    // Retired at the same time, so the newer record is the last one.
    assert_eq!(linked_version(&pool).await, Some(earlier));

    set_retired(&pool, location, "2030-01-01T00:00:00Z", false).await;

    assert_eq!(linked_version(&pool).await, Some(last));
}

async fn set_retired(pool: &SqlitePool, location: FileLocationId, at: &str, by_scan: bool) {
    let mut conn = pool.acquire().await.unwrap();
    // Only the mark of the scan matters here, not the scan.
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE file_locations SET retired_at = ?, retired_by_scan_session_id = ? WHERE id = ?",
    )
    .bind(at)
    .bind(by_scan.then_some(1))
    .bind(i64::try_from(location.0).unwrap())
    .execute(&mut *conn)
    .await
    .unwrap();
}

/// The file was at `/srv/a.mkv` and got the name `/srv/b.mkv`, or had both names.
#[tokio::test]
async fn a_file_that_a_completed_scan_found_gone_is_not_found_by_its_inode() {
    let (repo, pool, _tmp) = fresh().await;
    let (version, first) = replaced_file(&repo, &pool, "/srv/a.mkv").await;
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let second = repo
        .attach_local_hardlink_location_in_tx(
            &mut tx,
            version,
            crate::test_support::TEST_STORAGE_ROOT_ID,
            &crate::test_support::test_relative_locator("/srv/b.mkv"),
            T0,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (early, late) = ("2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z");
    for ((first_at, first_gone), (second_at, second_gone), found) in [
        ((early, false), (late, true), None),
        ((late, true), (early, false), None),
        ((late, false), (early, true), Some(version)),
    ] {
        set_retired(&pool, first, first_at, first_gone).await;
        set_retired(&pool, second, second_at, second_gone).await;
        assert_eq!(
            linked_version(&pool).await,
            found,
            "{first_gone} {second_gone}"
        );
    }
}

#[tokio::test]
async fn an_original_that_was_replaced_is_not_found_by_its_inode_until_it_is_back() {
    let (repo, pool, _tmp) = fresh().await;
    let (version, _) = replaced_file(&repo, &pool, "/srv/a.mkv").await;
    let asset: i64 = sqlx::query_scalar("SELECT file_asset_id FROM file_versions WHERE id = ?")
        .bind(i64::try_from(version.0).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    let swaps = SqliteOriginalSwapRepo::new(pool.clone().into());
    let root = crate::test_support::TEST_STORAGE_ROOT_ID;
    let locator = |path| crate::test_support::test_relative_locator(path);
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let mut swap = swaps
        .insert_in_tx(
            &mut tx,
            &NewOriginalSwap {
                file_asset_id: FileAssetId(asset.try_into().unwrap()),
                original_version_id: version,
                converted_version_id: FileVersionId(version.0 + 1),
                check_ticket_id: TicketId(1),
                storage_root_id: root,
                original_locator: locator("/srv/a.mkv"),
                converted_root_id: root,
                converted_locator: locator("/srv/a.new.mkv"),
                title_locator: locator("/srv/a.mkv"),
            },
            T0,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    for (state, undone_at, found) in [
        (OriginalSwapState::Replacing, None, None),
        (OriginalSwapState::Held, None, None),
        (OriginalSwapState::Undoing, None, None),
        (OriginalSwapState::Deleting, None, None),
        (OriginalSwapState::Deleted, None, None),
        (OriginalSwapState::Refused, None, Some(version)),
        (OriginalSwapState::Undone, Some(T0), Some(version)),
        (OriginalSwapState::Deleted, Some(T0), Some(version)),
    ] {
        swap = OriginalSwap {
            state,
            held_at: Some(T0),
            undone_at,
            ..swap
        };
        let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
        swaps.update_in_tx(&mut tx, &swap).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            linked_version(&pool).await,
            found,
            "{state:?} {undone_at:?}"
        );
    }
}
