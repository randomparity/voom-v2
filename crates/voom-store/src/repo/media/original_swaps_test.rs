use super::*;

fn locator(value: &str) -> ProviderRelativeLocator {
    ProviderRelativeLocator::new(value.to_owned()).unwrap()
}

fn new_swap(asset: u64) -> NewOriginalSwap {
    NewOriginalSwap {
        file_asset_id: FileAssetId(asset),
        original_version_id: FileVersionId(1),
        converted_version_id: FileVersionId(2),
        check_ticket_id: TicketId(3),
        storage_root_id: StorageRootId(4),
        original_locator: locator("Film/Film.avi"),
        converted_root_id: StorageRootId(5),
        converted_locator: locator("Film/Film.mkv"),
        title_locator: locator("Film/Film.mkv"),
    }
}

#[tokio::test]
async fn a_file_has_one_open_swap_and_its_names_carry_the_id() {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool: StorePool = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap()
        .into();
    let repo = SqliteOriginalSwapRepo::new(pool.clone());
    let at = OffsetDateTime::from_unix_timestamp(100).unwrap();
    let mut tx = crate::tx::begin_read_then_write(&pool, "test")
        .await
        .unwrap();
    let first = repo.insert_in_tx(&mut tx, &new_swap(7), at).await.unwrap();
    assert_eq!(
        first.held_locator.as_str(),
        ".voom-held/Film/Film.avi.1.voom-held"
    );
    assert_eq!(
        first.undone_locator.as_str(),
        ".voom-held/Film/Film.mkv.1.new.voom-held"
    );
    assert_eq!(first.state, OriginalSwapState::Replacing);

    for root in [4, 5] {
        let moving = repo
            .moving_in_root_in_tx(&mut tx, StorageRootId(root))
            .await
            .unwrap();
        assert_eq!(moving.as_ref(), Some(&first));
    }
    let elsewhere = repo
        .moving_in_root_in_tx(&mut tx, StorageRootId(6))
        .await
        .unwrap();
    assert_eq!(elsewhere, None);

    let held = OriginalSwap {
        state: OriginalSwapState::Held,
        epoch: 3,
        held_at: Some(at),
        ..first
    };
    repo.update_in_tx(&mut tx, &held).await.unwrap();
    assert!(repo.insert_in_tx(&mut tx, &new_swap(7), at).await.is_err());

    let undone = OriginalSwap {
        state: OriginalSwapState::Undone,
        ..held
    };
    repo.update_in_tx(&mut tx, &undone).await.unwrap();
    let second = repo.insert_in_tx(&mut tx, &new_swap(7), at).await.unwrap();
    let other = repo.insert_in_tx(&mut tx, &new_swap(8), at).await.unwrap();
    let latest = repo.latest_in_tx(&mut tx, FileAssetId(7)).await.unwrap();
    assert_eq!(latest.as_ref(), Some(&second));

    let stuck = OriginalSwap {
        stuck: true,
        reason: Some("why".to_owned()),
        ..second.clone()
    };
    repo.update_in_tx(&mut tx, &stuck).await.unwrap();
    let moving = repo
        .moving_in_root_in_tx(&mut tx, StorageRootId(4))
        .await
        .unwrap();
    assert_eq!(moving.as_ref(), Some(&other));

    let of_seven = repo
        .list_in_tx(&mut tx, Some(&[FileAssetId(7)]))
        .await
        .unwrap();
    assert_eq!(of_seven, [undone.clone(), stuck.clone()]);
    assert_eq!(repo.list_in_tx(&mut tx, Some(&[])).await.unwrap(), []);
    assert_eq!(
        repo.list_in_tx(&mut tx, None).await.unwrap(),
        [undone, stuck, other]
    );
}

#[tokio::test]
async fn every_way_to_name_a_file_finds_its_swap_and_its_work() {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let raw = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap();
    crate::test_support::seed_synthetic_rooted_locations(&raw, 1, 2)
        .await
        .unwrap();
    let pool: StorePool = raw.into();
    let repo = SqliteOriginalSwapRepo::new(pool.clone());
    let at = OffsetDateTime::from_unix_timestamp(100).unwrap();
    let mut tx = crate::tx::begin_read_then_write(&pool, "test")
        .await
        .unwrap();
    // The rows below name parents that are not there. The transaction is never committed.
    for sql in [
        "PRAGMA defer_foreign_keys = ON",
        "INSERT INTO asset_bundle_members (bundle_id, file_asset_id, role) \
         VALUES (1, 1, 'primary_video'), (2, 2, 'primary_video')",
    ] {
        sqlx::query(sql).execute(tx.raw_conn()).await.unwrap();
    }
    let swap = repo.insert_in_tx(&mut tx, &new_swap(1), at).await.unwrap();
    let scopes = |id: u64| {
        [
            LeaseScope::Asset(FileAssetId(id)),
            LeaseScope::Bundle(voom_core::BundleId(id)),
            LeaseScope::Version(FileVersionId(id)),
            LeaseScope::Location(voom_core::FileLocationId(id)),
        ]
    };
    for scope in scopes(1) {
        let found = consult_original_swap_in_tx(&mut tx, &scope).await.unwrap();
        let expected = "replacement 1 of the original (replacing)";
        assert_eq!(found.as_deref(), Some(expected), "{scope:?}");
    }
    for scope in scopes(2) {
        let found = consult_original_swap_in_tx(&mut tx, &scope).await.unwrap();
        assert_eq!(found, None, "{scope:?}");
    }
    let held = OriginalSwap {
        state: OriginalSwapState::Held,
        held_at: Some(at),
        ..swap
    };
    repo.update_in_tx(&mut tx, &held).await.unwrap();
    for scope in scopes(1) {
        let found = consult_original_swap_in_tx(&mut tx, &scope).await.unwrap();
        assert_eq!(found, None, "{scope:?}");
    }

    let work = repo.work_on_file_in_tx(&mut tx, FileAssetId(1)).await;
    assert_eq!(work.unwrap(), None);
    sqlx::query(
        "INSERT INTO artifact_commit_intents (id, commit_record_id, artifact_handle_id, \
         source_file_version_id, verification_id, staging_location_id, staging_location_epoch, \
         source_storage_root_id, source_provider_relative_locator, target_storage_root_id, \
         target_root_epoch, target_provider_relative_locator, owner_node_id, expected_facts, \
         state, requested_at) \
         VALUES (6, 1, 1, 1, 1, 1, 0, 1, 'a', 1, 0, 'b', 1, '{}', 'pending', \
         '2026-01-01T00:00:00Z')",
    )
    .execute(tx.raw_conn())
    .await
    .unwrap();
    let work = repo.work_on_file_in_tx(&mut tx, FileAssetId(1)).await;
    assert_eq!(work.unwrap().as_deref(), Some("delivery 6"));
    let work = repo.work_on_file_in_tx(&mut tx, FileAssetId(2)).await;
    assert_eq!(work.unwrap(), None);
}
