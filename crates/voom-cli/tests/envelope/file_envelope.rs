#![expect(
    clippy::unwrap_used,
    reason = "integration tests favor unwrap over plumbing Result<()> through every assertion"
)]

use std::process::Command;

use serde_json::Value;
use voom_test_support::TempDatabase;

fn voom(url: &str, args: &[&str]) -> (Option<i32>, Value) {
    command(url, &["file", "explain"], args)
}

fn command(url: &str, command: &[&str], args: &[&str]) -> (Option<i32>, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_voom"))
        .args(["--database-url", url])
        .args(command)
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code(),
        serde_json::from_slice(&output.stdout).unwrap(),
    )
}

async fn database() -> (TempDatabase, String) {
    let tmp = TempDatabase::new().unwrap();
    let url = voom_store::test_support::sqlite_url_for(tmp.path());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    voom_store::test_support::seed_synthetic_rooted_locations(&pool, 1, 1)
        .await
        .unwrap();
    pool.close().await;
    (tmp, url)
}

#[tokio::test]
async fn a_known_path_is_explained() {
    let (_tmp, url) = database().await;

    let (code, json) = voom(&url, &["/synthetic-1.mkv", "--root", "9000001"]);

    assert_eq!(code, Some(0), "{json}");
    assert_eq!(json["command"], "file");
    assert_eq!(json["data"]["versions"][0]["file_version_id"], 1);
    assert_eq!(json["data"]["runs"], serde_json::json!([]));
    assert_eq!(json["data"]["checks"], serde_json::json!([]));
    assert_eq!(json["data"]["replacements"], serde_json::json!([]));
}

#[tokio::test]
async fn an_unknown_path_or_record_is_not_found() {
    let (_tmp, url) = database().await;

    for args in [["/absent.mkv"].as_slice(), &["--record", "5"]] {
        let (code, json) = voom(&url, args);
        assert_eq!(code, Some(2), "{json}");
        assert_eq!(json["error"]["code"], "NOT_FOUND");
    }
}

#[test]
fn a_path_or_a_record_is_required_but_not_both() {
    for args in [[].as_slice(), &["/a.mkv", "--record", "5"]] {
        let (code, json) = voom("sqlite:///unused", args);
        assert_eq!(code, Some(1), "{json}");
        assert_eq!(json["error"]["code"], "BAD_ARGS");
    }
}

#[tokio::test]
async fn a_check_without_a_finished_file_is_refused() {
    let (_tmp, url) = database().await;

    for args in [
        ["/synthetic-1.mkv"].as_slice(),
        &["/absent.mkv", "--no-wait"],
    ] {
        let (code, json) = command(&url, &["original", "check"], args);
        assert_eq!(code, Some(2), "{json}");
        assert_eq!(json["command"], "original");
        assert_eq!(json["error"]["code"], "NOT_FOUND");
    }
}

#[tokio::test]
async fn originals_that_cannot_be_moved_are_refused_and_named() {
    let (_tmp, url) = database().await;

    for (moves, args, code) in [
        ("replace", ["/synthetic-1.mkv"].as_slice(), "NOT_FOUND"),
        ("undo", &["/synthetic-1.mkv"], "NOT_FOUND"),
        ("replace", &["--job", "7"], "NOT_FOUND"),
        ("undo", &["--job", "7"], "NOT_FOUND"),
    ] {
        let (exit, json) = command(&url, &["original", moves], args);
        assert_eq!(exit, Some(2), "{json}");
        assert_eq!(json["error"]["code"], code, "{json}");
    }
    for args in [[].as_slice(), &["/a.mkv", "--job", "7"]] {
        let (exit, json) = command(&url, &["original", "replace"], args);
        assert_eq!(exit, Some(1), "{json}");
        assert_eq!(json["error"]["code"], "BAD_ARGS");
    }
    let (exit, json) = command(&url, &["original", "list"], &[]);
    assert_eq!(exit, Some(0), "{json}");
    assert_eq!(json["data"]["replacements"], serde_json::json!([]));
    let (exit, json) = command(&url, &["original", "purge"], &[]);
    assert_eq!(exit, Some(0), "{json}");
    let nothing = serde_json::json!({"deleted": 0, "not_deleted": 0, "files": []});
    assert_eq!(json["data"], nothing);
}

#[tokio::test]
async fn a_library_root_allows_to_replace_originals_for_a_number_of_days() {
    let (_tmp, url) = database().await;
    let update = ["library", "root", "update", "--root-id", "9000001"];

    for (args, days) in [
        (["--hold-originals-days"].as_slice(), Some(30)),
        (&["--hold-originals-days", "1"], Some(1)),
        (&["--stability-seconds", "9"], Some(1)),
        (&["--clear-hold-originals-days"], None),
    ] {
        let (exit, json) = command(&url, &update, args);
        assert_eq!(exit, Some(0), "{json}");
        assert_eq!(json["data"]["hold_originals_days"], serde_json::json!(days));
        let (_, json) = command(&url, &["original", "list"], &[]);
        let storage = &json["data"]["storage"][0];
        assert_eq!(storage["hold_originals_days"], serde_json::json!(days));
    }
    let (exit, json) = command(&url, &update, &["--hold-originals-days", "0"]);
    assert_eq!(exit, Some(1), "{json}");
}

#[tokio::test]
async fn files_without_scores_or_an_original_are_named() {
    let (_tmp, url) = database().await;

    for args in [
        ["score", "/synthetic-1.mkv"].as_slice(),
        &["score", "/absent.mkv", "--scorer", "vmaf", "--no-wait"],
        &["score", "--job", "7"],
        &["list", "--job", "7"],
        &["show", "/synthetic-1.mkv"],
        &["accept", "/synthetic-1.mkv"],
        &["reject", "/synthetic-1.mkv"],
        &["report", "--job", "7", "--output", "/never-written.html"],
    ] {
        let (exit, json) = command(&url, &["quality"], args);
        assert_eq!(exit, Some(2), "{args:?}: {json}");
        assert_eq!(json["command"], "quality");
        assert_eq!(json["error"]["code"], "NOT_FOUND", "{json}");
    }
    let args = ["list", "--require", "banding.added <= 2"];
    let (exit, json) = command(&url, &["quality"], &args);
    assert_eq!(exit, Some(0), "{json}");
    assert_eq!(json["data"], serde_json::json!({"files": []}));
}

#[test]
fn a_score_needs_one_selection_and_a_limit_a_measure() {
    for args in [
        ["score"].as_slice(),
        &["score", "/a.mkv", "--job", "7"],
        &["list", "--require", "vmaf >= 93"],
        &["list", "--verdict", "bad"],
        &["accept"],
        &["report", "--job", "7"],
        &["report", "--output", "a.html"],
    ] {
        let (exit, json) = command("sqlite:///unused", &["quality"], args);
        assert_eq!(exit, Some(1), "{json}");
        assert_eq!(json["error"]["code"], "BAD_ARGS", "{json}");
    }
}

#[tokio::test]
async fn a_failed_scorer_is_shown_with_the_scores_of_the_others() {
    let (_tmp, url) = database().await;
    let pool = voom_store::connect(&url).await.unwrap();
    for sql in [
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
             produced_from_version_id, created_at, epoch) \
         VALUES (2, 1, 'b', 1, 'transcode', 1, '2026-01-01T00:00:00Z', 0)",
        "INSERT INTO file_locations (file_version_id, address_state, storage_root_id, \
             provider_relative_locator, observed_at, epoch) \
         VALUES (2, 'rooted', 9000001, 'new.mkv', '2026-01-01T00:00:00Z', 0)",
        "INSERT INTO tickets (id, kind, state, priority, payload, max_attempts, \
             next_eligible_at, created_at, state_changed_at) \
         VALUES (5, 'k', 'failed', 0, '{}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z')",
        "INSERT INTO quality_checks (id, file_version_id, original_version_id, requested_at) VALUES (3, 2, 1, '2026-01-01T00:00:00Z')",
        "INSERT INTO quality_check_scorers (check_id, scorer, ticket_id, failed, \
             scorer_version, measures, scenes, scored_at) VALUES (3, 'vmaf', 5, NULL, '1', \
             '[{\"name\": \"average\", \"better\": \"higher\", \"min\": 0, \"max\": 100, \
                \"meaning\": \"m\", \"value\": 9457}]', '[]', '2026-01-01T00:00:00Z')",
        "INSERT INTO quality_check_scorers (check_id, scorer, ticket_id) VALUES (3, 'banding', 5)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let (exit, json) = command(&url, &["quality"], &["show", "/synthetic-1.mkv"]);

    assert_eq!(exit, Some(0), "{json}");
    let scorers = &json["data"]["scorers"];
    assert_eq!(scorers[0]["state"], "failed");
    assert_eq!(scorers[1]["measures"][0]["value"], 94.57);
    let args = ["list", "--require", "vmaf.average >= 95"];
    let (_, json) = command(&url, &["quality"], &args);
    let missed = &json["data"]["files"][0]["missed"][0];
    assert_eq!(missed, "vmaf.average is 94.57, wanted at least 95");

    let pool = voom_store::connect(&url).await.unwrap();
    for sql in [
        "UPDATE quality_checks SET limits = '[\"banding.added <= 2\"]', needs_review = 1, \
             verdict = 'not_scored'",
        "UPDATE quality_check_scorers SET verdict = 'not_scored' WHERE scorer = 'banding'",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    for (verdict, files) in [("not_scored", 1), ("low", 0), ("passed", 0)] {
        let (_, json) = command(&url, &["quality"], &["list", "--verdict", verdict]);
        let listed = json["data"]["files"].as_array().unwrap();
        assert_eq!(listed.len(), files, "{json}");
    }
    for (action, accepted) in [("accept", true), ("reject", false)] {
        let (exit, json) = command(&url, &["quality"], &[action, "/synthetic-1.mkv"]);
        assert_eq!(exit, Some(0), "{json}");
        assert_eq!(json["data"]["verdict"], "not_scored");
        assert_eq!(json["data"]["limits"][0], "banding.added <= 2");
        assert_eq!(json["data"]["decision"]["accepted"], accepted);
    }
}

#[tokio::test]
async fn a_report_is_written_once() {
    let (_tmp, url) = database().await;
    let pool = voom_store::connect(&url).await.unwrap();
    for sql in [
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
             produced_from_version_id, created_at, epoch) \
         VALUES (2, 1, 'b', 1, 'transcode', 1, '2026-01-01T00:00:00Z', 0)",
        "INSERT INTO file_locations (file_version_id, address_state, storage_root_id, \
             provider_relative_locator, observed_at, epoch) \
         VALUES (2, 'rooted', 9000001, 'new.mkv', '2026-01-01T00:00:00Z', 0)",
        "INSERT INTO jobs (id, kind, state, created_at, updated_at) \
         VALUES (70, 'k', 'succeeded', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO workflow_file_run_starts VALUES (70, 'film', 1, 0)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name).to_string_lossy().into_owned();
    let output = path("report.html");
    let report = ["quality", "report", "--job", "70", "--output"];

    let (exit, json) = command(&url, &report, &[&output]);

    assert_eq!(exit, Some(2), "{json}");
    assert_eq!(json["status"], "ok");
    assert_eq!(
        json["data"],
        serde_json::json!({"output": output, "files": 1, "scenes": 0, "not_converted": 0,
            "not_scored": ["/new.mkv"], "without_pictures": []})
    );
    let page = std::fs::read_to_string(&output).unwrap();
    assert!(page.contains("Quality report for job 70"), "{page}");
    assert!(page.contains("new.mkv"), "{page}");

    std::os::unix::fs::symlink(path("nowhere"), path("link.html")).unwrap();
    for (name, reason) in [
        ("report.html", "it is already there"),
        ("link.html", "it is already there"),
        ("none/report.html", "its folder is not there"),
    ] {
        let (exit, json) = command(&url, &report, &[&path(name)]);
        assert_eq!(exit, Some(2), "{json}");
        assert_eq!(json["error"]["code"], "CONFIG_INVALID", "{json}");
        let message = json["error"]["message"].as_str().unwrap();
        assert!(message.contains(reason), "{message}");
    }
    assert_eq!(std::fs::read_to_string(&output).unwrap(), page);

    // With scores of everything the exit code is 0.
    for sql in [
        "INSERT INTO tickets (id, kind, state, priority, payload, max_attempts, \
             next_eligible_at, created_at, state_changed_at) \
         VALUES (5, 'k', 'succeeded', 0, '{}', 1, '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO quality_checks (id, file_version_id, original_version_id, requested_at) \
         VALUES (3, 2, 1, '2026-01-01T00:00:00Z')",
        "INSERT INTO quality_check_scorers (check_id, scorer, ticket_id, failed, \
             scorer_version, measures, scenes, scored_at) VALUES (3, 'vmaf', 5, NULL, '1', \
             '[{\"name\": \"average\", \"better\": \"higher\", \"min\": 0, \"max\": 100, \
                \"meaning\": \"m\", \"value\": 9457}]', '[]', '2026-01-01T00:00:00Z')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let (exit, json) = command(&url, &report, &[&path("scored.html")]);
    assert_eq!(exit, Some(0), "{json}");
    sqlx::query(
        "UPDATE quality_check_scorers SET scenes = \
         '[{\"measure\": \"average\", \"start_ms\": 4000, \"length_ms\": 4000, \"value\": 9000}]'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (exit, json) = command(&url, &report, &[&path("scenes.html")]);
    assert_eq!(exit, Some(2), "{json}");
    let scene = &json["data"]["without_pictures"][0];
    assert_eq!(scene["path"], "/new.mkv");
    assert_eq!(scene["start_ms"], 4000);
    assert!(scene["reason"].is_string(), "{json}");
}
