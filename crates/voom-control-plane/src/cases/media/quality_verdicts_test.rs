use time::Duration;
use voom_core::ErrorCode;
use voom_core::ids::OriginalSwapId;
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
    let ticket = library.ticket("banding").await;
    finish(cp, ticket, "failed", None).await;
    cp.settle_quality_check(ticket).await;

    let listed = async |verdict| {
        let found = cp.list_quality_checks(None, &[], Some(verdict)).await;
        found.unwrap()
    };
    let checks = listed(QualityVerdict::NotScored).await;
    assert_eq!(
        checks[0].missed,
        ["banding.added has no value: no reason was recorded"]
    );
    assert_eq!(listed(QualityVerdict::Low).await, []);
    let refused = library.request().await;
    assert_refused(refused, ErrorCode::Conflict, "banding.added has no value");

    // A limit that is known to be missed tells more.
    library.requested().await;
    library.score("vmaf", 9000).await;
    let ticket = library.ticket("banding").await;
    finish(cp, ticket, "failed", None).await;
    cp.settle_quality_check(ticket).await;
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
