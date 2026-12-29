use time::Duration;
use voom_core::ErrorCode;
use voom_core::ids::OriginalSwapId;
use voom_core::quality_score::QualityLimit;
use voom_policy::CompiledScoreVideoOperation;
use voom_store::repo::issues::IssueFilter;

use super::*;
use crate::cases::media::check_original::tests::{finish, run};
use crate::cases::media::original_swaps::tests::{
    ASSET, CONVERTED, Library, ORIGINAL, assert_refused,
};
use crate::cases::media::quality_in_run::tests::scoring;
use crate::cases::media::score_quality::tests::{scoring_worker, store, video};

const LIMITS: &str = "require vmaf.average >= 93\nrequire banding.added <= 2\nrecord xpsnr";
const FILM: &str = "/Film.avi";
const OPEN_JOB_91: &str = "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
     VALUES (91, 'k', 'open', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')";

impl ControlPlane {
    pub(crate) async fn settle_quality_check(&self, ticket: u64) {
        let mut tx = begin_read_then_write(&self.pool, "test").await.unwrap();
        self.settle_quality_check_in_tx(&mut tx, TicketId(ticket))
            .await
            .unwrap();
        commit_tx(tx).await.unwrap();
    }
}

impl Library {
    /// The policy that converted `/Film.avi` has limits. One worker has VMAF and another banding.
    async fn with_limits(on_low: &str) -> Self {
        let library = Self::new().await;
        let cp = &library.cp;
        let source = scoring(&format!("{LIMITS}\non_low: {on_low}"));
        let policy = cp.create_policy_document("p", &source).await.unwrap();
        sqlx::query("UPDATE jobs SET policy_version_id = ? WHERE id = 90")
            .bind(i64::try_from(policy.version.id.0).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
        for version in [1, 2] {
            video(cp, version, 480, false.into()).await;
        }
        scoring_worker(cp, 5, &["vmaf"]).await;
        scoring_worker(cp, 6, &["banding"]).await;
        library
    }

    async fn converted(&self) -> String {
        format!("/{}", self.live(CONVERTED).await[0])
    }

    /// Nothing stops a replacement now.
    async fn replaceable(&self) {
        self.checked([&["video"], &["video"]], &[]).await;
    }

    async fn requested(&self) -> QualityCheck {
        let path = self.converted().await;
        let check = self.cp.request_quality_check(&path, None, &[]).await;
        self.cp.quality_check(check.unwrap()).await.unwrap()
    }

    /// The ticket of a scorer of the newest check.
    async fn ticket(&self, scorer: &str) -> u64 {
        let ticket: i64 = sqlx::query_scalar(
            "SELECT ticket_id FROM quality_check_scorers WHERE scorer = ? \
             ORDER BY check_id DESC LIMIT 1",
        )
        .bind(scorer)
        .fetch_one(self.cp.pool_for_test())
        .await
        .unwrap();
        ticket.unsigned_abs()
    }

    async fn score(&self, scorer: &str, value: i64) {
        let ticket = self.ticket(scorer).await;
        store(&self.cp, ticket, scorer, value).await;
        self.cp.settle_quality_check(ticket).await;
    }

    /// A new check with this VMAF score and no banding.
    async fn scored(&self, vmaf: i64) -> QualityCheck {
        let check = self.requested().await.check;
        self.score("vmaf", vmaf).await;
        self.score("banding", 0).await;
        self.cp.quality_check(check).await.unwrap()
    }

    /// The scorer of the newest check fails for good.
    async fn fail(&self, scorer: &str, reason: &str) {
        let cp = &self.cp;
        let id = TicketId(self.ticket(scorer).await);
        let mut tx = begin_read_then_write(&cp.pool, "test").await.unwrap();
        let ticket = cp.tickets().get_in_tx(&mut tx, id).await.unwrap().unwrap();
        let class = FailureClass::WorkerCrash;
        let now = cp.clock().now();
        cp.fail_new_ready_ticket_in_tx(&mut tx, &ticket, class, reason, now)
            .await
            .unwrap();
        commit_tx(tx).await.unwrap();
    }

    /// Another policy, without `score video`, makes version 4 from the converted file.
    async fn converted_again(&self) {
        for sql in [
            "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
                 produced_from_version_id, created_at) \
             VALUES (4, 1, 'blake3:4', 4, 'staged_commit', 2, '2026-01-01T00:00:00Z')",
            "UPDATE file_locations SET file_version_id = 4, \
                 provider_relative_locator = 'out/Film-2.mkv' WHERE id = 3",
            "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
             VALUES (91, 'k', 'succeeded', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            "INSERT INTO workflow_file_run_starts VALUES (91, 'film', 2, 0)",
            "INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) \
             VALUES (991, 4, '2026-01-01T00:00:00Z', '{}')",
            "INSERT INTO workflow_file_progress VALUES (91, 'film', 4, 1, 'terminal', 1, \
             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            "INSERT INTO workflow_file_phase_summaries (id, job_id, phase_ordinal, branch_id, \
                 ticket_ids, produced_file_version_id, produced_file_location_id, \
                 reprobe_snapshot_id, outcome, created_at) \
             VALUES (91, 91, 0, 'film', '[90]', 4, 3, 991, 'committed', '2026-01-01T00:00:00Z')",
        ] {
            run(&self.cp, sql).await;
        }
    }

    async fn open_issues(&self) -> Vec<String> {
        let issues = self.cp.issues();
        let listed = issues.list_issues(&IssueFilter::default(), None, 100).await;
        let mut open = Vec::new();
        for issue in listed.unwrap().items {
            if issue.resolved_at.is_none() {
                open.push(format!("{}\n{}", issue.title, issue.body));
            }
        }
        open
    }
}

#[tokio::test]
async fn a_check_on_request_uses_the_limits_of_the_policy_that_made_the_file() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;

    // The scorers with a limit are asked too.
    let named = ["vmaf".to_owned()];
    let check = cp.request_quality_check(FILM, None, &named).await.unwrap();

    let check = cp.quality_check(check).await.unwrap();
    let limits: Vec<_> = check.limits.iter().map(ToString::to_string).collect();
    assert_eq!(limits, ["vmaf.average >= 93", "banding.added <= 2"]);
    assert!(check.needs_review);
    let scorers: Vec<_> = check.scorers.iter().map(|s| s.scorer.as_str()).collect();
    assert_eq!(scorers, ["banding", "vmaf"]);

    library.score("vmaf", 9300).await;
    assert_eq!(cp.quality_check(check.check).await.unwrap().verdict, None);
    library.score("banding", 200).await;
    let check = cp.quality_check(check.check).await.unwrap();
    assert_eq!(check.verdict, Some(QualityVerdict::Passed));
    assert_eq!(
        (check.missed.len(), check.advice, check.decision),
        (0, None, None)
    );
    assert_eq!(library.open_issues().await, [""; 0]);
    assert_eq!(cp.low_quality_of_job(JobId(90)).await.unwrap(), []);
    library.replaceable().await;
}

#[tokio::test]
async fn a_file_without_limits_gets_no_verdict() {
    let library = Library::with_limits("review").await;
    run(&library.cp, "UPDATE jobs SET policy_version_id = NULL").await;

    let check = library.scored(100).await;

    assert_eq!((check.verdict, check.limits.len()), (None, 0));
    assert_refused(
        library.cp.accept_quality(FILM, None).await,
        ErrorCode::NotFound,
        "no quality check with limits",
    );
    library.replaceable().await;
}

#[tokio::test]
async fn a_low_file_replaces_its_original_only_when_it_is_accepted() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    let refused = async |why| assert_refused(library.request().await, ErrorCode::Conflict, why);
    refused("the quality of /out/Film-1.mkv is not known").await;
    let check = library.requested().await.check;
    refused("is not finished").await;
    run(cp, "UPDATE tickets SET state = 'leased'").await;
    assert_refused(
        cp.accept_quality(FILM, None).await,
        ErrorCode::Conflict,
        "is not finished",
    );

    library.score("vmaf", 9000).await;
    library.score("banding", 0).await;

    let check = cp.quality_check(check).await.unwrap();
    assert_eq!(check.verdict, Some(QualityVerdict::Low));
    let missed = "vmaf.average is 90, wanted at least 93";
    assert_eq!(check.missed, [missed]);
    assert!(check.advice.as_ref().unwrap().contains("quality reject"));
    let issue = format!("Low quality: {FILM}\n{missed}");
    assert_eq!(library.open_issues().await, [issue.as_str()]);
    assert_eq!(cp.low_quality_of_job(JobId(90)).await.unwrap(), [check]);
    refused("did not pass its quality limits: vmaf.average is 90").await;

    let accepted = cp.accept_quality(FILM, None).await.unwrap();

    assert_eq!(accepted.advice, None);
    assert!(accepted.decision.unwrap().accepted);
    assert_eq!(library.open_issues().await, [""; 0]);
    assert_eq!(cp.low_quality_of_job(JobId(90)).await.unwrap(), []);
    library.replaceable().await;
    // A new check needs a new decision.
    library.scored(9000).await;
    refused("did not pass").await;
    assert_eq!(library.open_issues().await, [issue]);
    // One that passes closes the issue.
    library.scored(9500).await;
    assert_eq!(library.open_issues().await, [""; 0]);
    library.replaceable().await;
}

#[tokio::test]
async fn a_policy_that_only_reports_stops_no_replacement() {
    let library = Library::with_limits("report").await;
    library.replaceable().await;
    let check = library.scored(9000).await;
    assert_eq!(check.verdict, Some(QualityVerdict::Low));
    assert_eq!(library.open_issues().await.len(), 1);
    assert_eq!(
        library.cp.low_quality_of_job(JobId(90)).await.unwrap(),
        [check]
    );
    library.replaceable().await;
}

#[tokio::test]
async fn a_failed_scorer_never_counts_as_passed() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.requested().await;
    library.score("vmaf", 9500).await;
    library.fail("banding", "the scorer crashed").await;

    let listed = async |verdict| {
        let found = cp.list_quality_checks(None, &[], Some(verdict)).await;
        found.unwrap()
    };
    let checks = listed(QualityVerdict::NotScored).await;
    assert_eq!(
        checks[0].missed,
        ["banding.added has no value: the scorer crashed"]
    );
    assert_eq!(listed(QualityVerdict::Low).await, []);
    let missed = format!("Low quality: {FILM}\n{}", checks[0].missed[0]);
    let issues = library.open_issues().await;
    assert!(issues.contains(&missed), "{issues:?}");
    let refused = library.request().await;
    assert_refused(refused, ErrorCode::Conflict, "banding.added has no value");

    // A limit that is known to be missed tells more.
    library.requested().await;
    library.score("vmaf", 9000).await;
    library.fail("banding", "the scorer crashed").await;
    assert_eq!(listed(QualityVerdict::Low).await[0].missed.len(), 2);
    assert_eq!(listed(QualityVerdict::NotScored).await, []);
}

#[tokio::test]
async fn a_rejected_file_leaves_its_original_alone() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    assert_refused(
        cp.reject_quality(FILM, None).await,
        ErrorCode::NotFound,
        "was not scored",
    );
    library.requested().await;
    run(cp, "UPDATE tickets SET state = 'leased'").await;
    let in_use = cp.reject_quality(FILM, None).await;
    assert_refused(in_use, ErrorCode::Conflict, "still works on this file");
    for scorer in ["vmaf", "banding"] {
        finish(cp, library.ticket(scorer).await, "failed", None).await;
    }
    library.scored(9000).await;
    assert_eq!(library.open_issues().await.len(), 1);

    let rejected = cp.reject_quality(FILM, None).await.unwrap();

    // The converted file stays on the disk, so its path is told.
    assert_eq!(rejected.path.as_deref(), Some("/out/Film-1.mkv"));
    assert!(!rejected.decision.unwrap().accepted);
    assert_eq!(library.newest().await, ORIGINAL);
    assert_eq!(library.live(ORIGINAL).await, ["Film.avi"]);
    assert_eq!(library.live(CONVERTED).await, [""; 0]);
    assert_eq!(library.open_issues().await, [""; 0]);
    let kept = cp.kept_originals_for_planning(&[ORIGINAL], None).await;
    let kept = kept.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        (kept[0].file_version_id, &kept[0].settings),
        (ORIGINAL, &None)
    );
    let reason = &kept[0].reason;
    assert!(
        reason.contains("the converted file was rejected on"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_file_that_has_replaced_its_original_is_not_rejected() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9500).await;
    let id = library.replaced().await.replacement;

    let check = library.scored(9000).await;

    let advice = check.advice.unwrap();
    assert!(advice.contains("voom original undo"), "{advice}");
    let path = library.converted().await;
    // The original has no path of its own now.
    let issue = &library.open_issues().await[0];
    assert!(issue.starts_with("Low quality: /Film.mkv\n"), "{issue}");
    let refused = cp.reject_quality(&path, None).await;
    assert_refused(refused, ErrorCode::Conflict, "was replaced already");
    // The original is needed until the user has decided.
    run(cp, "UPDATE library_roots SET hold_originals_days = 1").await;
    let id = OriginalSwapId(id);
    assert_eq!(cp.request_due_deletions(Duration::DAY).await.unwrap(), [id]);
    assert_eq!(library.poll(Vec::new()).await.deletion, None);
    let held = cp.original_swap(id).await.unwrap();
    assert!(!held.deletion_requested);
    let reason = held.reason.unwrap();
    assert!(reason.contains("did not pass quality check"), "{reason}");
    cp.accept_quality(&path, None).await.unwrap();
    cp.request_due_deletions(Duration::ZERO).await.unwrap();
    let deletion = library.poll(Vec::new()).await.deletion;
    assert_eq!(deletion.map(|deletion| deletion.swap_id), Some(id));
}

#[tokio::test]
async fn an_undo_closes_the_issue_and_a_lost_original_cannot_be_kept() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9500).await;
    library.replaced().await;
    library.scored(9000).await;
    assert_eq!(library.open_issues().await.len(), 1);
    let path = library.converted().await;
    cp.request_original_undo(&path, None).await.unwrap();
    library
        .report(voom_worker_protocol::OriginalSwapResult::Done)
        .await;
    assert_eq!(library.open_issues().await, [""; 0]);

    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9000).await;
    run(
        cp,
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 1",
    )
    .await;
    let refused = cp.reject_quality("/out/Film-1.mkv", None).await;
    assert_refused(refused, ErrorCode::Conflict, "the converted file stays");
    let versions = cp.list_file_versions_by_asset(ASSET).await.unwrap();
    assert!(versions.iter().all(|version| version.retired_at.is_none()));
}

#[tokio::test]
async fn a_new_check_that_never_starts_does_not_hide_a_low_verdict() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9500).await;
    let id = OriginalSwapId(library.replaced().await.replacement);
    let low = library.scored(9000).await.check;
    library.requested().await;
    run(
        cp,
        "UPDATE quality_checks SET requested_at = '2020-01-01T00:00:00Z'",
    )
    .await;
    run(cp, "UPDATE library_roots SET hold_originals_days = 1").await;

    cp.request_due_deletions(Duration::ZERO).await.unwrap();

    assert_eq!(library.poll(Vec::new()).await.deletion, None);
    let reason = cp.original_swap(id).await.unwrap().reason.unwrap();
    let named = format!("did not pass quality check {low};");
    assert!(reason.contains(&named), "{reason}");

    // Nor does it make a file that passed one to decide about.
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9500).await;
    library.requested().await;
    let mut tx = begin_read_then_write(&cp.pool, "test").await.unwrap();
    let undecided = cp.undecided_check_in_tx(&mut tx, CONVERTED).await;
    assert_eq!(undecided.unwrap(), None);
}

#[tokio::test]
async fn a_file_made_from_a_low_one_needs_the_decision_too() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9000).await;
    library.converted_again().await;
    let newest = FileVersionId(4);
    let undecided = async || {
        let mut tx = begin_read_then_write(&cp.pool, "test").await.unwrap();
        cp.undecided_check_in_tx(&mut tx, newest).await.unwrap()
    };

    let refused = library.request().await;
    assert_refused(refused, ErrorCode::Conflict, "did not pass");
    let shown = cp.newest_quality_check(FILM, None).await.unwrap();
    assert_eq!(shown.file_version_id, CONVERTED.0);
    assert_eq!(undecided().await, Some(shown.check));

    cp.accept_quality(FILM, None).await.unwrap();

    assert_eq!(library.open_issues().await, [""; 0]);
    assert_eq!(undecided().await, None);
    library.replaceable().await;

    // Its own check uses the same limits, and counts then.
    video(cp, 4, 480, false.into()).await;
    let check = cp.request_quality_check(FILM, None, &[]).await.unwrap();
    let check = cp.quality_check(check).await.unwrap();
    assert_eq!((check.file_version_id, check.limits.len()), (newest.0, 2));
    library.score("vmaf", 9000).await;
    library.score("banding", 0).await;
    assert_eq!(undecided().await, Some(check.check));
}

#[tokio::test]
async fn a_check_that_never_starts_does_not_keep_the_file_in_use() {
    // Its scorer is gone.
    let waiting = async || {
        let library = Library::with_limits("review").await;
        library.scored(9500).await;
        library
    };
    let ended = async |library: &Library, why: &str| {
        let ready: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tickets WHERE state = 'ready'")
            .fetch_one(library.cp.pool_for_test())
            .await
            .unwrap();
        assert_eq!(ready, 0);
        let reason: String = sqlx::query_scalar(
            "SELECT failed FROM quality_check_scorers ORDER BY check_id DESC LIMIT 1",
        )
        .fetch_one(library.cp.pool_for_test())
        .await
        .unwrap();
        assert!(reason.contains(why), "{reason}");
    };

    let library = waiting().await;
    library.requested().await;
    let accepted = library.cp.accept_quality(FILM, None).await.unwrap();
    assert_eq!(accepted.verdict, Some(QualityVerdict::NotScored));
    ended(&library, "was accepted before").await;
    assert_eq!(library.open_issues().await, [""; 0]);
    library.replaceable().await;

    let library = waiting().await;
    library.requested().await;
    library.cp.reject_quality(FILM, None).await.unwrap();
    ended(&library, "was rejected before").await;
    assert_eq!(library.open_issues().await, [""; 0]);

    let library = waiting().await;
    library.replaced().await;
    library.requested().await;
    let path = library.converted().await;
    library.cp.request_original_undo(&path, None).await.unwrap();
    ended(&library, "was put back before").await;

    // Scores without limits do not stop a replacement.
    let library = waiting().await;
    run(&library.cp, "UPDATE jobs SET policy_version_id = NULL").await;
    run(&library.cp, "UPDATE quality_checks SET limits = NULL").await;
    library.requested().await;
    library.replaced().await;
    ended(&library, "was replaced before").await;
}

#[tokio::test]
async fn an_older_check_that_ends_late_leaves_the_issue_alone() {
    let library = Library::with_limits("review").await;
    library.requested().await;
    let (vmaf, banding) = (
        library.ticket("vmaf").await,
        library.ticket("banding").await,
    );
    library.scored(9500).await;

    store(&library.cp, vmaf, "vmaf", 9000).await;
    store(&library.cp, banding, "banding", 0).await;
    library.cp.settle_quality_check(banding).await;

    let checks: Vec<Option<String>> =
        sqlx::query_scalar("SELECT verdict FROM quality_checks ORDER BY id")
            .fetch_all(library.cp.pool_for_test())
            .await
            .unwrap();
    let checks: Vec<_> = checks.iter().map(Option::as_deref).collect();
    assert_eq!(checks, [Some("low"), Some("passed")]);
    assert_eq!(library.open_issues().await, [""; 0]);
}

fn policy_score(statement: &str) -> CompiledScoreVideoOperation {
    let policy = voom_policy::compile_policy(&scoring(statement)).unwrap();
    policy.policy.score_video().unwrap().clone()
}

#[tokio::test]
async fn a_policy_without_limits_does_not_hide_a_low_file() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9000).await;
    scoring_worker(cp, 7, &["xpsnr"]).await;
    run(cp, OPEN_JOB_91).await;
    let policy = voom_policy::compile_policy(&scoring("record xpsnr")).unwrap();
    let score = policy.policy.score_video().unwrap();
    let agent = async {
        let count = "SELECT COUNT(*) FROM quality_check_scorers WHERE scorer = 'xpsnr'";
        while sqlx::query_scalar::<_, i64>(count)
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap()
            == 0
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        library.score("xpsnr", 4000).await;
    };

    let (scored, ()) = tokio::join!(cp.score_in_run(JobId(91), CONVERTED, score), agent);

    scored.unwrap();
    let low = cp
        .list_quality_checks(None, &[], Some(QualityVerdict::Low))
        .await;
    let low = low.unwrap();
    assert_eq!(low.len(), 1);
    assert_eq!(cp.low_quality_of_job(JobId(90)).await.unwrap(), low);
    let path = library.converted().await;
    let shown = cp.newest_quality_check(&path, None).await.unwrap();
    assert_eq!(shown, low[0]);
    let list = async |limits: &[QualityLimit]| {
        let listed = cp.list_quality_checks(None, limits, None).await;
        listed.unwrap()
    };
    assert_eq!(list(&[]).await, low);
    let limit = policy_score("require vmaf.average >= 93").require;
    let missed = list(&limit).await;
    assert_eq!(missed[0].check, low[0].check);

    // The user has decided, so now the newest scores are shown.
    cp.accept_quality(&path, None).await.unwrap();
    let shown = cp.newest_quality_check(&path, None).await.unwrap();
    assert_eq!((shown.scorers.len(), shown.verdict), (1, None));
    library.replaceable().await;
    // The first policy asks for nothing again.
    let policy = voom_policy::compile_policy(&scoring("require vmaf.average >= 93")).unwrap();
    let planned = cp.video_scoring_for_planning(&policy.policy, &[CONVERTED]);
    assert_eq!(planned.await.unwrap(), []);
}

#[tokio::test]
async fn a_later_version_that_was_only_recorded_is_listed_beside_the_low_one() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    let low = library.scored(9000).await;
    library.converted_again().await;
    video(cp, 4, 480, false.into()).await;
    scoring_worker(cp, 7, &["xpsnr"]).await;
    run(cp, "UPDATE jobs SET state = 'open' WHERE id = 91").await;
    let later = FileVersionId(4);
    let policy = policy_score("record xpsnr");
    let check = cp.check_for_run(JobId(91), later, &policy).await.unwrap();
    check.unwrap();
    library.score("xpsnr", 4000).await;

    for job in [None, Some(JobId(91))] {
        let listed = cp.list_quality_checks(job, &[], None).await.unwrap();
        let mut listed: Vec<_> = listed
            .iter()
            .map(|check| (check.file_version_id, check.verdict))
            .collect();
        listed.sort_by_key(|(version, _)| *version);
        let low = (low.file_version_id, Some(QualityVerdict::Low));
        assert_eq!(listed, [low, (later.0, None)], "{job:?}");
    }

    // Without a line of its own, the low version is listed in the place of the later one.
    run(
        cp,
        "UPDATE file_versions SET retired_at = '2026-01-02T00:00:00Z' WHERE id = 2",
    )
    .await;
    let listed = cp.list_quality_checks(None, &[], None).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].check, low.check);
}

/// `(version, name of the file)` of each line.
async fn listed_files(cp: &ControlPlane) -> Vec<(u64, String)> {
    let listed = cp.list_quality_checks(None, &[], None).await.unwrap();
    let mut listed: Vec<_> = listed
        .into_iter()
        .map(|check| {
            let path = check.path.unwrap();
            (
                check.file_version_id,
                path.rsplit('/').next().unwrap().to_owned(),
            )
        })
        .collect();
    listed.sort();
    listed
}

/// Every line names a file that is there: the scored one, or the newest one made from it.
#[tokio::test]
async fn a_line_of_a_version_that_is_gone_names_the_current_file() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    let low = library.scored(9000).await;
    library.converted_again().await;
    run(
        cp,
        "UPDATE file_locations SET retired_at = '2026-01-02T00:00:00Z' WHERE file_version_id = 2",
    )
    .await;
    // The later version was never scored.
    let second = "Film-2.mkv".to_owned();
    assert_eq!(listed_files(cp).await, [(2, second.clone())]);
    let verdict = Some(QualityVerdict::Low);
    let bad = cp.list_quality_checks(None, &[], verdict).await.unwrap();
    assert!(bad[0].path.as_deref().unwrap().ends_with("out/Film-2.mkv"));

    video(cp, 4, 480, false.into()).await;
    scoring_worker(cp, 7, &["xpsnr"]).await;
    run(cp, "UPDATE jobs SET state = 'open' WHERE id = 91").await;
    let policy = policy_score("record xpsnr");
    let check = cp.check_for_run(JobId(91), FileVersionId(4), &policy).await;
    check.unwrap().unwrap();
    library.score("xpsnr", 4000).await;
    assert_eq!(
        listed_files(cp).await,
        [(2, second.clone()), (4, second.clone())]
    );

    // The low version is retired, and the later one was converted once more.
    for sql in [
        "UPDATE file_versions SET retired_at = '2026-01-02T00:00:00Z' WHERE id = 2",
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
             produced_from_version_id, created_at) \
         VALUES (5, 1, 'blake3:5', 5, 'staged_commit', 4, '2026-01-01T00:00:00Z')",
        "UPDATE file_locations SET file_version_id = 5, \
             provider_relative_locator = 'out/Film-3.mkv' WHERE file_version_id = 4",
    ] {
        run(cp, sql).await;
    }
    let listed = cp.list_quality_checks(None, &[], None).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].check, low.check);
    assert_eq!(listed_files(cp).await, [(2, "Film-3.mkv".to_owned())]);

    // Nothing is left.
    run(
        cp,
        "UPDATE file_locations SET retired_at = '2026-01-02T00:00:00Z' WHERE file_version_id = 5",
    )
    .await;
    assert_eq!(listed_files(cp).await, []);
}

/// Sound that was extracted from a converted file is not a later version of that file.
#[tokio::test]
async fn a_line_does_not_name_the_sound_extracted_from_a_file() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9000).await;
    library.converted_again().await;
    for sql in [
        "INSERT INTO file_assets (id, created_at) VALUES (77, '2026-01-01T00:00:00Z')",
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
             produced_from_version_id, created_at) \
         VALUES (6, 77, 'blake3:6', 6, 'staged_commit', 2, '2026-01-01T00:00:00Z')",
        "INSERT INTO file_locations (file_version_id, address_state, storage_root_id, \
             provider_relative_locator, observed_at) \
         SELECT 6, address_state, storage_root_id, 'out/Film.opus', observed_at \
         FROM file_locations WHERE file_version_id = 4",
        "UPDATE file_locations SET retired_at = '2026-01-02T00:00:00Z' WHERE file_version_id = 2",
    ] {
        run(cp, sql).await;
    }
    assert_eq!(listed_files(cp).await, [(2, "Film-2.mkv".to_owned())]);

    // Only the sound is left.
    run(
        cp,
        "UPDATE file_locations SET retired_at = '2026-01-02T00:00:00Z' WHERE file_version_id = 4",
    )
    .await;
    assert_eq!(listed_files(cp).await, []);
}

/// The scored file is gone, and the later one was converted from the original, not from it.
#[tokio::test]
async fn a_line_does_not_name_another_conversion_of_the_original() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9000).await;
    library.converted_again().await;
    for sql in [
        "UPDATE file_versions SET produced_from_version_id = 1 WHERE id = 4",
        "UPDATE file_locations SET retired_at = '2026-01-02T00:00:00Z' WHERE file_version_id = 2",
    ] {
        run(cp, sql).await;
    }

    assert_eq!(listed_files(cp).await, []);
}

/// The newest check with limits decides about a file, so the first policy needs its own again.
#[tokio::test]
async fn a_policy_does_not_take_the_verdict_of_another_one() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9000).await;
    scoring_worker(cp, 7, &["xpsnr"]).await;
    run(cp, OPEN_JOB_91).await;
    let second = policy_score("require xpsnr.average >= 30");
    let check = cp.check_for_run(JobId(91), CONVERTED, &second).await;
    check.unwrap().unwrap().unwrap();
    library.score("xpsnr", 4000).await;

    let first = policy_score("require vmaf.average >= 93");
    let again = cp.check_for_run(JobId(91), CONVERTED, &first).await;

    assert!(again.unwrap().unwrap().is_some());
    assert_refused(library.request().await, ErrorCode::Conflict, "");
}

#[tokio::test]
async fn a_scorer_that_a_policy_does_not_name_changes_no_verdict() {
    // The scorers of the earlier policy are there, one was removed, or is only away.
    for gone in [
        "SELECT 1",
        "DELETE FROM worker_capabilities WHERE worker_id = 6",
        "UPDATE workers SET status = 'stale' WHERE id = 6",
    ] {
        for (vmaf, verdict) in [(9500, QualityVerdict::Passed), (9000, QualityVerdict::Low)] {
            let library = Library::with_limits("review").await;
            let cp = &library.cp;
            library.scored(vmaf).await;
            let issues = library.open_issues().await;
            scoring_worker(cp, 7, &["xpsnr"]).await;
            run(cp, OPEN_JOB_91).await;
            run(cp, gone).await;
            let policy = voom_policy::compile_policy(&scoring("record xpsnr")).unwrap();
            let score = policy.policy.score_video().unwrap();

            let check = cp.check_for_run(JobId(91), CONVERTED, score).await;

            let check = check.unwrap().unwrap().unwrap();
            library.score("xpsnr", 4000).await;
            let check = cp.quality_check(check).await.unwrap();
            assert_eq!((check.scorers.len(), check.verdict), (1, None), "{gone}");
            let listed = cp.list_quality_checks(None, &[], Some(verdict)).await;
            assert_eq!(listed.unwrap().len(), 1, "{verdict:?}");
            let low = cp.low_quality_of_job(JobId(90)).await.unwrap();
            assert_eq!(low.len(), usize::from(verdict == QualityVerdict::Low));
            assert_eq!(library.open_issues().await, issues);
            if verdict == QualityVerdict::Passed {
                library.replaceable().await;
            } else {
                assert_refused(library.request().await, ErrorCode::Conflict, "did not pass");
            }
        }
    }
}

#[tokio::test]
async fn a_late_check_of_an_earlier_version_leaves_the_issue_alone() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.requested().await;
    let (vmaf, banding) = (
        library.ticket("vmaf").await,
        library.ticket("banding").await,
    );
    library.converted_again().await;
    video(cp, 4, 480, false.into()).await;
    cp.request_quality_check(FILM, None, &[]).await.unwrap();
    library.score("vmaf", 9000).await;
    library.score("banding", 0).await;
    let issues = library.open_issues().await;
    assert_eq!(issues.len(), 1);

    store(cp, vmaf, "vmaf", 9500).await;
    store(cp, banding, "banding", 0).await;
    cp.settle_quality_check(banding).await;

    assert_eq!(library.open_issues().await, issues);
}

#[tokio::test]
async fn a_policy_whose_own_scorer_was_removed_changes_no_verdict() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.scored(9500).await;
    run(cp, OPEN_JOB_91).await;
    let policy = voom_policy::compile_policy(&scoring("record acme.faces")).unwrap();
    let score = policy.policy.score_video().unwrap();

    let check = cp.check_for_run(JobId(91), CONVERTED, score).await;

    let check = check.unwrap().unwrap().unwrap();
    let check = cp.quality_check(check).await.unwrap();
    assert_eq!(check.verdict, None);
    assert!(library.open_issues().await.is_empty());
    library.replaceable().await;
}

#[tokio::test]
async fn a_late_low_check_of_an_earlier_version_opens_no_issue() {
    let library = Library::with_limits("review").await;
    let cp = &library.cp;
    library.requested().await;
    let (vmaf, banding) = (
        library.ticket("vmaf").await,
        library.ticket("banding").await,
    );
    library.converted_again().await;
    video(cp, 4, 480, false.into()).await;
    cp.request_quality_check(FILM, None, &[]).await.unwrap();
    library.score("vmaf", 9500).await;
    library.score("banding", 0).await;

    store(cp, vmaf, "vmaf", 9000).await;
    store(cp, banding, "banding", 0).await;
    cp.settle_quality_check(banding).await;

    assert!(library.open_issues().await.is_empty());
}
