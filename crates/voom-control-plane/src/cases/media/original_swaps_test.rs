use serde_json::{Value, json};
use voom_core::{ErrorCode, ScanObservationEvidence, ScanSessionId};
use voom_store::repo::media::scan_facts::find_live_scanned_address_in_tx;
use voom_store::repo::media::use_leases::{
    BlockingMode, IssuerKind, LeaseScope, NewUseLease, UseLeaseKind, UseLeaseReleaseReason,
};
use voom_store::repo::scan::sessions::ScanObservation;
use voom_store::test_support::TEST_STORAGE_ROOT_ID;
use voom_test_support::commit_node::SimulatedOwnerNode;
use voom_worker_protocol::StorageSpaceReport;

use super::*;
use crate::cases::media::check_original::tests::{checking_worker, converted_file, finish, run};
use crate::cases::media::explain::ExplainSubject;
use crate::cases::{cp, on_one_connection};
use crate::file::OriginalMove;
use crate::scan::publish::publish_evidence_in_tx;
use time::Duration;

pub(crate) const ORIGINAL: FileVersionId = FileVersionId(1);
pub(crate) const CONVERTED: FileVersionId = FileVersionId(2);
pub(crate) const ASSET: FileAssetId = FileAssetId(1);

/// Job 90 made version 2 from version 1 in the only phase of its policy, with ticket 90.
pub(crate) const CONVERSION: [&str; 5] = [
    "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
     VALUES (90, 'k', 'succeeded', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    "INSERT INTO workflow_file_run_starts VALUES (90, 'film', 1, 0)",
    "INSERT INTO workflow_file_progress VALUES (90, 'film', 1, 1, 'terminal', 1, \
     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    "INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) \
     VALUES (90, 2, '2026-01-01T00:00:00Z', '{}')",
    "INSERT INTO workflow_file_phase_summaries (id, job_id, phase_ordinal, branch_id, ticket_ids, \
         produced_file_version_id, produced_file_location_id, reprobe_snapshot_id, outcome, \
         created_at) \
     VALUES (90, 90, 0, 'film', '[90]', 2, 2, 90, 'committed', '2026-01-01T00:00:00Z')",
];

pub(crate) struct Library {
    pub(crate) cp: ControlPlane,
    pub(crate) node: SimulatedOwnerNode,
    _tmp: voom_test_support::TempDatabase,
}

impl Library {
    /// `/Film.avi` was converted to `/out/Film-1.mkv`, and its originals may be replaced.
    pub(crate) async fn new() -> Self {
        let (cp, tmp) = cp().await;
        converted_file(&cp).await;
        checking_worker(&cp).await;
        for sql in [
            "UPDATE file_locations SET provider_relative_locator = 'Film.avi' WHERE id = 1",
            "UPDATE file_locations SET provider_relative_locator = 'out/Film-1.mkv' WHERE id = 2",
            "UPDATE library_roots SET hold_originals_days = 30",
        ] {
            run(&cp, sql).await;
        }
        for sql in CONVERSION {
            run(&cp, sql).await;
        }
        let node = SimulatedOwnerNode::new().unwrap();
        node.install(cp.pool_for_test()).await.unwrap();
        Self {
            cp,
            node,
            _tmp: tmp,
        }
    }

    pub(crate) async fn request(&self) -> Result<u64, VoomError> {
        match self
            .cp
            .request_original_replacement("/Film.avi", None)
            .await?
        {
            ReplacementRequested::Check(requested) => Ok(requested.record),
            ReplacementRequested::Swap(id) => unreachable!("replacement {id} was there before"),
        }
    }

    /// A finished check that found these tracks and problems.
    pub(crate) async fn checked(&self, tracks: [&[&str]; 2], problems: &[&str]) -> u64 {
        let record = self.request().await.unwrap();
        self.finish_check(record, tracks, problems).await;
        record
    }

    async fn finish_check(&self, record: u64, tracks: [&[&str]; 2], problems: &[&str]) {
        let content = |kinds: &[&str]| {
            let streams: Vec<Value> = kinds
                .iter()
                .map(|kind| json!({"kind": kind, "frames": 9, "start_ms": 0, "end_ms": 9, "pauses_ms": 0}))
                .collect();
            json!({"stated_ms": 9, "errors": 0, "first_error": null, "streams": streams})
        };
        let result = json!({
            "problems": problems, "original": content(tracks[0]), "finished": content(tracks[1]),
        });
        finish(&self.cp, record, "succeeded", Some(result)).await;
    }

    /// An agent that finds nothing wrong, and moves and deletes what it is asked to.
    pub(crate) async fn obliging_agent(&self) {
        loop {
            let waiting: Option<i64> = sqlx::query_scalar(
                "SELECT MAX(id) FROM tickets WHERE kind LIKE '%check%' AND state = 'ready'",
            )
            .fetch_one(self.cp.pool_for_test())
            .await
            .unwrap();
            if let Some(record) = waiting {
                self.finish_check(record.unsigned_abs(), [&["video"], &["video"]], &[])
                    .await;
            }
            let open = self.poll(Vec::new()).await;
            let swaps = open.swaps.iter().map(|task| (task.swap_id, task.epoch));
            let deletions = open.deletion.iter().map(|task| (task.swap_id, task.epoch));
            for (id, epoch) in swaps.chain(deletions) {
                self.report_for(id, epoch, OriginalSwapResult::Done)
                    .await
                    .unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    pub(crate) async fn replacing(&self) -> OriginalSwapId {
        let record = self.checked([&["video"], &["video"]], &[]).await;
        self.cp.replace_checked_original(record).await.unwrap()
    }

    pub(crate) async fn open(&self) -> Vec<OriginalSwapTask> {
        self.poll(Vec::new()).await.swaps
    }

    /// The agent asks for work, and says how much space there is.
    pub(crate) async fn poll(&self, storage: Vec<StorageSpaceReport>) -> OriginalSwapsOpenOutcome {
        let request = OriginalSwapsOpenRequest {
            node_id: self.node.node_id,
            incarnation_id: self.node.incarnation_id,
            storage,
        };
        self.cp
            .remote_open_original_swaps(&self.node.token, &request)
            .await
            .unwrap()
    }

    /// `/Film.avi` was replaced on the first day of 2026.
    pub(crate) async fn replaced(&self) -> OriginalSwapInfo {
        self.replacing().await;
        let held = self.report(OriginalSwapResult::Done).await;
        assert_eq!(held.state, "held");
        let long_ago = "UPDATE original_swaps SET held_at = '2026-01-01T00:00:00Z'";
        run(&self.cp, long_ago).await;
        held
    }

    /// Reports for the only open task.
    pub(crate) async fn report(&self, result: OriginalSwapResult) -> OriginalSwapInfo {
        let task = self.open().await.pop().unwrap();
        self.report_for(task.swap_id, task.epoch, result)
            .await
            .unwrap();
        self.cp.original_swap(task.swap_id).await.unwrap()
    }

    pub(crate) async fn report_for(
        &self,
        id: OriginalSwapId,
        epoch: u64,
        result: OriginalSwapResult,
    ) -> Result<OriginalSwapReportOutcome, VoomError> {
        let report = OriginalSwapReport {
            node_id: self.node.node_id,
            incarnation_id: self.node.incarnation_id,
            epoch,
            result,
        };
        self.cp
            .remote_report_original_swap(&self.node.token, id, report)
            .await
    }

    pub(crate) async fn live(&self, version: FileVersionId) -> Vec<String> {
        let locations = self
            .cp
            .list_live_file_locations_by_version(version)
            .await
            .unwrap();
        let locator = |location: &FileLocation| {
            let (_, locator) = location.rooted_address().unwrap();
            locator.as_str().to_owned()
        };
        locations.iter().map(locator).collect()
    }

    /// The address that gives the output of a later run its folder and title.
    async fn title(&self) -> String {
        let location = self.cp.first_rooted_asset_location(ASSET).await.unwrap();
        let location = location.unwrap();
        location.rooted_address().unwrap().1.as_str().to_owned()
    }

    /// The version that a later run works on.
    pub(crate) async fn newest(&self) -> FileVersionId {
        let versions = self.cp.list_file_versions_by_asset(ASSET).await.unwrap();
        let live = versions
            .iter()
            .rfind(|version| version.retired_at.is_none());
        live.unwrap().id
    }

    /// A scan finds a file with this content.
    pub(crate) async fn scan(&self, locator: &str, content_hash: &str) {
        let now = OffsetDateTime::UNIX_EPOCH;
        let observation = ScanObservation {
            provider_relative_locator: ProviderRelativeLocator::new(locator.to_owned()).unwrap(),
            provider_object_identity: "dev=1;ino=2".to_owned(),
            size_bytes: 9,
            modified_at: now,
            stability_started_at: now,
            stability_confirmed_at: now,
            evidence: Some(ScanObservationEvidence {
                content_hash: content_hash.to_owned(),
                size_bytes: 9,
                modified_at: "1970-01-01T00:00:00Z".to_owned(),
                file_key: None,
                sidecars: Vec::new(),
                probe_snapshot: json!({"format": "scan", "streams": []}),
                hash_source: None,
            }),
        };
        let mut tx = begin_read_then_write(&self.cp.pool, "scan").await.unwrap();
        let session = (ScanSessionId(1), TEST_STORAGE_ROOT_ID);
        publish_evidence_in_tx(&self.cp, &mut tx, &[observation], session, now)
            .await
            .unwrap();
        commit_tx(tx).await.unwrap();
    }

    /// The file that is known at an address now.
    async fn asset_at(&self, locator: &str) -> Option<FileAssetId> {
        let mut tx = begin_read_only(&self.cp.pool, "address").await.unwrap();
        let locator = ProviderRelativeLocator::new(locator.to_owned()).unwrap();
        find_live_scanned_address_in_tx(&mut tx, TEST_STORAGE_ROOT_ID, &locator)
            .await
            .unwrap()
            .map(|found| found.file_asset_id)
    }

    pub(crate) async fn lock(&self) -> Result<voom_core::UseLeaseId, VoomError> {
        let lease = NewUseLease {
            kind: UseLeaseKind::ManualLock,
            scope: LeaseScope::Asset(ASSET),
            issuer_kind: IssuerKind::User,
            issuer_ref: "test".to_owned(),
            blocking_mode: BlockingMode::Blocking,
            acquired_at: self.cp.clock().now(),
            ttl: None,
        };
        self.cp.acquire_use_lease(lease).await.map(|lease| lease.id)
    }
}

fn stuck() -> OriginalSwapResult {
    OriginalSwapResult::Stuck("the share is gone".to_owned())
}

pub(crate) fn assert_refused<T: std::fmt::Debug>(
    result: Result<T, VoomError>,
    code: ErrorCode,
    why: &str,
) {
    let error = result.unwrap_err();
    assert_eq!(error.error_code(), code, "{error}");
    assert!(error.to_string().contains(why), "{error}");
}

#[tokio::test]
async fn an_original_is_replaced_and_put_back() {
    let library = Library::new().await;
    let id = library.replacing().await;

    let task = library.open().await.pop().unwrap();
    assert_eq!((task.swap_id, task.epoch), (id, 0));
    assert_eq!(task.action, OriginalSwapAction::Replace);
    assert_eq!(task.original_locator.as_str(), "Film.avi");
    assert_eq!(task.converted_locator.as_str(), "out/Film-1.mkv");
    assert_eq!(task.title_locator.as_str(), "Film.mkv");
    assert_eq!(task.original.content_hash, "blake3:synthetic-fixture-1");
    assert_eq!(task.converted.content_hash, "blake3:synthetic-fixture-2");

    let held = library.report(OriginalSwapResult::Done).await;
    assert_eq!((held.state, held.stuck), ("held", false));
    assert_eq!(held.title, PathBuf::from("/Film.mkv"));
    assert_eq!(
        held.held_original,
        PathBuf::from("/.voom-held/Film.avi.1.voom-held")
    );
    let swap = library.cp.original_swaps().latest(ASSET).await.unwrap();
    let until = swap.unwrap().held_at.unwrap() + Duration::days(30);
    assert_eq!(held.held_until, Some(format_iso8601(until)));
    assert_eq!(library.live(ORIGINAL).await, [""; 0]);
    assert_eq!(library.live(CONVERTED).await, ["Film.mkv"]);
    assert_eq!(library.newest().await, CONVERTED);
    assert_eq!(library.title().await, "Film.mkv");
    assert_eq!(library.open().await, []);
    let again = library
        .cp
        .request_original_replacement("/Film.mkv", None)
        .await;
    assert_refused(again, ErrorCode::Conflict, "was replaced already");

    // The conversion had two steps, and the file between them is still in staging. A later run
    // converted the result again.
    for sql in [
        "UPDATE file_versions SET file_asset_id = 1 WHERE id = 3",
        "UPDATE file_versions SET produced_from_version_id = 3 WHERE id = 2",
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
             produced_from_version_id, created_at) \
         VALUES (4, 1, 'blake3:4', 4, 'staged_commit', 2, '2026-01-01T00:00:00Z'), \
             (5, 2, 'blake3:5', 5, 'staged_commit', 2, '2026-01-01T00:00:00Z')",
        "UPDATE file_locations SET file_version_id = 4, provider_relative_locator = 'out/Film-2.mkv' \
         WHERE id = 3",
    ] {
        run(&library.cp, sql).await;
    }
    assert_eq!(library.newest().await, FileVersionId(4));
    for path in ["/Film.avi", "/Film.mkv"] {
        let id = library.cp.request_original_undo(path, None).await.unwrap();
        let task = library.open().await.pop().unwrap();
        assert_eq!((task.swap_id, task.epoch), (id, 1));
        assert_eq!(task.action, OriginalSwapAction::Undo);
    }
    let undone = library.report(OriginalSwapResult::Done).await;
    assert_eq!(undone.state, "undone");
    let held = PathBuf::from("/.voom-held/Film.mkv.1.new.voom-held");
    assert_eq!(undone.held_converted, Some(held));
    let swap = library.cp.original_swaps().latest(ASSET).await.unwrap();
    let until = swap.unwrap().undone_at.unwrap() + Duration::days(30);
    assert_eq!(undone.held_until, Some(format_iso8601(until)));
    assert_eq!(library.live(ORIGINAL).await, ["Film.avi"]);
    assert_eq!(library.live(CONVERTED).await, [""; 0]);
    assert_eq!(library.live(FileVersionId(4)).await, [""; 0]);
    assert_eq!(library.newest().await, ORIGINAL);
    assert_eq!(library.title().await, "Film.avi");
    // Version 5 is audio that was extracted from the converted file.
    let audio = library.cp.list_file_versions_by_asset(FileAssetId(2));
    let audio = audio.await.unwrap();
    assert_eq!((audio[0].id.0, audio[0].retired_at), (5, None));

    let versions = [ORIGINAL, CONVERTED];
    let planned = library.cp.kept_originals_for_planning(&versions, None);
    let planned = planned.await.unwrap();
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0].file_version_id, ORIGINAL);
    assert_eq!(planned[0].settings, None);
    let retest = library
        .cp
        .kept_originals_for_planning(&versions, Some(JobId(1)));
    assert_eq!(retest.await.unwrap(), []);

    let subject = ExplainSubject::Path {
        path: "/Film.avi".to_owned(),
        root: None,
    };
    let explained = library.cp.explain_file(&subject).await.unwrap();
    assert_eq!(explained.replacements, std::slice::from_ref(&undone));
    assert_eq!(library.cp.list_original_swaps().await.unwrap(), [undone]);
}

#[tokio::test]
async fn files_in_use_are_not_moved() {
    let library = Library::new().await;
    let cases = [
        (
            "UPDATE library_roots SET hold_originals_days = NULL",
            "UPDATE library_roots SET hold_originals_days = 30",
            ErrorCode::ConfigInvalid,
            "--hold-originals-days",
        ),
        (
            "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
             VALUES (5, 'k', 'open', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            "UPDATE jobs SET state = 'succeeded' WHERE id = 5",
            ErrorCode::Conflict,
            "job 5 still works",
        ),
        (
            "UPDATE tickets SET state = 'ready'",
            "UPDATE tickets SET state = 'succeeded'",
            ErrorCode::Conflict,
            "record 1 still works",
        ),
        (
            "UPDATE file_locations SET provider_relative_locator = 'Film.mkv' WHERE id = 3",
            "UPDATE file_locations SET provider_relative_locator = 'x' WHERE id = 3",
            ErrorCode::Conflict,
            "another file is already at Film.mkv",
        ),
    ];
    let record = library.checked([&["video"], &["video"]], &[]).await;
    for (sql, revert, code, why) in cases {
        run(&library.cp, sql).await;
        if sql.starts_with("INSERT INTO jobs") {
            let start = "INSERT INTO workflow_file_run_starts VALUES (5, 'b', 1, 0)";
            run(&library.cp, start).await;
        }
        assert_refused(library.request().await, code, why);
        if !sql.starts_with("UPDATE tickets") {
            assert_refused(library.cp.replace_checked_original(record).await, code, why);
        }
        run(&library.cp, revert).await;
    }

    let lock = library.lock().await.unwrap();
    let locked = library.request().await;
    assert_refused(locked, ErrorCode::BlockedByUseLease, "use lease");
    let released = library.cp.release_use_lease(
        lock,
        UseLeaseReleaseReason::Released,
        library.cp.clock().now(),
    );
    released.await.unwrap();

    let scan = library
        .cp
        .request_scan_session(TEST_STORAGE_ROOT_ID, 60)
        .await
        .unwrap();
    let scanned = library.request().await;
    assert_refused(scanned, ErrorCode::Conflict, "is being scanned");
    run(&library.cp, "DELETE FROM scan_sessions").await;
    assert_eq!(scan.storage_root_id, TEST_STORAGE_ROOT_ID);
    library.cp.replace_checked_original(record).await.unwrap();
}

#[tokio::test]
async fn while_files_are_moved_nobody_locks_or_scans_them() {
    let library = Library::new().await;
    library.replacing().await;
    let scan = || library.cp.request_scan_session(TEST_STORAGE_ROOT_ID, 60);
    assert_refused(library.lock().await, ErrorCode::Conflict, "replacement 1");
    assert_refused(scan().await, ErrorCode::Conflict, "replacement 1");
    let undo = library.cp.request_original_undo("/Film.avi", None).await;
    assert_refused(undo, ErrorCode::Conflict, "is being replaced");

    library.report(stuck()).await;
    assert_refused(library.lock().await, ErrorCode::Conflict, "replacement 1");
    scan().await.unwrap();
}

#[tokio::test]
async fn a_converted_file_with_a_fault_does_not_replace_its_original() {
    let library = Library::new().await;
    let same: [&[&str]; 2] = [&["video"], &["video"]];
    let fewer: [&[&str]; 2] = [
        &["video", "audio", "audio", "subtitle"],
        &["video", "audio", "subtitle"],
    ];
    let no_subtitles: [&[&str]; 2] = [&["video", "subtitle"], &["video"]];
    for (tracks, problems, why) in [
        (same, vec!["no audio"], "did not pass its check: no audio"),
        (fewer, vec![], "has 1 audio tracks, the original has 2"),
        (
            no_subtitles,
            vec![],
            "has 0 subtitle tracks, the original has 1",
        ),
    ] {
        let record = library.checked(tracks, &problems).await;
        let refused = library.cp.replace_checked_original(record).await;
        assert_refused(refused, ErrorCode::Conflict, why);
    }
    let unfinished = library.request().await.unwrap();
    let refused = library.cp.replace_checked_original(unfinished).await;
    assert_refused(refused, ErrorCode::Conflict, "has not finished");
    finish(&library.cp, unfinished, "failed", None).await;

    // A step of another conversion chose tracks. That says nothing about this file.
    let record = library.checked(fewer, &[]).await;
    run(
        &library.cp,
        "INSERT INTO tickets (id, kind, state, payload, next_eligible_at, created_at, \
             state_changed_at) \
         VALUES (90, 'synthetic.workflow.operation.remux', 'succeeded', \
             '{\"rendered_payload\": {\"source_file_version_id\": 1}}', \
             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .await;
    let other = "UPDATE workflow_file_phase_summaries SET ticket_ids = '[91]'";
    run(&library.cp, other).await;
    let row = "INSERT INTO workflow_file_phase_summaries (id, job_id, phase_ordinal, branch_id, \
             ticket_ids, produced_file_version_id, produced_file_location_id, \
             reprobe_snapshot_id, outcome, created_at) \
         VALUES (91, 90, 1, 'other', '[90]', 3, 3, 90, 'committed', '2026-01-01T00:00:00Z')";
    run(&library.cp, row).await;
    let refused = library.cp.replace_checked_original(record).await;
    assert_refused(refused, ErrorCode::Conflict, "no step chose which tracks");

    // The first of two steps chose the tracks.
    for sql in [
        "UPDATE file_versions SET file_asset_id = 1 WHERE id = 3",
        "UPDATE file_versions SET produced_from_version_id = 3 WHERE id = 2",
    ] {
        run(&library.cp, sql).await;
    }
    library.cp.replace_checked_original(record).await.unwrap();
}

/// A phase that failed leaves the file that the phases before it made.
#[tokio::test]
async fn only_the_result_of_a_whole_job_replaces_an_original() {
    let library = Library::new().await;
    let record = library.checked([&["video"], &["video"]], &[]).await;
    let blocked = "INSERT INTO workflow_file_phase_summaries (id, job_id, phase_ordinal, \
             branch_id, ticket_ids, outcome, created_at) \
         VALUES (91, 90, 1, 'film', '[]', 'blocked', '2026-01-01T00:00:00Z')";
    // Another film of the job has ended and does not count for this one.
    for sql in [
        "INSERT INTO workflow_file_run_starts VALUES (90, 'other', 3, 0)",
        "INSERT INTO workflow_file_progress VALUES (90, 'other', 2, 1, 'terminal', 2, \
         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO workflow_file_phase_summaries (id, job_id, phase_ordinal, branch_id, \
             ticket_ids, outcome, created_at) \
         VALUES (94, 90, 1, 'other', '[]', 'blocked', '2026-01-01T00:00:00Z')",
    ] {
        run(&library.cp, sql).await;
    }
    for (sql, revert) in [
        (
            blocked,
            "DELETE FROM workflow_file_phase_summaries WHERE id = 91",
        ),
        (
            "UPDATE workflow_file_progress SET state = 'active', terminal_at = NULL \
             WHERE branch_id = 'film'",
            "UPDATE workflow_file_progress SET state = 'terminal', terminal_at = admitted_at",
        ),
        (
            "UPDATE workflow_file_progress SET next_phase_ordinal = 0 WHERE branch_id = 'film'",
            "UPDATE workflow_file_progress SET next_phase_ordinal = 1",
        ),
        (
            "UPDATE workflow_file_phase_summaries SET produced_file_version_id = 3 WHERE id = 90",
            "UPDATE workflow_file_phase_summaries SET produced_file_version_id = 2 WHERE id = 90",
        ),
        (
            "INSERT INTO workflow_file_phase_summaries (id, job_id, phase_ordinal, branch_id, \
                 ticket_ids, produced_file_version_id, produced_file_location_id, \
                 reprobe_snapshot_id, outcome, created_at) \
             SELECT 91, 90, phase_ordinal + 1, branch_id, ticket_ids, 3, \
                 produced_file_location_id, reprobe_snapshot_id, outcome, created_at \
             FROM workflow_file_phase_summaries WHERE id = 90",
            "DELETE FROM workflow_file_phase_summaries WHERE id = 91",
        ),
    ] {
        run(&library.cp, sql).await;
        assert_refused(
            library.request().await,
            ErrorCode::Conflict,
            "is not a finished file",
        );
        let refused = library.cp.replace_checked_original(record).await;
        assert_refused(refused, ErrorCode::Conflict, "is not a finished file");
        run(&library.cp, revert).await;
    }

    // #1355: a new run found the half-converted file, had nothing to do and checked it.
    for sql in [
        blocked,
        "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
         VALUES (91, 'k', 'succeeded', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO workflow_file_run_starts VALUES (91, 'film', 2, 0)",
        "INSERT INTO workflow_file_progress VALUES (91, 'film', 1, 1, 'terminal', 2, \
         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO artifact_handles (id, privacy_class, durability_class, allowed_access_modes, \
             mutability, created_at) \
         VALUES (92, 'p', 'd', '[]', 'immutable', '2026-01-01T00:00:00Z')",
        "INSERT INTO artifact_locations (id, artifact_handle_id, kind, value, observed_at) \
         VALUES (92, 92, 'local_path', '/out/Film-1.mkv', '2026-01-01T00:00:00Z')",
        "INSERT INTO artifact_verifications (id, artifact_handle_id, artifact_location_id, path, \
             worker_id, status, expected_size_bytes, expected_checksum, observed_size_bytes, \
             observed_checksum, report, started_at, finished_at) \
         SELECT 92, 92, 92, '/out/Film-1.mkv', MIN(id), 'succeeded', 1, 'c', 1, 'c', '{}', \
             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM workers",
        "INSERT INTO workflow_file_phase_summaries (id, job_id, phase_ordinal, branch_id, \
             ticket_ids, produced_file_version_id, produced_file_location_id, \
             artifact_handle_id, artifact_verification_id, reprobe_snapshot_id, outcome, \
             created_at) \
         VALUES (92, 91, 1, 'film', '[91]', 2, 2, 92, 92, 90, 'verified', \
             '2026-01-01T00:00:00Z')",
    ] {
        run(&library.cp, sql).await;
    }
    let refused = library.cp.replace_checked_original(record).await;
    assert_refused(refused, ErrorCode::Conflict, "is not a finished file");

    // Job 90 was interrupted before it ended instead. A resume of it has its rows.
    for sql in [
        "DELETE FROM workflow_file_phase_summaries WHERE id = 91",
        "UPDATE workflow_file_progress SET state = 'active', terminal_at = NULL \
         WHERE job_id = 90 AND branch_id = 'film'",
    ] {
        run(&library.cp, sql).await;
    }
    let refused = library.cp.replace_checked_original(record).await;
    assert_refused(refused, ErrorCode::Conflict, "is not a finished file");
    let copied = "INSERT INTO workflow_file_phase_summaries (id, job_id, phase_ordinal, branch_id, \
             ticket_ids, produced_file_version_id, produced_file_location_id, \
             reprobe_snapshot_id, outcome, created_at) \
         SELECT 93, 91, 0, branch_id, ticket_ids, produced_file_version_id, \
             produced_file_location_id, reprobe_snapshot_id, outcome, created_at \
         FROM workflow_file_phase_summaries WHERE id = 90";
    run(&library.cp, copied).await;
    // What stopped job 90 does not count for the job that finished the file.
    run(&library.cp, blocked).await;
    library.cp.replace_checked_original(record).await.unwrap();
}

#[tokio::test]
async fn a_refusal_of_the_agent_is_kept_and_another_try_is_allowed() {
    let library = Library::new().await;
    let id = library.replacing().await;
    let two_names = OriginalSwapResult::Unchanged("two names".to_owned());
    let refused = library.report(two_names).await;
    assert_eq!(
        (refused.state, refused.reason.as_deref()),
        ("refused", Some("two names"))
    );
    assert_eq!(library.live(ORIGINAL).await, ["Film.avi"]);
    assert_eq!(library.live(CONVERTED).await, ["out/Film-1.mkv"]);
    let undo = library.cp.request_original_undo("/Film.avi", None).await;
    assert_refused(undo, ErrorCode::NotFound, "no original is held");

    let second = library.replacing().await;
    assert_ne!(second, id);
    // An answer to the first one comes late.
    library
        .report_for(id, 0, OriginalSwapResult::Done)
        .await
        .unwrap();
    assert_eq!(library.open().await.len(), 1);
    assert_eq!(library.live(ORIGINAL).await, ["Film.avi"]);
}

#[tokio::test]
async fn a_run_leaves_a_stuck_replacement_of_another_job_alone() {
    let library = Library::new().await;
    library.replacing().await;
    library.report(stuck()).await;
    let mut tx = begin_read_only(&library.cp.pool, "file").await.unwrap();
    for (made, is_found) in [(&[ORIGINAL], false), (&[CONVERTED], true)] {
        let file = library
            .cp
            .file_to_replace_in_tx(&mut tx, ASSET, Some(made))
            .await
            .unwrap();
        assert_eq!(file.is_some(), is_found);
    }
}

#[tokio::test]
async fn a_stuck_replacement_waits_until_somebody_asks() {
    let library = Library::new().await;
    let id = library.replacing().await;
    let info = library.report(stuck()).await;
    assert_eq!((info.state, info.stuck), ("replacing", true));
    assert_eq!(library.open().await, []);

    let requested = library
        .cp
        .request_original_replacement("/Film.avi", None)
        .await
        .unwrap();
    assert_eq!(requested, ReplacementRequested::Swap(id));
    let late = library
        .report_for(id, 0, OriginalSwapResult::Done)
        .await
        .unwrap();
    assert_eq!(late.swap_id, id);
    assert_eq!(library.open().await[0].epoch, 1);
    library.report(stuck()).await;

    // Undone from there, the converted file is still where it was delivered.
    library
        .cp
        .request_original_undo("/Film.avi", None)
        .await
        .unwrap();
    let info = library
        .report(OriginalSwapResult::Unchanged("no".to_owned()))
        .await;
    assert_eq!((info.state, info.stuck), ("replacing", true));
    library
        .cp
        .request_original_undo("/Film.avi", None)
        .await
        .unwrap();
    let info = library.report(OriginalSwapResult::Done).await;
    assert_eq!((info.state, info.stuck), ("undone", false));
    assert_eq!(library.live(ORIGINAL).await, ["Film.avi"]);
    assert_eq!(library.live(CONVERTED).await, [""; 0]);
    // Later runs work on the original, and a scan takes in what stayed as a file of its own.
    assert_eq!(library.newest().await, ORIGINAL);
    let content = "blake3:synthetic-fixture-2";
    library.scan("out/Film-1.mkv", content).await;
    let left = library.asset_at("out/Film-1.mkv").await;
    assert!(left.is_some_and(|asset| asset != ASSET), "{left:?}");
    assert_eq!(library.newest().await, ORIGINAL);
    let again = library.request().await;
    assert_refused(again, ErrorCode::NotFound, "no file made from");
}

#[tokio::test]
async fn two_commands_that_waited_for_one_check_replace_once() {
    let library = Library::new().await;
    let id = library.replacing().await;
    let swap = library.cp.original_swaps().latest(ASSET).await.unwrap();
    let record = swap.unwrap().check_ticket_id.0;
    let again = library.cp.replace_checked_original(record).await.unwrap();
    assert_eq!(again, id);
    library.report(OriginalSwapResult::Done).await;
    let again = library.cp.replace_checked_original(record).await.unwrap();
    assert_eq!(again, id);

    // The replacement came from another check.
    let sql = "INSERT INTO tickets (id, job_id, kind, state, priority, payload, result, \
               next_eligible_at, created_at, state_changed_at) \
               SELECT 91, job_id, kind, state, priority, payload, result, next_eligible_at, \
               created_at, state_changed_at FROM tickets WHERE id = 1";
    run(&library.cp, sql).await;
    let other = library.cp.replace_checked_original(91).await;
    assert_refused(other, ErrorCode::Conflict, "or was replaced already");
}

#[tokio::test]
async fn a_new_file_at_the_place_of_a_replaced_one_is_a_file_of_its_own() {
    let library = Library::new().await;
    library.replacing().await;
    library.report(OriginalSwapResult::Done).await;
    library.scan("Film.avi", "blake3:new").await;
    assert_ne!(library.asset_at("Film.avi").await, Some(ASSET));

    let request = |path: &'static str| library.cp.request_original_replacement(path, None);
    let new = request("/Film.avi").await;
    assert_refused(new, ErrorCode::NotFound, "no file made from");
    let undo = library.cp.request_original_undo("/Film.avi", None).await;
    assert_refused(undo, ErrorCode::Conflict, "move the new file away");
    let old = request("/Film.mkv").await;
    assert_refused(old, ErrorCode::Conflict, "was replaced already");
    let undo = library.cp.request_original_undo("/Film.mkv", None).await;
    undo.unwrap();
}

#[tokio::test]
async fn a_stuck_replacement_is_not_repeated_when_a_new_one_would_be_refused() {
    let library = Library::new().await;
    library.replacing().await;
    library.report(stuck()).await;
    let repeat = || library.cp.request_original_replacement("/Film.avi", None);
    let off = "UPDATE library_roots SET hold_originals_days = NULL";
    run(&library.cp, off).await;
    let refused = repeat().await;
    assert_refused(refused, ErrorCode::ConfigInvalid, "--hold-originals-days");
    let on = "UPDATE library_roots SET hold_originals_days = 30";
    run(&library.cp, on).await;
    library
        .cp
        .request_scan_session(TEST_STORAGE_ROOT_ID, 60)
        .await
        .unwrap();
    assert_refused(repeat().await, ErrorCode::Conflict, "is being scanned");
    let undo = library.cp.request_original_undo("/Film.avi", None).await;
    assert_refused(undo, ErrorCode::Conflict, "is being scanned");
    assert_eq!(library.open().await, []);
}

#[tokio::test]
async fn an_undo_that_changed_nothing_leaves_the_original_held() {
    let library = Library::new().await;
    library.replacing().await;
    let held = library.report(OriginalSwapResult::Done).await;
    let undo = || library.cp.request_original_undo("/Film.avi", None);
    undo().await.unwrap();
    let info = library
        .report(OriginalSwapResult::Unchanged("a new file".to_owned()))
        .await;
    assert_eq!(
        (info.state, info.stuck, info.reason.as_deref()),
        ("held", false, Some("a new file"))
    );
    assert_eq!(info.held_until, held.held_until);
    undo().await.unwrap();
    assert_eq!(library.report(stuck()).await.state, "undoing");
    undo().await.unwrap();
    let info = library.report(OriginalSwapResult::Done).await;
    assert_eq!(info.state, "undone");
}

#[tokio::test]
async fn only_the_owner_of_the_files_reports() {
    let library = Library::new().await;
    let id = library.replacing().await;
    let foreign = SecretString::from("voom-node-v1.other".to_owned());
    let request = OriginalSwapsOpenRequest {
        node_id: library.node.node_id,
        incarnation_id: library.node.incarnation_id,
        storage: Vec::new(),
    };
    let opened = library.cp.remote_open_original_swaps(&foreign, &request);
    assert!(opened.await.is_err());

    run(
        &library.cp,
        "INSERT INTO nodes SELECT 7, 'other', kind, status, registered_at, last_seen_at, \
             retired_at, heartbeat_ttl_seconds, 'other', auth_token_hint, metadata, epoch, \
             NULL FROM nodes WHERE id = 9000001",
    )
    .await;
    run(&library.cp, "UPDATE library_roots SET owner_node_id = 7").await;
    let reported = library.report_for(id, 0, OriginalSwapResult::Done).await;
    assert_refused(reported, ErrorCode::Conflict, "does not own");
    assert_eq!(library.open().await, []);
}

#[tokio::test]
async fn a_job_names_the_files_to_replace_and_to_put_back() {
    let library = Library::new().await;
    for sql in [
        "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
         VALUES (5, 'k', 'succeeded', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO workflow_file_run_starts VALUES (5, 'a', 1, 0), (5, 'b', 3, 0)",
        // An original without a converted file.
        "UPDATE file_versions SET produced_by = 'ingest', produced_from_version_id = NULL \
         WHERE id = 3",
    ] {
        run(&library.cp, sql).await;
    }
    let job = JobId(5);
    let to_replace = || on_one_connection(&library.cp, library.cp.job_files_to_replace(job));
    let to_undo = || on_one_connection(&library.cp, library.cp.job_files_to_undo(job));
    let file = |path: &str| (path.to_owned(), TEST_STORAGE_ROOT_ID);

    assert_eq!(to_replace().await.unwrap(), [file("/out/Film-1.mkv")]);
    assert_eq!(to_undo().await.unwrap(), []);
    library.replacing().await;
    library.report(stuck()).await;
    assert_eq!(to_replace().await.unwrap(), [file("/Film.avi")]);
    library
        .cp
        .request_original_replacement("/Film.avi", None)
        .await
        .unwrap();
    library.report(OriginalSwapResult::Done).await;
    assert_eq!(to_replace().await.unwrap(), []);
    assert_eq!(to_undo().await.unwrap(), [file("/Film.avi")]);
    library
        .cp
        .request_original_undo("/Film.avi", None)
        .await
        .unwrap();
    library.report(OriginalSwapResult::Done).await;
    assert_eq!(to_undo().await.unwrap(), []);
    let put_back = to_replace().await.unwrap();
    assert_eq!(put_back, [file("/Film.avi")]);
    let action = OriginalMove::Replace;
    let refused = library.cp.move_originals(put_back, action).await;
    let error = refused[0].error.as_ref().unwrap();
    assert_eq!(error.code, "NOT_FOUND");
    assert!(
        error.message.contains("replacement 1 was undone") && error.message.contains("--retest"),
        "{error:?}"
    );
    // The original is gone, and another file has its name.
    for sql in [
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE file_version_id = 1",
        "UPDATE file_locations SET provider_relative_locator = 'Film.avi' WHERE id = 3",
    ] {
        run(&library.cp, sql).await;
    }
    assert_eq!(to_replace().await.unwrap(), []);
    let unknown = library.cp.job_files_to_undo(JobId(6)).await;
    assert_refused(unknown, ErrorCode::NotFound, "job 6");
}

#[tokio::test]
async fn one_file_that_cannot_be_moved_does_not_stop_the_others() {
    let library = Library::new().await;
    let files = ["/absent.mkv", "/Film.avi"].map(|path| (path.to_owned(), TEST_STORAGE_ROOT_ID));

    for (action, state) in [
        (OriginalMove::Replace, "held"),
        (OriginalMove::Undo, "undone"),
    ] {
        let moved = tokio::select! {
            moved = library.cp.move_originals(files.to_vec(), action) => moved,
            () = library.obliging_agent() => unreachable!("the agent never stops"),
        };
        let [absent, film] = moved.as_slice() else {
            unreachable!("two files were given: {moved:?}");
        };
        assert_eq!(absent.error.as_ref().unwrap().code, "NOT_FOUND");
        assert_eq!(absent.replacement, None);
        assert_eq!(film.error, None);
        assert_eq!(film.replacement.as_ref().unwrap().state, state);
    }
}

#[tokio::test]
async fn an_undo_is_refused_while_another_file_has_the_title() {
    let library = Library::new().await;
    library.replacing().await;
    library.report(OriginalSwapResult::Done).await;
    // Somebody deleted the converted file, and put another one there.
    let gone = "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 2";
    run(&library.cp, gone).await;
    library.scan("Film.mkv", "blake3:new").await;
    assert_ne!(library.asset_at("Film.mkv").await, Some(ASSET));
    let undo = library.cp.request_original_undo("/Film.avi", None).await;
    assert_refused(
        undo,
        ErrorCode::Conflict,
        "another file is already at Film.mkv",
    );
}
