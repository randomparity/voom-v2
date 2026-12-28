use super::*;
use crate::test_support::seed_synthetic_rooted_locations;

async fn pool() -> (StorePool, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = crate::test_support::fresh_initialized_pool_at(tmp.path())
        .await
        .unwrap();
    seed_synthetic_rooted_locations(&pool, 1, 3).await.unwrap();
    (pool.into(), tmp)
}

async fn run(tx: &mut StoreTx<'_>, sql: &'static str) {
    sqlx::query(sql).execute(tx.raw_conn()).await.unwrap();
}

/// Versions 1, 2 and 3 at `/synthetic-<id>.mkv`, where 2 was made from 1 and 3 from 2.
async fn chain(pool: &StorePool) -> StoreTx<'static> {
    let mut tx = crate::tx::begin_read_then_write(pool, "test")
        .await
        .unwrap();
    run(
        &mut tx,
        "UPDATE file_versions SET produced_by = 'transcode', produced_from_version_id = id - 1 \
         WHERE id IN (2, 3)",
    )
    .await;
    tx
}

fn ids_of(versions: &[VersionRecord]) -> Vec<u64> {
    versions.iter().map(|version| version.id.0).collect()
}

#[tokio::test]
async fn a_replaced_file_is_still_found_at_its_path() {
    let (pool, _tmp) = pool().await;
    let mut tx = chain(&pool).await;
    run(
        &mut tx,
        "UPDATE file_locations SET retired_at = '1970-01-01T00:00:00Z' WHERE id = 2",
    )
    .await;
    let repo = SqliteFileHistoryRepo::new(pool.clone());

    let found = repo
        .files_at_path_in_tx(&mut tx, "/synthetic-2.mkv", None)
        .await
        .unwrap();

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].file_version_id, FileVersionId(2));
    assert!(!found[0].is_there);
    let other = repo
        .files_at_path_in_tx(&mut tx, "/other/synthetic-2.mkv", None)
        .await
        .unwrap();
    assert!(other.is_empty());
}

#[tokio::test]
async fn the_root_chooses_between_files_at_one_path() {
    let (pool, _tmp) = pool().await;
    let mut tx = chain(&pool).await;
    run(
        &mut tx,
        "CREATE TEMP TABLE copied_node AS SELECT * FROM nodes WHERE id = 9000001",
    )
    .await;
    run(&mut tx, "UPDATE copied_node SET id = 5, name = 'second'").await;
    run(&mut tx, "INSERT INTO nodes SELECT * FROM copied_node").await;
    run(
        &mut tx,
        "CREATE TEMP TABLE copied AS SELECT * FROM library_roots WHERE id = 9000001",
    )
    .await;
    run(&mut tx, "UPDATE copied SET id = 5, owner_node_id = 5").await;
    run(&mut tx, "INSERT INTO library_roots SELECT * FROM copied").await;
    run(
        &mut tx,
        "UPDATE file_locations SET storage_root_id = 5, \
             provider_relative_locator = 'synthetic-1.mkv' WHERE id = 3",
    )
    .await;
    let repo = SqliteFileHistoryRepo::new(pool.clone());

    let both = repo
        .files_at_path_in_tx(&mut tx, "/synthetic-1.mkv", None)
        .await
        .unwrap();
    let chosen = repo
        .files_at_path_in_tx(&mut tx, "/synthetic-1.mkv", Some(StorageRootId(5)))
        .await
        .unwrap();

    assert_eq!(both.len(), 2);
    assert_eq!(chosen.len(), 1);
    assert!(chosen[0].is_there);
    assert_eq!(chosen[0].owner_node.as_deref(), Some("second"));
}

#[tokio::test]
async fn versions_lead_back_to_the_original_and_forward_on_request() {
    let (pool, _tmp) = pool().await;
    let mut tx = chain(&pool).await;
    let repo = SqliteFileHistoryRepo::new(pool.clone());
    let seed = [FileVersionId(2)];

    let all = repo.versions_in_tx(&mut tx, &seed, true).await.unwrap();
    let back = repo.versions_in_tx(&mut tx, &seed, false).await.unwrap();

    assert_eq!(ids_of(&all), [3, 2, 1]);
    assert_eq!(ids_of(&back), [2, 1]);
    assert_eq!(back[0].paths[0].path, "/synthetic-2.mkv");
}

#[tokio::test]
async fn all_encodes_that_led_to_a_file_give_their_profiles() {
    let (pool, _tmp) = pool().await;
    let mut tx = chain(&pool).await;
    // Version 2 was encoded in the second try. Version 3 got another container and another encode.
    for sql in [
        "PRAGMA defer_foreign_keys = ON",
        "INSERT INTO tickets (id, kind, state, priority, payload, result, max_attempts, \
             next_eligible_at, created_at, state_changed_at) \
         SELECT value ->> 0, 'synthetic.workflow.operation.' || (value ->> 1), 'succeeded', 0, \
             json_object('rendered_payload', json_object('resolved_profile', \
                 json_object('name', value ->> 2))), \
             json_object('status', value ->> 3), 1, '1970-01-01T00:00:00Z', \
             '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z' \
         FROM json_each('[[1, \"transcode_video\", \"refused\", \"kept_original\"], \
             [2, \"transcode_video\", \"used\", \"transcoded\"], \
             [3, \"remux\", \"other\", \"remuxed\"], \
             [4, \"transcode_video\", \"not committed\", \"transcoded\"], \
             [5, \"transcode_video\", \"again\", \"transcoded\"]]')",
        "INSERT INTO workflow_file_phase_summaries (job_id, phase_ordinal, branch_id, \
             ticket_ids, produced_file_version_id, produced_file_location_id, \
             reprobe_snapshot_id, outcome, created_at) \
         VALUES (1, 0, 'a', '[1, 2]', 2, 2, 1, 'committed', '1970-01-01T00:00:00Z'), \
             (1, 1, 'a', '[3, 5]', 3, 3, 1, 'committed', '1970-01-01T00:00:00Z')",
    ] {
        run(&mut tx, sql).await;
    }
    let repo = SqliteFileHistoryRepo::new(pool.clone());

    for (version, names) in [(1, &[][..]), (2, &["used"]), (3, &["again", "used"])] {
        let found = repo
            .encode_profiles_in_tx(&mut tx, FileVersionId(version))
            .await
            .unwrap();
        let expected = names.iter().map(|name| serde_json::json!({"name": name}));
        let expected: Vec<_> = expected.collect();
        assert_eq!(found, expected, "version {version}");
    }
}
