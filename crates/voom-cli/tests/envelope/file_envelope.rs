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
