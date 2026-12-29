use std::time::Duration;

use tokio::time::timeout;
use voom_core::ErrorCode;
use voom_core::quality_score::QualityVerdict;

use super::*;
use crate::cases::media::check_original::tests::{finish, run};
use crate::cases::media::original_swaps::tests::{CONVERTED, Library, ORIGINAL};
use crate::cases::media::score_quality::WAIT_FOR_WORKER;
use crate::cases::media::score_quality::tests::{
    FILM, film, refused, scoring_worker, store, tickets, video,
};
use crate::cases::on_one_connection;

const JOB: JobId = JobId(90);
const OPEN_JOB: &str = "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
     VALUES (90, 'k', 'open', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')";

/// A policy that scores its files as `statement` says.
pub(crate) fn scoring(statement: &str) -> String {
    format!("policy \"p\" {{ phase quality {{ score video {{ {statement} }} }} }}")
}

fn policy(statement: &str) -> CompiledPolicy {
    voom_policy::compile_policy(&scoring(statement))
        .unwrap()
        .policy
}

async fn planned(cp: &ControlPlane, statement: &str) -> Vec<VideoScoring> {
    // The original, its converted file, and audio extracted from it.
    let versions = [1, 2, 3].map(FileVersionId);
    cp.video_scoring_for_planning(&policy(statement), &versions)
        .await
        .unwrap()
}

async fn due(cp: &ControlPlane, statement: &str) -> Vec<FileVersionId> {
    let planned = planned(cp, statement).await;
    let due = planned.iter().filter(|scoring| scoring.due);
    due.map(|scoring| scoring.file_version_id).collect()
}

async fn missing(cp: &ControlPlane, statement: &str) -> Option<String> {
    let mut planned = planned(cp, statement).await;
    let missing = planned.pop().and_then(|scoring| scoring.missing);
    assert!(planned.iter().all(|other| other.missing == missing));
    missing
}

#[tokio::test]
async fn only_a_converted_file_without_these_scores_is_due() {
    let (cp, _tmp) = film(&["banding", "vmaf"]).await;
    let none = policy("record vmaf");
    let none = CompiledPolicy {
        phases: Vec::new(),
        ..none
    };
    let unasked = cp.video_scoring_for_planning(&none, &[CONVERTED]).await;
    assert_eq!(unasked.unwrap(), []);
    assert_eq!(due(&cp, "record vmaf").await, [CONVERTED]);

    let wanted = ["vmaf".to_owned()];
    cp.request_quality_check(FILM, None, &wanted).await.unwrap();
    // The run waits for scores that somebody else asked for.
    assert_eq!(due(&cp, "record vmaf").await, [CONVERTED]);
    let ticket = tickets(&cp).await[0].0;
    store(&cp, ticket, "vmaf", 9000).await;
    assert_eq!(due(&cp, "record vmaf").await, []);
    // Nobody has compared these with a limit yet, or has the banding.
    assert_eq!(due(&cp, "require vmaf.average >= 93").await, [CONVERTED]);
    assert_eq!(due(&cp, "record banding").await, [CONVERTED]);

    cp.request_quality_check(FILM, None, &wanted).await.unwrap();
    let ticket = tickets(&cp).await[1].0;
    finish(&cp, ticket, "failed", None).await;
    // A failure is a result too.
    assert_eq!(due(&cp, "record vmaf").await, []);

    // But an old one says nothing about scorers that it does not name.
    run(
        &cp,
        "UPDATE quality_checks SET failed = 'no snapshot' WHERE id = 1",
    )
    .await;
    assert_eq!(due(&cp, "record banding").await, [CONVERTED]);

    run(&cp, "DELETE FROM quality_check_scorers").await;
    run(&cp, "DELETE FROM quality_checks").await;
    assert_eq!(due(&cp, "record vmaf").await, [CONVERTED]);
    run(
        &cp,
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 1",
    )
    .await;
    assert_eq!(due(&cp, "record vmaf").await, []);
}

#[tokio::test]
async fn a_held_original_can_be_compared() {
    let library = Library::new().await;
    scoring_worker(&library.cp, 5, &["vmaf"]).await;
    library.replaced().await;
    assert_eq!(library.live(ORIGINAL).await, [""; 0]);
    assert_eq!(due(&library.cp, "record vmaf").await, [CONVERTED]);
}

#[tokio::test]
async fn what_no_worker_of_the_node_can_score_is_missing() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    let limit = "require vmaf.average >= 93";
    assert_eq!(missing(&cp, limit).await, None);
    // It can start again before the conversion is done.
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    assert_eq!(missing(&cp, limit).await, None);

    let absent = missing(&cp, "require vmaf.average >= 93\nrecord acme.faces").await;
    let absent = absent.unwrap();
    assert!(
        absent.contains("no worker of node 9000001 has scorer `acme.faces`")
            && absent.ends_with("it has: vmaf"),
        "{absent}"
    );
    let unknown = missing(&cp, "require vmaf.worst_scenes >= 80").await;
    let unknown = unknown.unwrap();
    assert!(unknown.contains("cannot check a limit"), "{unknown}");
    assert!(unknown.contains("worst_scenes"), "{unknown}");

    scoring_worker(&cp, 5, &[]).await;
    run(
        &cp,
        "UPDATE worker_capabilities SET extra = '{}' WHERE worker_id = 5",
    )
    .await;
    // Its worker did not say yet what it has.
    assert_eq!(missing(&cp, "record acme.faces").await, None);
    run(
        &cp,
        "UPDATE workers SET status = 'retired', retired_at = '2026-01-01T00:00:00Z' WHERE id = 5",
    )
    .await;
    assert!(missing(&cp, "record acme.faces").await.is_some());

    run(
        &cp,
        "DELETE FROM worker_capabilities WHERE operation = 'score_quality'",
    )
    .await;
    let nobody = missing(&cp, limit).await.unwrap();
    assert!(
        nobody.contains("add score_quality to the operations"),
        "{nobody}"
    );
}

#[tokio::test]
async fn a_scorer_that_was_removed_at_the_last_start_is_missing() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    scoring_worker(&cp, 5, &["banding"]).await;
    let both = "record vmaf\nrecord banding";
    assert_eq!(missing(&cp, both).await, None);

    for sql in [
        "INSERT INTO node_incarnations (incarnation_id, node_id, status, started_at, last_seen_at) \
         VALUES ('0123456789abcdef0123456789abcdef', 9000001, 'active', \
             '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z')",
        "UPDATE workers SET node_incarnation_id = '0123456789abcdef0123456789abcdef' WHERE id = 5",
    ] {
        run(&cp, sql).await;
    }

    let absent = missing(&cp, both).await.unwrap();
    assert!(absent.contains("scorer `vmaf`"), "{absent}");
}

#[tokio::test]
async fn a_run_waits_for_a_worker_and_its_scores() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    let policy = policy("require vmaf.average >= 93");
    let score = policy.score_video().unwrap();

    let agent = async {
        tokio::time::sleep(POLL_INTERVAL / 5).await;
        assert_eq!(tickets(&cp).await, []);
        run(&cp, "UPDATE workers SET status = 'active'").await;
        while tickets(&cp).await.is_empty() {
            tokio::time::sleep(POLL_INTERVAL / 5).await;
        }
        store(&cp, tickets(&cp).await[0].0, "vmaf", 9400).await;
    };
    let (scored, ()) = tokio::join!(cp.score_in_run(JOB, CONVERTED, score), agent);

    scored.unwrap();
    let check = cp.newest_quality_check(FILM, None).await.unwrap();
    assert_eq!((check.job, check.needs_review), (Some(90), true));
    assert_eq!(check.limits, score.require);
    // It has its scores, so nothing is asked again.
    cp.score_in_run(JOB, CONVERTED, score).await.unwrap();
    assert_eq!(tickets(&cp).await.len(), 1);
}

#[tokio::test]
async fn a_cancelled_job_does_not_wait_for_scores() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    let policy = policy("record vmaf");
    let score = policy.score_video().unwrap();

    let cancel = async {
        while tickets(&cp).await.is_empty() {
            tokio::time::sleep(POLL_INTERVAL / 5).await;
        }
        run(&cp, "UPDATE jobs SET state = 'cancelled'").await;
    };
    let (scored, ()) = tokio::join!(cp.score_in_run(JOB, CONVERTED, score), cancel);

    refused(scored, ErrorCode::UserCancellation, "job 90 ended before");
}

#[tokio::test]
async fn a_file_that_cannot_be_scored_does_not_fail_the_run() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    run(&cp, "DELETE FROM media_snapshots").await;
    let policy = policy("require vmaf.average >= 93");
    let score = policy.score_video().unwrap();

    cp.score_in_run(JOB, CONVERTED, score).await.unwrap();

    let check = cp.newest_quality_check(FILM, None).await.unwrap();
    assert_eq!(check.verdict, Some(QualityVerdict::NotScored));
    let missed = "vmaf.average has no value: ";
    assert!(check.missed[0].starts_with(missed), "{:?}", check.missed);
    assert!(
        check.failed.unwrap().contains("scan it again"),
        "{:?}",
        check.missed
    );
    assert_eq!(tickets(&cp).await, []);
    // Later runs do not try it again; `voom quality score` does.
    assert_eq!(due(&cp, "require vmaf.average >= 93").await, []);
    video(&cp, 1, 480, false.into()).await;
    video(&cp, 2, 480, false.into()).await;
    cp.request_quality_check(FILM, None, &[]).await.unwrap();
    assert_eq!(tickets(&cp).await.len(), 1);
}

#[tokio::test]
async fn a_run_does_not_wait_for_a_scorer_that_was_removed() {
    let limit = "require vmaf.average >= 93";
    let remove = "DELETE FROM worker_capabilities WHERE operation = 'score_quality'";
    let policy = policy(limit);
    let score = policy.score_video().unwrap();
    // A run that waits for ever fails here instead of keeping the tests busy.
    let soon = Duration::from_mins(1);
    let not_scored = async |cp: &ControlPlane| {
        let check = cp.newest_quality_check(FILM, None).await.unwrap();
        assert_eq!(check.verdict, Some(QualityVerdict::NotScored));
        let missed = &check.missed[0];
        assert!(missed.contains("add score_quality"), "{missed}");
        assert_eq!(due(cp, limit).await, []);
    };

    // It was removed while the file was converted,
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    run(&cp, remove).await;
    let scored = cp.score_in_run(JOB, CONVERTED, score);
    timeout(soon, scored).await.unwrap().unwrap();
    not_scored(&cp).await;

    // or while its check waited.
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    let wanted = CheckLimits {
        require: score.require.clone(),
        needs_review: true,
    };
    let mut tx = begin_read_then_write(&cp.pool, "test").await.unwrap();
    let files = cp.with_original_in_tx(&mut tx, CONVERTED).await.unwrap();
    let (original, finished) = files.unwrap();
    let request = CheckRequest {
        original,
        finished,
        wanted: score.scorers(),
        job: Some(JOB),
        limits: Some(wanted),
    };
    let check = cp.request_check_in_tx(&mut tx, &request).await.unwrap();
    check.unwrap();
    commit_tx(tx).await.unwrap();
    let check = cp.newest_quality_check(FILM, None).await.unwrap().check;
    // A worker that is only away is waited for.
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    cp.end_check_without_scorer(check).await.unwrap();
    assert_eq!(due(&cp, limit).await, [CONVERTED]);
    run(&cp, remove).await;
    let gone_since = Instant::now().checked_sub(WAIT_FOR_WORKER);
    let ended = cp.wait_for_check(check, gone_since);
    timeout(soon, ended).await.unwrap().unwrap();
    not_scored(&cp).await;
}

#[tokio::test]
async fn a_run_does_not_wait_for_a_node_that_was_retired() {
    let policy = policy("require vmaf.average >= 93");
    let score = policy.score_video().unwrap();
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    let check = cp.check_for_run(JOB, CONVERTED, score).await;
    let check = check.unwrap().unwrap().unwrap();
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    run(
        &cp,
        "UPDATE nodes SET status = 'retired', retired_at = '2026-01-01T00:00:00Z'",
    )
    .await;

    let gone_since = Instant::now().checked_sub(WAIT_FOR_WORKER);
    let ended = cp.wait_for_check(check, gone_since);
    timeout(Duration::from_mins(1), ended)
        .await
        .unwrap()
        .unwrap();

    let check = cp.newest_quality_check(FILM, None).await.unwrap();
    assert_eq!(check.verdict, Some(QualityVerdict::NotScored));
    assert!(check.missed[0].contains("was retired"), "{check:?}");
}

#[tokio::test]
async fn a_run_waits_for_a_node_that_is_only_away() {
    let limit = "require vmaf.average >= 93";
    let policy = policy(limit);
    let score = policy.score_video().unwrap();
    let short = Duration::from_secs(2);
    for away in [
        "UPDATE nodes SET status = 'stale'",
        "UPDATE nodes SET status = 'registered'",
    ] {
        // Its agent ended before the file was to be scored,
        let (cp, _tmp) = film(&["vmaf"]).await;
        run(&cp, OPEN_JOB).await;
        run(&cp, "UPDATE workers SET status = 'stale'").await;
        run(&cp, away).await;
        let scored = cp.score_in_run(JOB, CONVERTED, score);
        assert!(timeout(short, scored).await.is_err(), "{away}");
        assert_eq!(tickets(&cp).await.len(), 0);

        // or while its check waited.
        let (cp, _tmp) = film(&["vmaf"]).await;
        run(&cp, OPEN_JOB).await;
        let check = cp.check_for_run(JOB, CONVERTED, score).await;
        let check = check.unwrap().unwrap().unwrap();
        run(&cp, "UPDATE workers SET status = 'stale'").await;
        run(&cp, away).await;
        let gone_since = Instant::now().checked_sub(WAIT_FOR_WORKER);
        let ended = cp.wait_for_check(check, gone_since);
        assert!(timeout(short, ended).await.is_err(), "{away}");
        assert_eq!(due(&cp, limit).await, [CONVERTED]);
    }
}

#[tokio::test]
async fn a_run_does_not_wait_for_a_library_that_was_disabled() {
    let policy = policy("require vmaf.average >= 93");
    let score = policy.score_video().unwrap();
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    run(&cp, "UPDATE libraries SET enabled = 0").await;

    let scored = cp.score_in_run(JOB, CONVERTED, score);
    timeout(Duration::from_mins(1), scored)
        .await
        .unwrap()
        .unwrap();

    let check = cp.newest_quality_check(FILM, None).await.unwrap();
    assert_eq!(check.verdict, Some(QualityVerdict::NotScored));
    assert!(check.missed[0].contains("library_disabled"), "{check:?}");
}

#[tokio::test]
async fn a_missing_scorer_is_looked_up_without_a_second_connection() {
    let policy = policy("require vmaf.average >= 93");
    let score = policy.score_video().unwrap();
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    let check = cp.check_for_run(JOB, CONVERTED, score).await;
    let check = check.unwrap().unwrap().unwrap();
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    on_one_connection(&cp, cp.end_check_without_scorer(check))
        .await
        .unwrap();

    let (cp, _tmp) = film(&["vmaf"]).await;
    run(&cp, OPEN_JOB).await;
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    let check = on_one_connection(&cp, cp.check_for_run(JOB, CONVERTED, score)).await;
    assert!(check.unwrap().is_err());
}
