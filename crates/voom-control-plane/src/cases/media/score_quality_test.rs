use serde_json::json;
use voom_core::ErrorCode;

use super::*;
use crate::cases::cp;
use crate::cases::media::check_original::tests::{converted_file, finish, run};
use crate::cases::media::explain::ExplainSubject;

const FILM: &str = "/synthetic-2.mkv";

fn description(name: &str) -> Value {
    let measure = |name: &str, better: &str, max: i32| json!({"name": name, "better": better, "min": 0, "max": max, "meaning": "m"});
    let measures = match name {
        "banding" => vec![measure("added", "lower", 24)],
        _ => vec![measure("average", "higher", 100)],
    };
    json!({"name": name, "version": "1", "measures": measures})
}

/// Worker `id` runs on the node of the files, and has these scorers.
async fn scoring_worker(cp: &ControlPlane, id: i64, scorers: &[&str]) {
    let listed: Vec<_> = scorers.iter().map(|name| description(name)).collect();
    for sql in [
        "INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at, node_id) \
         VALUES (?1, 'w' || ?1, 'local', 'active', '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z', 9000001)",
        "INSERT INTO worker_capabilities (worker_id, operation, codecs, hardware, \
             artifact_access, extra) VALUES (?1, 'score_quality', '[]', '[]', '[]', ?2)",
        "INSERT INTO worker_grants (worker_id, can_execute, can_access_read, can_access_write, \
             denies, max_parallel) \
         VALUES (?1, '[\"score_quality\"]', '[]', '[]', '[]', '{\"score_quality\":1}')",
    ] {
        let mut query = sqlx::query(sql).bind(id);
        if sql.contains("?2") {
            query = query.bind(json!({SCORERS: listed}).to_string());
        }
        query.execute(cp.pool_for_test()).await.unwrap();
    }
}

/// The newest facts of a file version.
async fn video(cp: &ControlPlane, version: i64, height: u32, interlaced: Value) {
    let facts = json!({"streams": [
        {"kind": "video", "width": 9, "height": 9, "disposition": {"attached_pic": true}},
        {"kind": "video", "width": 720, "height": height, "interlaced": interlaced},
    ]});
    sqlx::query(
        "INSERT INTO media_snapshots (file_version_id, probed_at, payload) \
         VALUES (?, '2026-01-01T00:00:00Z', ?)",
    )
    .bind(version)
    .bind(facts.to_string())
    .execute(cp.pool_for_test())
    .await
    .unwrap();
}

/// A converted file, and a worker with these scorers.
async fn film(scorers: &[&str]) -> (ControlPlane, voom_test_support::TempDatabase) {
    let (cp, tmp) = cp().await;
    converted_file(&cp).await;
    video(&cp, 1, 480, json!(false)).await;
    video(&cp, 2, 480, json!(false)).await;
    scoring_worker(&cp, 4, scorers).await;
    (cp, tmp)
}

async fn tickets(cp: &ControlPlane) -> Vec<(u64, Value)> {
    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, payload FROM tickets ORDER BY id")
        .fetch_all(cp.pool_for_test())
        .await
        .unwrap();
    let dispatch = |payload: &str| {
        let payload: Value = serde_json::from_str(payload).unwrap();
        payload["rendered_payload"]["media_dispatch"].clone()
    };
    rows.iter()
        .map(|(id, payload)| (id.unsigned_abs(), dispatch(payload)))
        .collect()
}

async fn request(cp: &ControlPlane, scorers: &[&str]) -> Result<u64, VoomError> {
    let scorers: Vec<_> = scorers.iter().map(|name| (*name).to_owned()).collect();
    cp.request_quality_check(FILM, None, &scorers).await
}

/// Stores the value of the only measure of a scorer.
async fn store(cp: &ControlPlane, ticket: u64, scorer: &str, value: i64) {
    let description: ScorerDescription = serde_json::from_value(description(scorer)).unwrap();
    let measure = StoredMeasure::new(&description.measures[0], Hundredths(value));
    let scenes =
        json!([{"measure": measure.name, "start_ms": 4000, "length_ms": 4000, "value": value}]);
    let scores = ScoresRecord {
        version: "1".to_owned(),
        measures: json!([measure]),
        scenes,
        scored_at: cp.clock().now(),
    };
    let mut tx = begin_read_then_write(&cp.pool, "test").await.unwrap();
    cp.quality_checks()
        .record_scores_in_tx(&mut tx, TicketId(ticket), scorer, &scores)
        .await
        .unwrap();
    commit_tx(tx).await.unwrap();
    finish(cp, ticket, "succeeded", None).await;
}

fn refused(result: Result<impl std::fmt::Debug, VoomError>, code: ErrorCode, reason: &str) {
    let error = result.unwrap_err();
    assert_eq!(error.error_code(), code, "{error}");
    assert!(error.to_string().contains(reason), "{error}");
}

#[tokio::test]
async fn a_worker_gets_all_of_its_scorers_in_one_ticket() {
    let (cp, _tmp) = film(&["banding", "vmaf"]).await;
    scoring_worker(&cp, 5, &["acme.faces", "vmaf"]).await;

    let all = request(&cp, &[]).await.unwrap();
    let one = request(&cp, &["vmaf"]).await.unwrap();

    let tickets = tickets(&cp).await;
    let scorers: Vec<_> = tickets.iter().map(|(_, sent)| &sent[SCORERS]).collect();
    let expected = [
        &json!(["banding", "vmaf"]),
        &json!(["acme.faces"]),
        &json!(["vmaf"]),
    ];
    assert_eq!(scorers, expected);
    let sent = &tickets[0].1;
    assert_eq!(
        sent["source"]["provider_relative_locator"],
        "synthetic-2.mkv"
    );
    assert_eq!(
        sent["original"]["provider_relative_locator"],
        "synthetic-1.mkv"
    );
    for (check, names) in [
        (all, &["acme.faces", "banding", "vmaf"][..]),
        (one, &["vmaf"]),
    ] {
        let found = cp.quality_check(check).await.unwrap();
        let found_names: Vec<_> = found.scorers.iter().map(|s| s.scorer.as_str()).collect();
        assert_eq!(found_names, names);
        assert!(
            found
                .scorers
                .iter()
                .all(|s| s.state == ScorerState::Waiting)
        );
    }
}

#[tokio::test]
async fn a_check_that_nothing_can_do_is_not_stored() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    let missing = request(&cp, &["vmaf", "acme.faces"]).await;
    refused(
        missing,
        ErrorCode::ConfigInvalid,
        "no running worker of node 9000001 has scorer `acme.faces`; it has: vmaf",
    );
    // The files are on node 9000001, so a worker of another node does not count.
    scoring_worker(&cp, 5, &["acme.faces"]).await;
    run(
        &cp,
        "INSERT INTO nodes (id, name, kind, status, registered_at, last_seen_at, \
             heartbeat_ttl_seconds, auth_token_hash, auth_token_hint) \
         VALUES (2, 'other', 'remote', 'active', '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z', 60, 'h', 'h')",
    )
    .await;
    run(&cp, "UPDATE workers SET node_id = 2 WHERE id = 5").await;
    refused(
        request(&cp, &["acme.faces"]).await,
        ErrorCode::ConfigInvalid,
        "it has: vmaf",
    );
    run(
        &cp,
        "INSERT INTO original_swaps (id, file_asset_id, original_version_id, \
             converted_version_id, check_ticket_id, storage_root_id, original_locator, \
             held_locator, converted_root_id, converted_locator, title_locator, undone_locator, \
             state, requested_at, changed_at) \
         SELECT 1, 1, 1, 2, 1, storage_root_id, 'a', 'b', storage_root_id, 'c', 'd', 'e', \
             'replacing', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' FROM file_locations WHERE id = 1",
    )
    .await;
    refused(
        request(&cp, &[]).await,
        ErrorCode::Conflict,
        "replacement 1 is moving the files",
    );
    run(&cp, "DELETE FROM original_swaps").await;
    run(&cp, "DELETE FROM media_snapshots").await;
    refused(
        request(&cp, &[]).await,
        ErrorCode::ConfigInvalid,
        "no video is known in /synthetic-1.mkv; scan it again",
    );
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    refused(
        request(&cp, &[]).await,
        ErrorCode::ConfigInvalid,
        "add score_quality to the operations",
    );
    assert_eq!(tickets(&cp).await, []);
    assert_eq!(cp.list_quality_checks(None, &[]).await.unwrap(), []);
    refused(
        cp.newest_quality_check(FILM, None).await,
        ErrorCode::NotFound,
        "was not scored",
    );
    refused(cp.quality_check(7).await, ErrorCode::NotFound, "check 7");
}

#[tokio::test]
async fn a_waiting_check_says_when_its_worker_is_gone() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    let check = request(&cp, &[]).await.unwrap();
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    refused(
        cp.quality_check(check).await,
        ErrorCode::ConfigInvalid,
        "no running worker",
    );
    // A worker that starts again is waited for, but only once for many checks.
    let mut gone_since = None;
    let come_back = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        run(&cp, "UPDATE workers SET status = 'active'").await;
        run(&cp, "UPDATE tickets SET state = 'failed'").await;
    };
    let (found, ()) = tokio::join!(cp.finished_quality_check(check, &mut gone_since), come_back);
    assert_ne!(found.unwrap().scorers[0].state, ScorerState::Waiting);
    run(&cp, "UPDATE workers SET status = 'stale'").await;
    run(&cp, "UPDATE tickets SET state = 'ready'").await;
    gone_since = Instant::now().checked_sub(WAIT_FOR_WORKER);
    refused(
        cp.finished_quality_check(check, &mut gone_since).await,
        ErrorCode::ConfigInvalid,
        "no running worker",
    );
    // A worker that has started it finishes it.
    run(&cp, "UPDATE tickets SET state = 'leased'").await;
    let found = cp.quality_check(check).await.unwrap();
    assert_eq!(found.scorers[0].state, ScorerState::Waiting);
}

#[tokio::test]
async fn the_worker_is_told_what_the_conversion_changed_on_purpose() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    let encode = "INSERT INTO tickets (id, kind, state, priority, payload, result, max_attempts, \
             next_eligible_at, created_at, state_changed_at) \
         VALUES (90, 'synthetic.workflow.operation.transcode_video', 'succeeded', 0, \
             '{\"rendered_payload\": {\"resolved_profile\": {\"deinterlace\": \"auto\"}}}', \
             '{\"status\": \"transcoded\"}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z')";
    let sent = async || {
        request(&cp, &[]).await.unwrap();
        tickets(&cp).await.pop().unwrap().1["changes"].clone()
    };
    let unchanged = json!({"deinterlaced": false, "new_size": null});
    // It was not encoded to be progressive.
    video(&cp, 1, 480, json!(true)).await;
    assert_eq!(sent().await, unchanged);

    for sql in crate::cases::media::original_swaps::tests::CONVERSION {
        run(&cp, sql).await;
    }
    video(&cp, 2, 480, json!(false)).await;
    run(&cp, encode).await;
    assert_eq!(sent().await["deinterlaced"], true);
    // A second encode has nothing left to do, but the original is still interlaced.
    run(
        &cp,
        "INSERT INTO tickets (id, kind, state, priority, payload, result, max_attempts, \
             next_eligible_at, created_at, state_changed_at) \
         SELECT 1000, kind, state, priority, replace(payload, 'auto', 'off'), result, max_attempts, \
             next_eligible_at, created_at, state_changed_at FROM tickets WHERE id = 90",
    )
    .await;
    run(
        &cp,
        "UPDATE workflow_file_phase_summaries SET ticket_ids = '[90, 1000]'",
    )
    .await;
    assert_eq!(sent().await["deinterlaced"], true);
    video(&cp, 1, 480, json!(false)).await;
    assert_eq!(sent().await, unchanged);
    // Older scans did not say it, and `auto` treats such a video.
    video(&cp, 1, 960, Value::Null).await;
    let both = json!({"deinterlaced": true, "new_size": {"width": 720, "height": 480}});
    assert_eq!(sent().await, both);
}

#[tokio::test]
async fn scores_and_failures_are_shown_for_both_files() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    scoring_worker(&cp, 5, &["banding"]).await;
    let check = request(&cp, &[]).await.unwrap();
    let tickets = tickets(&cp).await;
    store(&cp, tickets[0].0, "vmaf", 9457).await;
    finish(&cp, tickets[1].0, "failed", None).await;

    let found = cp.finished_quality_check(check, &mut None).await.unwrap();

    assert_eq!(found.path.as_deref(), Some(FILM));
    let shown = serde_json::to_value(&found.scorers).unwrap();
    assert_eq!(
        shown[0],
        json!({"scorer": "banding", "state": "failed", "reason": "no reason was recorded"})
    );
    assert_eq!(shown[1]["state"], "scored");
    assert_eq!(shown[1]["measures"][0]["value"], 94.57);
    assert_eq!(shown[1]["measures"][0]["meaning"], "m");
    assert_eq!(
        shown[1]["weakest_scenes"],
        json!([{"measure": "average", "start_ms": 4000, "length_ms": 4000, "value": 94.57}])
    );
    for path in ["/synthetic-1.mkv", FILM] {
        assert_eq!(cp.newest_quality_check(path, None).await.unwrap(), found);
        let subject = ExplainSubject::Path {
            path: path.to_owned(),
            root: None,
        };
        let explained = cp.explain_file(&subject).await.unwrap();
        let records: BTreeSet<_> = explained.scoring.iter().map(|work| work.record).collect();
        assert_eq!(records, [tickets[0].0, tickets[1].0].into());
        assert_eq!(explained.checks, []);
    }
    // The scores stay when the original is gone.
    run(
        &cp,
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 1",
    )
    .await;
    assert_eq!(cp.newest_quality_check(FILM, None).await.unwrap(), found);
    assert_eq!(cp.list_quality_checks(None, &[]).await.unwrap(), [found]);
}

#[tokio::test]
async fn one_result_can_have_scores_and_a_failure() {
    let (cp, _tmp) = film(&["banding", "vmaf"]).await;
    let check = request(&cp, &[]).await.unwrap();
    let mut tx = begin_read_then_write(&cp.pool, "test").await.unwrap();
    let ticket = cp.tickets().get_in_tx(&mut tx, TicketId(1)).await.unwrap();
    let ticket = ticket.unwrap();
    let offered = cp.scorers_of_worker_in_tx(&mut tx, WorkerId(4)).await;
    let result = json!({
        "scores": [{"scorer": "vmaf", "version": "1", "values": {"average": 9000}}],
        "not_scored": [{"scorer": "banding", "reason": "the picture is too small"}],
    });
    ReceivedScores::new(&ticket, &offered.unwrap(), &result)
        .unwrap()
        .store_in_tx(&cp, &mut tx, ticket.id)
        .await
        .unwrap();
    commit_tx(tx).await.unwrap();

    let found = cp.quality_check(check).await.unwrap();
    let failed = ScorerState::Failed {
        reason: "the picture is too small".to_owned(),
    };
    assert_eq!(found.scorers[0].state, failed);
    assert!(matches!(found.scorers[1].state, ScorerState::Scored { .. }));
}

/// Version 8 was made from version 2, and its file is gone.
#[tokio::test]
async fn an_original_leads_to_the_converted_file_that_is_there() {
    let (cp, _tmp) = film(&["vmaf"]).await;
    run(
        &cp,
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
             produced_from_version_id, created_at) \
         SELECT 8, file_asset_id, 'c', 1, 'transcode', 2, created_at \
         FROM file_versions WHERE id = 2",
    )
    .await;
    let check = request(&cp, &[]).await.unwrap();
    let shown = cp.newest_quality_check("/synthetic-1.mkv", None).await;
    assert_eq!(shown.unwrap().check, check);
}

#[tokio::test]
async fn files_that_miss_a_limit_are_listed_with_the_worst_first() {
    let (cp, _tmp) = film(&["banding", "vmaf"]).await;
    run(
        &cp,
        "UPDATE file_versions SET file_asset_id = 3 WHERE id = 3",
    )
    .await;
    run(
        &cp,
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
             produced_from_version_id, created_at, epoch) \
         VALUES (11, 1, 'b', 1, 'transcode', 1, '2026-01-01T00:00:00Z', 0), \
             (12, 1, 'c', 1, 'transcode', 1, '2026-01-01T00:00:00Z', 0)",
    )
    .await;
    // Checks of three files: good, a bit banded, and very banded.
    for (version, vmaf, banding) in [(2, 9600, 100), (11, 9500, 250), (12, 9000, 900)] {
        let check = request(&cp, &[]).await.unwrap();
        let ticket = tickets(&cp).await.pop().unwrap().0;
        store_two(&cp, ticket, vmaf, banding).await;
        sqlx::query("UPDATE quality_checks SET file_version_id = ? WHERE id = ?")
            .bind(version)
            .bind(i64::try_from(check).unwrap())
            .execute(cp.pool_for_test())
            .await
            .unwrap();
    }
    let missed = async |limits: &[&str]| {
        let limits: Vec<QualityLimit> = limits.iter().map(|l| l.parse().unwrap()).collect();
        let found = cp.list_quality_checks(None, &limits).await.unwrap();
        let found = found.into_iter().map(|c| (c.file_version_id, c.missed));
        found.collect::<Vec<_>>()
    };

    assert_eq!(missed(&[]).await.len(), 3);
    assert_eq!(
        missed(&["vmaf.average >= 90", "banding.added <= 9"]).await,
        []
    );
    let found = missed(&["banding.added <= 2", "vmaf.average >= 93"]).await;
    let texts = |texts: &[&str]| texts.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        found,
        [
            (
                12,
                texts(&[
                    "banding.added is 9, wanted at most 2",
                    "vmaf.average is 90, wanted at least 93"
                ])
            ),
            (11, texts(&["banding.added is 2.5, wanted at most 2"])),
        ]
    );
    let unknown = missed(&["acme.faces.found >= 1"]).await;
    assert_eq!(unknown.len(), 3);
    assert_eq!(unknown[0].1, ["acme.faces.found has no value"]);
}

async fn store_two(cp: &ControlPlane, ticket: u64, vmaf: i64, banding: i64) {
    store(cp, ticket, "vmaf", vmaf).await;
    store(cp, ticket, "banding", banding).await;
}

#[tokio::test]
async fn a_job_leads_to_the_newest_converted_file_of_each_film() {
    let library = crate::cases::media::original_swaps::tests::Library::new().await;
    let cp = &library.cp;
    let files = cp.job_files_to_score(JobId(90)).await.unwrap();
    let paths: Vec<_> = files.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, ["/out/Film-1.mkv"]);

    assert_eq!(
        cp.list_quality_checks(Some(JobId(90)), &[]).await.unwrap(),
        []
    );
    refused(
        cp.job_files_to_score(JobId(91)).await,
        ErrorCode::NotFound,
        "91",
    );
    run(
        cp,
        "UPDATE file_locations SET retired_at = '2026-01-01T00:00:00Z' WHERE id = 2",
    )
    .await;
    assert_eq!(cp.job_files_to_score(JobId(90)).await.unwrap(), []);
}

#[tokio::test]
async fn a_held_original_can_still_be_compared() {
    let library = crate::cases::media::original_swaps::tests::Library::new().await;
    let cp = &library.cp;
    library.replaced().await;
    for version in [1, 2] {
        video(cp, version, 480, json!(false)).await;
    }
    scoring_worker(cp, 5, &["vmaf"]).await;

    cp.request_quality_check("/Film.mkv", None, &[])
        .await
        .unwrap();

    let sent = tickets(cp).await.pop().unwrap().1;
    assert_eq!(sent["source"]["provider_relative_locator"], "Film.mkv");
    assert_eq!(
        sent["original"]["provider_relative_locator"],
        ".voom-held/Film.avi.1.voom-held"
    );
    assert_eq!(
        sent["original_expected"]["content_hash"],
        "blake3:synthetic-fixture-1"
    );
    run(cp, "UPDATE original_swaps SET state = 'deleted'").await;
    refused(
        cp.request_quality_check("/Film.mkv", None, &[]).await,
        ErrorCode::NotFound,
        "the original of /Film.mkv is not known or not there",
    );
}

#[test]
fn a_limit_is_a_measure_and_a_number() {
    let limit = |scorer: &str, measure: &str, at_least, value| {
        Ok(QualityLimit {
            scorer: scorer.to_owned(),
            measure: measure.to_owned(),
            at_least,
            value: Hundredths(value),
        })
    };
    for (text, expected) in [
        ("vmaf.average >= 93", limit("vmaf", "average", true, 9300)),
        ("banding.added<=2.5", limit("banding", "added", false, 250)),
        (
            "acme.faces.found >= -0.05",
            limit("acme.faces", "found", true, -5),
        ),
    ] {
        assert_eq!(text.parse(), expected, "{text}");
    }
    for text in [
        "vmaf.average",
        "vmaf >= 93",
        ".average >= 93",
        "vmaf. >= 93",
        "vmaf.average = 93",
        "vmaf.average >= 93 <= 95",
        "vmaf.average >= ",
        "vmaf.average >= 9.123",
        "vmaf.average >= +9",
        "vmaf.average >= 99999999999999999999",
        "vmaf.average low >= 93",
    ] {
        let error = text.parse::<QualityLimit>().unwrap_err();
        assert!(error.contains("is not a limit such as"), "{text}: {error}");
    }
}
