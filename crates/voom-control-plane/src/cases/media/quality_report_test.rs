use serde_json::json;
use voom_core::ErrorCode;
use voom_core::quality_score::QualityLimit;

use super::*;
use crate::cases::media::check_original::tests::{finish, run};
use crate::cases::media::score_quality::ScorerOutcome;
use crate::cases::media::score_quality::tests::{FILM, film, refused, store, tickets};
use crate::cases::on_one_connection;

const JOB: JobId = JobId(70);
const CONVERTED: FileVersionId = FileVersionId(2);

/// Job 70 converted `/synthetic-1.mkv`, and left alone the audio that was extracted from it. The
/// worker of the node can take pictures.
async fn job() -> (ControlPlane, voom_test_support::TempDatabase) {
    let (cp, tmp) = film(&["vmaf"]).await;
    for sql in [
        "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
         VALUES (70, 'k', 'succeeded', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO workflow_file_run_starts VALUES (70, 'film', 1, 0), (70, 'audio', 3, 0)",
        "INSERT INTO node_incarnations VALUES ('owner', 9000001, 'active', \
             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL, NULL)",
        "INSERT INTO worker_capabilities (worker_id, operation, codecs, hardware, \
             artifact_access) VALUES (4, 'take_pictures', '[]', '[]', '[]')",
        "UPDATE worker_grants SET can_execute = '[\"score_quality\",\"take_pictures\"]', \
             max_parallel = '{\"score_quality\":1,\"take_pictures\":1}' WHERE worker_id = 4",
    ] {
        run(&cp, sql).await;
    }
    (cp, tmp)
}

/// Its weakest scene is from second 4 to 8.
async fn scored(cp: &ControlPlane) {
    cp.request_quality_check(FILM, None, &[]).await.unwrap();
    let ticket = tickets(cp).await.pop().unwrap().0;
    store(cp, ticket, "vmaf", 9457).await;
}

fn scene(measure: &str, start_ms: u64) -> ScoredScene {
    ScoredScene {
        measure: measure.to_owned(),
        start_ms,
        length_ms: 4000,
        value: 90.0,
    }
}

fn wanted(start_ms: u64) -> Vec<ReportedScene> {
    vec![ReportedScene {
        scorer: "vmaf".to_owned(),
        scene: scene("average", start_ms),
        pictures: Err(String::new()),
    }]
}

async fn requested(cp: &ControlPlane, start_ms: u64) -> Requested {
    let scenes = wanted(start_ms);
    let asked = on_one_connection(cp, cp.request_pictures(CONVERTED, &scenes));
    let mut answers = asked.await.unwrap();
    assert_eq!(answers.len(), 1);
    answers.remove(0)
}

/// The only scene of the only file.
async fn reported_scene(cp: &ControlPlane) -> ReportedScene {
    let mut report = on_one_connection(cp, cp.quality_report(JOB)).await.unwrap();
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].scenes.len(), 1);
    report.files[0].scenes.remove(0)
}

#[tokio::test]
async fn a_report_has_the_scores_and_pictures_of_the_converted_files() {
    let (cp, _tmp) = job().await;
    scored(&cp).await;
    run(
        &cp,
        "UPDATE file_versions SET size_bytes = 1000 WHERE id = 1",
    )
    .await;
    run(&cp, "UPDATE file_versions SET size_bytes = 90 WHERE id = 2").await;

    let ticket = requested(&cp, 4000).await.unwrap();

    let (id, sent) = tickets(&cp).await.pop().unwrap();
    assert_eq!(id, ticket.0);
    assert_eq!(sent["operation"], "take_pictures");
    // The middle of the scene.
    assert_eq!(sent["at_ms"], 6000);
    assert_eq!(sent["original_bytes"], 1000);
    assert_eq!(sent["source_bytes"], 90);
    let names = ["original", "source"].map(|file| sent[file]["provider_relative_locator"].clone());
    assert_eq!(names, ["synthetic-1.mkv", "synthetic-2.mkv"]);

    let pictures = json!({"original": "/9j/AAAA", "converted": "/9j/BBBB"});
    let mut result = pictures.clone();
    result["artifact_access"] = json!([]);
    finish(&cp, ticket.0, "succeeded", Some(result)).await;
    let before = tickets(&cp).await.len();
    let report = on_one_connection(&cp, cp.quality_report(JOB))
        .await
        .unwrap();

    assert_eq!(report.not_converted, 1);
    assert_eq!(report.files.len(), 1);
    let file = &report.files[0];
    assert_eq!(file.path, FILM);
    assert_eq!((file.original_bytes, file.converted_bytes), (1000, 90));
    let newest = cp.newest_quality_check(FILM, None).await.unwrap();
    assert_eq!(file.check.as_ref(), Some(&newest));
    assert_eq!(file.scenes[0].scene.start_ms, 4000);
    let found = file.scenes[0].pictures.as_ref().unwrap();
    assert_eq!(serde_json::to_value(found).unwrap(), pictures);
    // They are still there when the original and the worker are gone, and only they.
    for sql in [
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 1",
        "UPDATE workers SET status = 'stale'",
    ] {
        run(&cp, sql).await;
    }
    assert_eq!(cp.quality_report(JOB).await.unwrap(), report);
    let mut scenes = wanted(8000);
    scenes.extend(wanted(4000));
    let answers = cp.request_pictures(CONVERTED, &scenes).await.unwrap();
    assert_eq!(answers[1], Ok(ticket));
    let reason = answers[0].as_ref().unwrap_err();
    assert!(reason.contains("no longer there"), "{reason}");
    // Those of another file are not taken for them.
    let other = cp.request_pictures(FileVersionId(3), &wanted(4000)).await;
    assert!(other.unwrap()[0].is_err());
    assert_eq!(tickets(&cp).await.len(), before, "they are taken once");
}

#[tokio::test]
async fn a_report_waits_until_the_pictures_are_taken() {
    let (cp, _tmp) = job().await;
    scored(&cp).await;
    let take = async {
        loop {
            let (id, sent) = tickets(&cp).await.pop().unwrap();
            if sent["operation"] == "take_pictures" {
                finish(&cp, id, "leased", None).await;
                tokio::time::sleep(POLL_INTERVAL + POLL_INTERVAL).await;
                let result = json!({"original": "/9j/AAAA", "converted": "/9j/BBBB"});
                return finish(&cp, id, "succeeded", Some(result)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    let (report, ()) = tokio::join!(cp.quality_report(JOB), take);
    assert!(report.unwrap().files[0].scenes[0].pictures.is_ok());
}

#[tokio::test]
async fn pictures_that_failed_are_asked_for_again() {
    let (cp, _tmp) = job().await;
    let ticket = requested(&cp, 4000).await.unwrap();
    assert_eq!(requested(&cp, 4000).await, Ok(ticket));
    let other = requested(&cp, 8000).await.unwrap();
    assert_ne!(other, ticket);

    finish(&cp, ticket.0, "failed", None).await;
    let mut gone_since = BTreeMap::new();
    let found = cp.taken_pictures(ticket, &mut gone_since).await.unwrap();
    assert_eq!(found, Err("no reason was recorded".to_owned()));
    let again = requested(&cp, 4000).await.unwrap();
    assert!(![ticket, other].contains(&again));

    finish(&cp, again.0, "succeeded", Some(json!({"original": "x"}))).await;
    let found = cp.taken_pictures(again, &mut gone_since).await.unwrap();
    let reason = found.unwrap_err();
    assert!(reason.contains("cannot be read"), "{reason}");
}

#[tokio::test]
async fn a_scene_says_why_it_has_no_pictures() {
    let (cp, _tmp) = job().await;
    scored(&cp).await;
    let ticket = requested(&cp, 0).await.unwrap();
    run(
        &cp,
        "DELETE FROM worker_capabilities WHERE operation = 'take_pictures'",
    )
    .await;
    let missing = "add take_pictures to the operations of its FFmpeg worker";
    let reason = reported_scene(&cp).await.pictures.unwrap_err();
    assert!(reason.contains(missing), "{reason}");

    // One that was asked for already waits for the worker, but not for ever.
    let long_ago = Instant::now().checked_sub(WAIT_FOR_WORKER).unwrap();
    let mut gone_since = BTreeMap::from([(NodeId(9_000_001), long_ago)]);
    let found = cp.taken_pictures(ticket, &mut gone_since).await.unwrap();
    assert!(found.unwrap_err().contains(missing));
    assert_eq!(state(&cp, ticket).await, "failed");

    run(
        &cp,
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 1",
    )
    .await;
    let reason = reported_scene(&cp).await.pictures.unwrap_err();
    assert!(
        reason.contains("the original is no longer there"),
        "{reason}"
    );
}

async fn state(cp: &ControlPlane, ticket: TicketId) -> String {
    sqlx::query_scalar("SELECT state FROM tickets WHERE id = ?")
        .bind(i64::try_from(ticket.0).unwrap())
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

/// Otherwise the next report would find and wait for it again.
#[tokio::test]
async fn a_ticket_that_cannot_start_any_more_is_ended() {
    let retire = "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 1";
    let retire_node = "UPDATE nodes SET status = 'retired', retired_at = '2026-01-01T00:00:00Z' \
         WHERE id = 9000001";
    // The files belong to another node, whose worker takes pictures too.
    let move_owner = "UPDATE library_roots SET owner_node_id = 1";
    for (change, again, waiting) in [
        (
            retire,
            "original is no longer there",
            "invalid state: retired",
        ),
        (retire_node, "is not available", "was retired"),
        (
            move_owner,
            "node 1 has no running",
            "belong to node 9000001",
        ),
    ] {
        let (cp, _tmp) = job().await;
        for sql in [
            "INSERT INTO nodes SELECT 1, 'other', kind, status, registered_at, last_seen_at, \
                 retired_at, heartbeat_ttl_seconds, auth_token_hash, auth_token_hint, metadata, \
                 epoch, NULL FROM nodes WHERE id = 9000001",
            "INSERT INTO node_incarnations VALUES ('other', 1, 'active', '2026-01-01T00:00:00Z', \
                 '2026-01-01T00:00:00Z', NULL, NULL)",
        ] {
            run(&cp, sql).await;
        }
        let first = requested(&cp, 4000).await.unwrap();
        let second = requested(&cp, 8000).await.unwrap();
        run(&cp, change).await;

        let reason = requested(&cp, 4000).await.unwrap_err();
        assert!(reason.contains(again), "{reason}");
        assert_eq!(state(&cp, first).await, "failed");

        // One that a report waits for already.
        assert_eq!(state(&cp, second).await, "ready");
        let mut gone_since = BTreeMap::new();
        let taken = on_one_connection(&cp, cp.taken_pictures(second, &mut gone_since));
        let reason = taken.await.unwrap().unwrap_err();
        assert!(reason.contains(waiting), "{reason}");
        assert_eq!(state(&cp, second).await, "failed");
        let mut tx = begin_read_only(&cp.pool, "test").await.unwrap();
        assert_eq!(cp.why_failed_in_tx(&mut tx, second).await.unwrap(), reason);
    }
}

/// Another report can wait for it. The worker comes back when its agent was only started again.
#[tokio::test]
async fn a_ticket_whose_worker_is_only_away_is_kept() {
    let node = NodeId(9_000_001);
    for away in [
        "UPDATE workers SET status = 'stale'",
        "UPDATE node_incarnations SET status = 'failed', ended_at = '2026-01-01T00:00:00Z'",
    ] {
        let (cp, _tmp) = job().await;
        let ticket = requested(&cp, 4000).await.unwrap();
        run(&cp, "UPDATE workers SET status = 'stale'").await;
        run(&cp, away).await;

        assert_eq!(requested(&cp, 4000).await, Ok(ticket), "{away}");
        assert_eq!(state(&cp, ticket).await, "ready");

        let long_ago = Instant::now().checked_sub(WAIT_FOR_WORKER).unwrap();
        let mut gone_since = BTreeMap::from([(node, long_ago)]);
        let taken = on_one_connection(&cp, cp.taken_pictures(ticket, &mut gone_since));
        let reason = taken.await.unwrap().unwrap_err();
        assert!(reason.contains("no running worker"), "{reason}");
        assert_eq!(state(&cp, ticket).await, "failed");
        let again = requested(&cp, 4000).await.unwrap_err();
        assert!(!again.is_empty());
    }
}

#[tokio::test]
async fn a_scene_at_an_impossible_time_does_not_stop_the_report() {
    let (cp, _tmp) = job().await;
    let mut scenes = wanted(1 << 63);
    scenes.extend(wanted(4000));
    let answers = cp.request_pictures(CONVERTED, &scenes).await.unwrap();
    assert!(answers[1].is_ok());
}

#[tokio::test]
async fn files_without_scores_are_in_the_report() {
    let (cp, _tmp) = job().await;
    let report = cp.quality_report(JOB).await.unwrap();
    assert_eq!(report.files[0].path, FILM);
    assert_eq!(report.files[0].check, None);
    assert_eq!(report.files[0].scenes, []);
    assert_eq!(tickets(&cp).await, []);

    // The converted file is gone.
    run(
        &cp,
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 2",
    )
    .await;
    let report = cp.quality_report(JOB).await.unwrap();
    assert_eq!((report.files.len(), report.not_converted), (0, 2));
    refused(
        cp.quality_report(JobId(71)).await,
        ErrorCode::NotFound,
        "71",
    );
}

#[tokio::test]
async fn the_weakest_scenes_of_a_missed_limit_come_first() {
    let (cp, _tmp) = job().await;
    scored(&cp).await;
    let mut check = cp.newest_quality_check(FILM, None).await.unwrap();
    let ScorerState::Scored { measures, .. } = check.scorers[0].state.clone() else {
        unreachable!("it was scored");
    };
    let outcome = |scorer: &str, scenes: &[ScoredScene]| ScorerOutcome {
        scorer: scorer.to_owned(),
        state: ScorerState::Scored {
            version: "1".to_owned(),
            scored_at: String::new(),
            measures: measures.clone(),
            weakest_scenes: scenes.to_vec(),
        },
    };
    let chosen = |check: &QualityCheck| -> Vec<_> {
        weakest_scenes(check)
            .into_iter()
            .map(|chosen| (chosen.scorer, chosen.scene.start_ms))
            .collect()
    };
    let named = |scenes: &[(&str, u64)]| -> Vec<_> {
        scenes
            .iter()
            .map(|(s, at)| ((*s).to_owned(), *at))
            .collect()
    };
    check.scorers = vec![
        outcome("banding", &[scene("average", 0), scene("average", 40_000)]),
        ScorerOutcome {
            scorer: "failed".to_owned(),
            state: ScorerState::Failed {
                reason: String::new(),
            },
        },
        // The first overlaps the one of banding, the next one only touches it.
        outcome(
            "vmaf",
            &[
                scene("average", 3999),
                scene("average", 4000),
                scene("average", 80_000),
            ],
        ),
    ];
    let expected = named(&[("banding", 0), ("banding", 40_000), ("vmaf", 4000)]);
    assert_eq!(chosen(&check), expected);

    // The value of both is 94.57.
    check.limits = ["vmaf.average >= 95", "banding.average >= 90"]
        .map(|limit| limit.parse::<QualityLimit>().unwrap())
        .to_vec();
    let expected = named(&[("vmaf", 3999), ("banding", 40_000), ("vmaf", 80_000)]);
    assert_eq!(chosen(&check), expected);

    check.scorers.truncate(2);
    assert_eq!(
        chosen(&check),
        named(&[("banding", 0), ("banding", 40_000)])
    );
}
