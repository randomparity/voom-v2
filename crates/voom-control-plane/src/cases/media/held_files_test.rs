use voom_core::ErrorCode;
use voom_core::ids::OriginalSwapId;
use voom_store::repo::media::use_leases::UseLeaseReleaseReason;
use voom_store::test_support::TEST_STORAGE_ROOT_ID;
use voom_worker_protocol::{OriginalSwapResult, OriginalSwapsOpenOutcome, StorageSpaceReport};

use super::*;
use crate::cases::media::check_original::tests::run;
use crate::cases::media::original_swaps::OriginalSwapInfo;
use crate::cases::media::original_swaps::tests::{ASSET, Library, assert_refused};

const DAY: Duration = Duration::DAY;

impl Library {
    async fn deletion(&self) -> Option<HeldFileDeletion> {
        let OriginalSwapsOpenOutcome { swaps, deletion } = self.poll(Vec::new()).await;
        assert_eq!(swaps, []);
        deletion
    }

    async fn report_deletion(&self, result: OriginalSwapResult) -> OriginalSwapInfo {
        let task = self.deletion().await.unwrap();
        self.report_for(task.swap_id, task.epoch, result)
            .await
            .unwrap();
        self.cp.original_swap(task.swap_id).await.unwrap()
    }

    async fn undone(&self) {
        self.cp
            .request_original_undo("/Film.avi", None)
            .await
            .unwrap();
        assert_eq!(self.report(OriginalSwapResult::Done).await.state, "undone");
        let long_ago = "UPDATE original_swaps SET undone_at = '2026-01-01T00:00:00Z'";
        run(&self.cp, long_ago).await;
    }

    /// The agent says that this much of 1000 GB is free.
    pub(crate) async fn has_free(&self, gigabytes: u64) {
        self.poll(vec![space(TEST_STORAGE_ROOT_ID, gigabytes)])
            .await;
    }

    async fn known_space(&self) -> Option<StorageSpace> {
        let mut tx = begin_read_only(&self.cp.pool, "space").await.unwrap();
        storage_space_in_tx(&mut tx, TEST_STORAGE_ROOT_ID)
            .await
            .unwrap()
    }
}

fn space(root: StorageRootId, free_gigabytes: u64) -> StorageSpaceReport {
    StorageSpaceReport {
        storage_root_id: root,
        total_bytes: 1_000_000_000_000,
        free_bytes: free_gigabytes * 1_000_000_000,
    }
}

fn unchanged(reason: &str) -> OriginalSwapResult {
    OriginalSwapResult::Unchanged(reason.to_owned())
}

#[tokio::test]
async fn a_held_original_is_deleted_when_its_time_is_over() {
    let library = Library::new().await;
    let cp = &library.cp;
    let held = library.replaced().await;
    let id = OriginalSwapId(held.replacement);

    for sql in [
        "UPDATE library_roots SET hold_originals_days = NULL",
        "UPDATE library_roots SET hold_originals_days = 36500",
    ] {
        run(cp, sql).await;
        assert_eq!(cp.request_due_deletions(DAY).await.unwrap(), []);
    }
    assert_eq!(library.deletion().await, None);

    run(cp, "UPDATE library_roots SET hold_originals_days = 1").await;
    assert_eq!(cp.request_due_deletions(DAY).await.unwrap(), [id]);
    let waiting = cp.original_swap(id).await.unwrap();
    assert_eq!((waiting.state, waiting.deletion_requested), ("held", true));
    let task = library.deletion().await.unwrap();
    assert_eq!((task.swap_id, task.epoch), (id, 1));
    let begun = cp.original_swap(id).await.unwrap();
    assert_eq!((begun.state, begun.deletion_requested), ("deleting", false));
    // An agent that was stopped gets the same file again.
    assert_eq!(library.deletion().await.unwrap(), task);
    assert_eq!(task.storage_root_id, TEST_STORAGE_ROOT_ID);
    assert_eq!(
        task.held.locator.as_str(),
        ".voom-held/Film.avi.1.voom-held"
    );
    assert_eq!(task.held.file.content_hash, "blake3:synthetic-fixture-1");
    assert_eq!(task.kept.locator.as_str(), "Film.mkv");
    assert_eq!(task.kept.file.content_hash, "blake3:synthetic-fixture-2");
    let undo = cp.request_original_undo("/Film.mkv", None).await;
    assert_refused(undo, ErrorCode::Conflict, "is being deleted");
    assert_refused(library.lock().await, ErrorCode::Conflict, "replacement 1");

    let deleted = library.report_deletion(OriginalSwapResult::Done).await;
    assert_eq!((deleted.state, &deleted.reason), ("deleted", &None));
    assert_eq!(deleted.held_until, None);
    assert_eq!(library.deletion().await, None);
    assert_eq!(cp.request_due_deletions(DAY).await.unwrap(), []);
    let undo = cp.request_original_undo("/Film.mkv", None).await;
    assert_refused(undo, ErrorCode::Conflict, "was deleted on 20");
    let again = cp.request_original_replacement("/Film.mkv", None).await;
    assert_refused(again, ErrorCode::Conflict, "was replaced already");
    library.lock().await.unwrap();
}

#[tokio::test]
async fn a_held_file_that_cannot_be_deleted_is_tried_again_later() {
    let library = Library::new().await;
    let cp = &library.cp;
    let id = OriginalSwapId(library.replaced().await.replacement);
    let info = || async { cp.original_swap(id).await.unwrap() };

    // A file that waits for its turn can still be locked.
    assert_eq!(cp.request_due_deletions(DAY).await.unwrap(), [id]);
    let lock = library.lock().await.unwrap();
    assert_eq!(library.deletion().await, None);
    let locked = info().await;
    assert_eq!((locked.state, locked.deletion_requested), ("held", false));
    assert!(locked.reason.unwrap().contains("use lease"));
    cp.release_use_lease(lock, UseLeaseReleaseReason::Released, cp.clock().now())
        .await
        .unwrap();
    // A run does not try it again so soon, and a command does.
    assert_eq!(cp.request_due_deletions(DAY).await.unwrap(), []);
    assert_eq!(
        cp.request_due_deletions(Duration::ZERO).await.unwrap(),
        [id]
    );
    assert_eq!(info().await.reason, None);

    // One that is asked for already is waited for.
    assert_eq!(cp.request_due_deletions(DAY).await.unwrap(), [id]);
    let kept = library
        .report_deletion(unchanged("the film is damaged"))
        .await;
    assert_eq!(
        (kept.state, kept.stuck, kept.reason.as_deref()),
        ("held", false, Some("the film is damaged"))
    );
    assert_eq!(library.deletion().await, None);

    // The original can still be put back, and that was no reason against it.
    cp.request_original_undo("/Film.avi", None).await.unwrap();
    let undone = library.report(OriginalSwapResult::Done).await;
    assert_eq!((undone.state, undone.reason), ("undone", None));
}

#[tokio::test]
async fn a_converted_file_is_deleted_after_an_undo() {
    let library = Library::new().await;
    let cp = &library.cp;
    let id = OriginalSwapId(library.replaced().await.replacement);
    library.undone().await;
    let undone = cp.original_swap(id).await.unwrap();
    let held = "/.voom-held/Film.mkv.1.new.voom-held";
    assert_eq!(undone.held_converted.as_deref(), Some(held.as_ref()));
    assert_eq!(
        undone.held_until.as_deref(),
        Some("2026-01-31T00:00:00.000000000Z")
    );

    cp.request_due_deletions(DAY).await.unwrap();
    let task = library.deletion().await.unwrap();
    assert_eq!(
        task.held.locator.as_str(),
        ".voom-held/Film.mkv.1.new.voom-held"
    );
    assert_eq!(task.held.file.content_hash, "blake3:synthetic-fixture-2");
    assert_eq!(task.kept.locator.as_str(), "Film.avi");
    assert_eq!(task.kept.file.content_hash, "blake3:synthetic-fixture-1");
    let info = library.report_deletion(unchanged("no answer")).await;
    assert_eq!(
        (info.state, info.reason.as_deref()),
        ("undone", Some("no answer"))
    );

    // The original was converted and replaced again, so the original is held.
    for sql in [
        "INSERT INTO original_swaps SELECT 2, 'held', 0, NULL, 1, file_asset_id, \
             original_version_id, 3, check_ticket_id, storage_root_id, original_locator, \
             '.voom-held/Film.avi.2.voom-held', converted_root_id, 'out/Film-2.mkv', \
             title_locator, 'x', requested_at, '2099-01-01T00:00:00Z', NULL, NULL, 0, changed_at \
             FROM original_swaps",
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 1",
        "UPDATE file_locations SET provider_relative_locator = 'Film.mkv' WHERE id = 3",
    ] {
        run(cp, sql).await;
    }
    cp.request_due_deletions(Duration::ZERO).await.unwrap();
    let task = library.deletion().await.unwrap();
    assert_eq!(task.swap_id, id);
    assert_eq!(
        task.kept.locator.as_str(),
        ".voom-held/Film.avi.2.voom-held"
    );
    assert_eq!(task.kept.file.content_hash, "blake3:synthetic-fixture-1");

    // That one was deleted, and the file that replaced it is what is left.
    run(
        cp,
        "UPDATE original_swaps SET state = 'deleted' WHERE id = 2",
    )
    .await;
    let task = library.deletion().await.unwrap();
    assert_eq!(task.kept.locator.as_str(), "Film.mkv");
    assert_eq!(task.kept.file.content_hash, "blake3:synthetic-fixture-3");
    let deleted = library.report_deletion(OriginalSwapResult::Done).await;
    assert_eq!(deleted.state, "deleted");
}

#[tokio::test]
async fn nothing_is_deleted_while_files_are_moved() {
    let library = Library::new().await;
    let cp = &library.cp;
    let id = OriginalSwapId(library.replaced().await.replacement);
    library.undone().await;
    run(
        cp,
        "INSERT INTO original_swaps SELECT 2, 'replacing', 0, NULL, 0, file_asset_id, \
             original_version_id, converted_version_id, check_ticket_id, storage_root_id, \
             original_locator, 'a', converted_root_id, converted_locator, title_locator, 'b', \
             requested_at, NULL, NULL, NULL, 0, changed_at FROM original_swaps",
    )
    .await;
    assert_eq!(cp.request_due_deletions(DAY).await.unwrap(), [id]);
    run(
        cp,
        "UPDATE original_swaps SET stuck = 1, reason = 'x' WHERE id = 2",
    )
    .await;
    assert_eq!(library.deletion().await, None);
    let info = cp.original_swap(id).await.unwrap();
    assert_eq!(info.state, "undone");
    assert!(info.reason.unwrap().contains("replacement 2 is moving"));

    // One of another file is not in the way, and still the agent moves files first.
    run(
        cp,
        "UPDATE original_swaps SET file_asset_id = 2, stuck = 0 WHERE id = 2",
    )
    .await;
    cp.request_due_deletions(Duration::ZERO).await.unwrap();
    let work = library.poll(Vec::new()).await;
    assert_eq!((work.swaps.len(), work.deletion), (1, None));
}

#[tokio::test]
async fn a_file_that_waits_to_be_deleted_can_be_kept() {
    let library = Library::new().await;
    let cp = &library.cp;
    let id = OriginalSwapId(library.replaced().await.replacement);
    for days in ["36500", "NULL"] {
        run(cp, "UPDATE library_roots SET hold_originals_days = 1").await;
        cp.request_due_deletions(Duration::ZERO).await.unwrap();
        let sql = format!("UPDATE library_roots SET hold_originals_days = {days}");
        sqlx::raw_sql(&sql)
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(library.deletion().await, None);
        let info = cp.original_swap(id).await.unwrap();
        assert_eq!((info.state, info.deletion_requested), ("held", false));
        assert!(info.reason.unwrap().contains("holding time was changed"));
    }

    run(cp, "UPDATE library_roots SET hold_originals_days = 1").await;
    cp.request_due_deletions(Duration::ZERO).await.unwrap();
    cp.request_original_undo("/Film.avi", None).await.unwrap();
    let undone = library.report(OriginalSwapResult::Done).await;
    assert_eq!((undone.state, undone.deletion_requested), ("undone", false));
    assert_eq!(library.deletion().await, None);
}

/// Only the file that the agent begins with is out of reach.
#[tokio::test]
async fn files_are_deleted_one_after_the_other() {
    let library = Library::new().await;
    let cp = &library.cp;
    let id = OriginalSwapId(library.replaced().await.replacement);
    run(
        cp,
        "INSERT INTO original_swaps SELECT 2, state, 0, NULL, 0, 2, original_version_id, \
             converted_version_id, check_ticket_id, storage_root_id, original_locator, 'a', \
             converted_root_id, converted_locator, title_locator, 'b', requested_at, held_at, \
             NULL, NULL, 0, changed_at FROM original_swaps",
    )
    .await;
    let second = OriginalSwapId(2);
    let requested = cp.request_due_deletions(DAY).await.unwrap();
    assert_eq!(requested, [id, second]);
    assert_eq!(library.deletion().await.unwrap().swap_id, id);
    let waiting = cp.original_swap(second).await.unwrap();
    assert_eq!((waiting.state, waiting.deletion_requested), ("held", true));
    // Both are waited for.
    assert_eq!(cp.request_due_deletions(DAY).await.unwrap(), [id, second]);
    library.report_deletion(OriginalSwapResult::Done).await;
    assert_eq!(library.deletion().await.unwrap().swap_id, second);
}

#[tokio::test]
async fn a_purge_waits_for_a_file_that_the_agent_has_not_begun() {
    let library = Library::new().await;
    let cp = &library.cp;
    let id = OriginalSwapId(library.replaced().await.replacement);
    run(cp, "UPDATE library_roots SET hold_originals_days = 1").await;
    let agent = async {
        while !cp.original_swap(id).await.unwrap().deletion_requested {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        library.report_deletion(OriginalSwapResult::Done).await
    };

    let (purged, _) = tokio::join!(cp.purge_held_files(), agent);

    let states: Vec<_> = purged.unwrap().iter().map(|info| info.state).collect();
    assert_eq!(states, ["deleted"]);
}

/// Somebody renamed the converted file, and a scan found it.
#[tokio::test]
async fn the_kept_file_is_read_where_it_is_now() {
    let library = Library::new().await;
    library.replaced().await;
    let moved = "UPDATE file_locations SET provider_relative_locator = 'New/Name.mkv' WHERE id = 2";
    run(&library.cp, moved).await;
    library.cp.request_due_deletions(DAY).await.unwrap();
    let task = library.deletion().await.unwrap();
    assert_eq!(task.kept.locator.as_str(), "New/Name.mkv");
}

#[tokio::test]
async fn the_space_of_a_storage_root_is_what_its_owner_said_last() {
    let library = Library::new().await;
    let cp = &library.cp;
    let roots = [TEST_STORAGE_ROOT_ID];
    assert_eq!(cp.low_storage(&roots).await.unwrap(), None);
    library.poll(vec![space(StorageRootId(77), 1)]).await;
    let foreign = cp.low_storage(&[StorageRootId(77)]).await;
    assert_eq!(foreign.unwrap(), None);
    library.has_free(50).await;
    assert_eq!(cp.low_storage(&roots).await.unwrap(), None);
    let first = library.known_space().await.unwrap();
    assert_eq!(first.free_bytes, 50_000_000_000);

    // A change this small is not written down so soon.
    let mut report = space(TEST_STORAGE_ROOT_ID, 50);
    report.free_bytes -= 900_000_000;
    library.poll(vec![report.clone()]).await;
    assert_eq!(library.known_space().await, Some(first));
    let long_ago = "UPDATE storage_space SET reported_at = '2026-01-01T00:00:00Z'";
    run(cp, long_ago).await;
    library.poll(vec![report.clone()]).await;
    let second = library.known_space().await.unwrap();
    assert_eq!(second.free_bytes, 49_100_000_000);

    library.replaced().await;
    let held = HeldFiles {
        bytes: cp.held_storage().await.unwrap()[0].held_bytes,
        deleting: 0,
    };
    assert!(held.bytes > 0);
    let low = cp.low_storage(&roots).await.unwrap().unwrap();
    assert_eq!((low.space, low.held), (second, held));
    assert!(!low.is_being_freed);

    cp.request_due_deletions(DAY).await.unwrap();
    let low = cp.low_storage(&roots).await.unwrap().unwrap();
    assert!(low.is_being_freed);
    let deletion = library.deletion().await.unwrap();
    library
        .report_for(deletion.swap_id, deletion.epoch, OriginalSwapResult::Done)
        .await
        .unwrap();
    let low = cp.low_storage(&roots).await.unwrap().unwrap();
    assert_eq!(low.held.bytes, 0);
    assert!(low.is_being_freed, "no report since the deletion");
    library.poll(vec![report]).await;
    let low = cp.low_storage(&roots).await.unwrap().unwrap();
    assert!(low.space.reported_at > second.reported_at);
    assert!(!low.is_being_freed);

    // Nothing is known about a root whose agent is gone.
    run(cp, long_ago).await;
    assert_eq!(cp.low_storage(&roots).await.unwrap(), None);
}

#[tokio::test]
async fn an_original_is_known_by_its_replacement_until_it_is_back() {
    let library = Library::new().await;
    let cp = &library.cp;
    let [original, converted] = [FileVersionId(1), FileVersionId(2)];
    let found = |version| async move { cp.replacement_of_original(version).await.unwrap() };
    assert_eq!(found(original).await, None);
    library.replaced().await;
    let swap = found(original).await.unwrap();
    assert_eq!(
        (swap.file_asset_id, swap.converted_version_id),
        (ASSET, converted)
    );
    assert_eq!(found(converted).await, None);
    library.undone().await;
    assert_eq!(found(original).await, None);
}

#[tokio::test]
async fn a_held_original_stays_while_a_quality_check_needs_it() {
    let library = Library::new().await;
    let cp = &library.cp;
    let id = OriginalSwapId(library.replaced().await.replacement);
    for sql in [
        "INSERT INTO tickets (id, kind, state, priority, payload, max_attempts, \
             next_eligible_at, created_at, state_changed_at) \
         VALUES (95, 'k', 'leased', 0, '{}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z')",
        "INSERT INTO quality_checks (id, file_version_id, original_version_id, requested_at) VALUES (3, 2, 1, '2026-01-01T00:00:00Z')",
        "INSERT INTO quality_check_scorers (check_id, scorer, ticket_id) VALUES (3, 'vmaf', 95)",
    ] {
        run(cp, sql).await;
    }

    cp.request_due_deletions(DAY).await.unwrap();
    assert_eq!(library.deletion().await, None);

    let kept = cp.original_swap(id).await.unwrap();
    assert_eq!((kept.state, kept.deletion_requested), ("held", false));
    let reason = kept.reason.unwrap();
    assert!(
        reason.contains("quality check 3 still needs it"),
        "{reason}"
    );
    run(cp, "UPDATE tickets SET state = 'succeeded' WHERE id = 95").await;
    cp.request_due_deletions(Duration::ZERO).await.unwrap();
    assert!(library.deletion().await.is_some());
}
