use super::super::identity_test_support::*;
use super::super::*;
use super::*;
use crate::StorePool;
use crate::test_support::{IdentityRepoTestExt as _, T0, with_check_constraints_disabled};
use time::Duration;
use voom_core::ScanSessionId;

#[tokio::test]
async fn file_location_decodes_null_scan_retirement_provenance() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = create_version(&repo, asset.id, "scan-provenance", None).await;
    let location = create_location(&repo, version.id, (), "/scan-provenance").await;

    assert!(location.retired_by_scan_session_id.is_none());
}

#[tokio::test]
async fn file_location_decodes_scan_retirement_provenance_as_the_exact_typed_session_id() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = create_version(&repo, asset.id, "scan-provenance-present", None).await;
    let location = create_location(&repo, version.id, (), "/scan-provenance-present").await;
    let session_id = sqlx::query(
        "INSERT INTO scan_sessions (storage_root_id, root_epoch, owner_node_id, status, \
         idle_timeout_seconds, progress_deadline_at, requested_at) VALUES \
         (9000001, 1, 9000001, 'requested', 300, '1970-01-01T00:05:00Z', \
          '1970-01-01T00:00:00Z')",
    )
    .execute(&repo.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "UPDATE file_locations SET retired_at = '1970-01-01T00:01:00Z', \
         retired_by_scan_session_id = ? WHERE id = ?",
    )
    .bind(session_id)
    .bind(i64::try_from(location.id.0).unwrap())
    .execute(&repo.pool)
    .await
    .unwrap();

    let decoded = repo.get_file_location(location.id).await.unwrap().unwrap();
    assert_eq!(
        decoded.retired_by_scan_session_id,
        Some(ScanSessionId(u64::try_from(session_id).unwrap()))
    );
}

#[tokio::test]
async fn file_location_rejects_live_scan_retirement_provenance_as_database_corruption() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = create_version(&repo, asset.id, "scan-provenance-corrupt", None).await;
    let location = create_location(&repo, version.id, (), "/scan-provenance-corrupt").await;
    let session_id = sqlx::query(
        "INSERT INTO scan_sessions (storage_root_id, root_epoch, owner_node_id, status, \
         idle_timeout_seconds, progress_deadline_at, requested_at) VALUES \
         (9000001, 1, 9000001, 'requested', 300, '1970-01-01T00:05:00Z', \
          '1970-01-01T00:00:00Z')",
    )
    .execute(&repo.pool)
    .await
    .unwrap()
    .last_insert_rowid();

    with_check_constraints_disabled(&repo.pool, |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE file_locations SET retired_by_scan_session_id = ? WHERE id = ?")
                .bind(session_id)
                .bind(i64::try_from(location.id.0).unwrap())
                .execute(connection)
                .await
        })
    })
    .await
    .unwrap();

    let error = repo.get_file_location(location.id).await.unwrap_err();
    assert!(matches!(error, VoomError::Database { .. }));
}

#[tokio::test]
async fn live_local_chain_tips_filters_scope_and_orders_locations() {
    let (repo, _tmp) = fresh().await;
    let first_asset = repo.create_file_asset(T0).await.unwrap();
    let first_version = repo
        .create_file_version(NewFileVersion {
            file_asset_id: first_asset.id,
            content_hash: "first".to_owned(),
            size_bytes: 1,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let first = create_location(&repo, first_version.id, (), "/one").await;
    let shared = create_location(&repo, first_version.id, (), "/shared").await;
    let newer = repo
        .create_file_version(NewFileVersion {
            file_asset_id: first_asset.id,
            content_hash: "newer".to_owned(),
            size_bytes: 2,
            produced_by: ProducedBy::Transcode,
            produced_from_version_id: Some(first_version.id),
            created_at: T0,
        })
        .await
        .unwrap();
    let tip = create_location(&repo, newer.id, (), "/tip").await;
    let second_asset = repo.create_file_asset(T0).await.unwrap();
    let second_version = repo
        .create_file_version(NewFileVersion {
            file_asset_id: second_asset.id,
            content_hash: "second".to_owned(),
            size_bytes: 3,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let retired = create_location(&repo, second_version.id, (), "/retired").await;
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.retire_file_location_in_tx(&mut tx, retired.id, T0, retired.epoch)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let rows = repo
        .live_local_chain_tips(&[tip.id, retired.id, first.id, shared.id])
        .await
        .unwrap();

    assert_eq!(
        rows,
        vec![LiveChainTipLocation {
            location_id: tip.id,
            file_asset_id: first_asset.id,
            storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
            provider_relative_locator: crate::test_support::test_relative_locator("/tip"),
            epoch: 0,
        }]
    );
    assert!(repo.live_local_chain_tips(&[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn live_local_chain_tips_excludes_retired_candidate_versions() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = create_version(&repo, asset.id, "retired", None).await;
    let location = create_location(&repo, version.id, (), "/retired-tip").await;
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.retire_file_version_in_tx(&mut tx, version.id, T0 + Duration::seconds(1), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let rows = repo.live_local_chain_tips(&[location.id]).await.unwrap();

    assert!(rows.is_empty());
}

#[tokio::test]
async fn live_local_chain_tips_returns_older_active_tip_when_newer_version_is_retired() {
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let older = create_version(&repo, asset.id, "older", None).await;
    let older_location = create_location(&repo, older.id, (), "/older").await;
    let newer = create_version(&repo, asset.id, "newer", Some(older.id)).await;
    let newer_location = create_location(&repo, newer.id, (), "/newer").await;
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.retire_file_version_in_tx(&mut tx, newer.id, T0 + Duration::seconds(1), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let rows = repo
        .live_local_chain_tips(&[newer_location.id, older_location.id])
        .await
        .unwrap();

    assert_eq!(
        rows,
        vec![LiveChainTipLocation {
            location_id: older_location.id,
            file_asset_id: asset.id,
            storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
            provider_relative_locator: crate::test_support::test_relative_locator("/older",),
            epoch: 0,
        }]
    );
}

#[tokio::test]
async fn live_local_chain_tips_orders_multiple_returned_locations_by_id() {
    let (repo, _tmp) = fresh().await;
    let first_asset = repo.create_file_asset(T0).await.unwrap();
    let first_version = create_version(&repo, first_asset.id, "first-ordered", None).await;
    let first = create_location(&repo, first_version.id, (), "/first-ordered").await;
    let second_asset = repo.create_file_asset(T0).await.unwrap();
    let second_version = create_version(&repo, second_asset.id, "second-ordered", None).await;
    let second = create_location(&repo, second_version.id, (), "/second-ordered").await;

    let rows = repo
        .live_local_chain_tips(&[second.id, first.id])
        .await
        .unwrap();

    assert_eq!(
        rows.iter().map(|row| row.location_id).collect::<Vec<_>>(),
        vec![first.id, second.id]
    );
}

#[tokio::test]
async fn list_live_file_locations_by_version_in_tx_sees_within_tx_inserts() {
    // Round-5 finding: the gate's closure walker MUST run inside the
    // gate's IMMEDIATE tx and see writes from that same tx. The
    // pool-reading `list_live_file_locations_by_version` cannot —
    // sqlx-on-SQLite isolates pool reads from open transactions. This
    // test pins the in-tx variant's load-bearing property: a row
    // inserted inside the tx is visible to the in-tx list before
    // the tx commits.
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "abc".to_owned(),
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
    let loc = repo
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: version.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/srv/media/in-tx.mkv",
                ),
                proof: None,
                observed_at: T0,
            },
        )
        .await
        .unwrap();

    // BEFORE committing: the in-tx list sees the new row.
    let in_tx = repo
        .list_live_file_locations_by_version_in_tx(&mut tx, version.id)
        .await
        .unwrap();
    assert!(
        in_tx.contains(&loc.id),
        "in-tx list must see within-tx inserts; got {in_tx:?}"
    );

    tx.commit().await.unwrap();

    // Post-commit, both variants agree.
    let post = repo
        .list_live_file_locations_by_version(version.id)
        .await
        .unwrap();
    assert!(post.iter().any(|l| l.id == loc.id));
}

#[tokio::test]
async fn list_live_file_locations_by_version_in_tx_excludes_retired() {
    // Mirror of the pool variant's filtering invariant: retired
    // locations are excluded. Done inside an open tx to assert the
    // exclusion works against in-tx state too.
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "xyz".to_owned(),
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
    let live = repo
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: version.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/srv/media/live.mkv",
                ),
                proof: None,
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    let to_retire = repo
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: version.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/srv/media/retired.mkv",
                ),
                proof: None,
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    repo.retire_file_location_in_tx(&mut tx, to_retire.id, T0 + Duration::seconds(1), 0)
        .await
        .unwrap();

    let in_tx = repo
        .list_live_file_locations_by_version_in_tx(&mut tx, version.id)
        .await
        .unwrap();
    assert!(in_tx.contains(&live.id));
    assert!(
        !in_tx.contains(&to_retire.id),
        "retired location must be excluded"
    );

    tx.commit().await.unwrap();
}

#[tokio::test]
async fn list_live_file_locations_by_version_in_tx_reports_negative_id_as_database_error() {
    // A negative id can only come from corrupt storage; it must surface as a
    // database error, not an internal invariant failure (AGENTS.md).
    let (repo, _tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "neg".to_owned(),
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
    let location = repo
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: version.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/srv/media/negative.mkv",
                ),
                proof: None,
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    sqlx::query("UPDATE file_locations SET id = -7 WHERE id = ?")
        .bind(i64::try_from(location.id.0).unwrap())
        .execute(&mut **tx)
        .await
        .unwrap();

    let err = repo
        .list_live_file_locations_by_version_in_tx(&mut tx, version.id)
        .await
        .unwrap_err();

    assert!(matches!(err, VoomError::Database { .. }), "got {err:?}");
}

async fn fresh_with_one_live_location() -> (
    SqliteIdentityRepo,
    FileLocation,
    voom_test_support::TempDatabase,
) {
    let (repo, tmp) = fresh().await;
    let asset = repo.create_file_asset(T0).await.unwrap();
    let version = repo
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "deadbeef".to_owned(),
            size_bytes: 1024,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: T0,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let loc = repo
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: version.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/srv/media/a.mkv",
                ),
                proof: None,
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (repo, loc, tmp)
}

#[tokio::test]
async fn live_rooted_location_lookup_preserves_retired_version_and_corruption_evidence() {
    let (repo, loc, _tmp) = fresh_with_one_live_location().await;
    let (root, locator) = loc.rooted_address().unwrap();
    let mut tx =
        crate::tx::begin_read_then_write(&StorePool::wrap(&repo.pool), "rooted lookup fixture")
            .await
            .unwrap();
    repo.retire_file_version_in_tx(&mut tx, loc.file_version_id, T0, 0)
        .await
        .unwrap();
    // A retired source does not hide a still-live location at the pinned address.
    let found = SqliteIdentityRepo::find_live_file_location_at_in_tx(&mut tx, root, locator)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, loc.id);
    assert_eq!(found.file_version_id, loc.file_version_id);
    sqlx::query("UPDATE file_locations SET observed_at = 'invalid' WHERE id = ?")
        .bind(i64::try_from(loc.id.0).unwrap())
        .execute(tx.raw_conn())
        .await
        .unwrap();
    assert!(matches!(
        SqliteIdentityRepo::find_live_file_location_at_in_tx(&mut tx, root, locator).await,
        Err(VoomError::Database { .. })
    ));
    sqlx::query("UPDATE file_locations SET observed_at = ? WHERE id = ?")
        .bind(iso8601(T0).unwrap())
        .bind(i64::try_from(loc.id.0).unwrap())
        .execute(tx.raw_conn())
        .await
        .unwrap();
    repo.retire_file_location_in_tx(&mut tx, loc.id, T0, 0)
        .await
        .unwrap();
    assert!(
        SqliteIdentityRepo::find_live_file_location_at_in_tx(&mut tx, root, locator)
            .await
            .unwrap()
            .is_none()
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn retire_file_location_happy_path_sets_retired_at_and_bumps_epoch() {
    let (repo, loc, _tmp) = fresh_with_one_live_location().await;
    assert!(loc.retired_at.is_none());
    assert_eq!(loc.epoch, 0);

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let retired = repo
        .retire_file_location_in_tx(&mut tx, loc.id, T0 + Duration::seconds(7), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert!(retired.retired_at.is_some());
    assert_eq!(retired.epoch, 1);
}

#[tokio::test]
async fn retire_file_location_already_terminal_is_conflict() {
    let (repo, loc, _tmp) = fresh_with_one_live_location().await;

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.retire_file_location_in_tx(&mut tx, loc.id, T0 + Duration::seconds(1), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // Second retire must reject — the row is already terminal.
    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let err = repo
        .retire_file_location_in_tx(&mut tx, loc.id, T0 + Duration::seconds(2), 1)
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}

#[tokio::test]
async fn retire_file_location_stale_epoch_on_live_row_is_conflict() {
    // Phase C trip-wire: a member of `closure_authorized` has a
    // different `epoch` than the value the caller passes as
    // `expected_epoch`. The retire UPDATE matches zero rows and the
    // method returns Conflict. The row stays live — no partial write.
    let (repo, loc, _tmp) = fresh_with_one_live_location().await;
    assert_eq!(loc.epoch, 0);

    // Simulate a concurrent epoch bump (e.g. another commit-gate path
    // touched the row). Direct UPDATE, no API call, so the row remains
    // live (retired_at IS NULL) but its epoch is now 1.
    sqlx::query("UPDATE file_locations SET epoch = epoch + 1 WHERE id = ?")
        .bind(i64::try_from(loc.id.0).unwrap())
        .execute(&repo.pool)
        .await
        .unwrap();

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let err = repo
        .retire_file_location_in_tx(&mut tx, loc.id, T0 + Duration::seconds(1), 0)
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");

    // Row stays live — no partial write.
    let still = repo.get_file_location(loc.id).await.unwrap().unwrap();
    assert!(still.retired_at.is_none());
    assert_eq!(still.epoch, 1);
}

#[tokio::test]
async fn update_file_location_address_happy_path_sets_address_and_bumps_epoch() {
    let (repo, loc, _tmp) = fresh_with_one_live_location().await;
    assert_eq!(loc.epoch, 0);

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let updated = repo
        .update_file_location_address_in_tx(
            &mut tx,
            loc.id,
            0,
            crate::test_support::TEST_STORAGE_ROOT_ID,
            crate::test_support::test_relative_locator("/srv/output/a.mkv"),
            T0 + Duration::seconds(3),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        updated.id, loc.id,
        "the location id is stable across a repoint"
    );
    assert_eq!(
        updated.rooted_address().unwrap(),
        (
            crate::test_support::TEST_STORAGE_ROOT_ID,
            &crate::test_support::test_relative_locator("/srv/output/a.mkv")
        )
    );
    assert_eq!(updated.epoch, 1);
    assert!(updated.retired_at.is_none());
}

#[tokio::test]
async fn update_file_location_address_stale_epoch_is_conflict_and_no_write() {
    let (repo, loc, _tmp) = fresh_with_one_live_location().await;

    sqlx::query("UPDATE file_locations SET epoch = epoch + 1 WHERE id = ?")
        .bind(i64::try_from(loc.id.0).unwrap())
        .execute(&repo.pool)
        .await
        .unwrap();

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let err = repo
        .update_file_location_address_in_tx(
            &mut tx,
            loc.id,
            0,
            crate::test_support::TEST_STORAGE_ROOT_ID,
            crate::test_support::test_relative_locator("/srv/output/a.mkv"),
            T0 + Duration::seconds(3),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");

    // The address is unchanged — no partial write.
    let still = repo.get_file_location(loc.id).await.unwrap().unwrap();
    assert_eq!(
        still.rooted_address().unwrap(),
        (
            crate::test_support::TEST_STORAGE_ROOT_ID,
            &crate::test_support::test_relative_locator("/srv/media/a.mkv")
        )
    );
}

#[tokio::test]
async fn update_file_location_address_on_retired_row_is_conflict() {
    let (repo, loc, _tmp) = fresh_with_one_live_location().await;

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    repo.retire_file_location_in_tx(&mut tx, loc.id, T0 + Duration::seconds(1), 0)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&repo.pool)
        .await
        .unwrap();
    let err = repo
        .update_file_location_address_in_tx(
            &mut tx,
            loc.id,
            1,
            crate::test_support::TEST_STORAGE_ROOT_ID,
            crate::test_support::test_relative_locator("/srv/output/a.mkv"),
            T0 + Duration::seconds(2),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, VoomError::Conflict(_)), "got: {err:?}");
}
