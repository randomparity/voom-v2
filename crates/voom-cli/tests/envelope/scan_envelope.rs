#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests favor unwrap/panic over plumbing Result<()> through every assertion"
)]

//! `voom scan` wire contracts after ADR 0077: the CLI requests a durable scan
//! session (and, without `--no-wait`, polls it to its terminal state). The
//! bytes are read by owner-node workers, so identity rows for downstream
//! policy commands are seeded through the real session chain (`scan_seed`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use voom_control_plane::ControlPlane;
use voom_control_plane::execution::{
    RemoteActivateInput, RemoteWorkerDeclaration, RemoteWorkerReadinessInput,
};
use voom_control_plane::scan::{
    RemoteScanCompleteInput, RemoteScanFailInput, RemoteScanStartInput,
};
use voom_control_plane::workers::RegisterNodeInput;
use voom_core::{
    ArtifactAccessMode, NodeIncarnationId, NodeKind, OperationKind, ScanRequestId, WorkerId,
};
use voom_policy::load_policy_fixture;
use voom_store::repo::execution::leases::{Lease, NewLease};
use voom_store::test_support::sqlite_url_for;
use voom_test_support::TempDatabase;
use voom_test_support::scan_seed::{SeedFile, seed_scanned_files};

/// Fixed incarnation for the waited-scan driver node.
const DRIVER_INCARNATION: &str = "0123456789abcdef0123456789abcdef";
/// Route-level `request_hash` inputs must be lowercase SHA-256-shaped; any
/// stable 64-char lowercase-hex digest satisfies the format gate.
const DRIVER_REQUEST_HASH: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[tokio::test]
async fn scan_request_outputs_durable_session_and_ticket() {
    let seeded = seed().await;

    let output = scan_command(&seeded).arg("--no-wait").output().unwrap();

    assert_status(&output, Some(0));
    let mut json = envelope(output.stdout);
    assert_eq!(json["command"], "scan");
    assert_eq!(json["status"], "ok");
    assert!(json["data"]["scan_session_id"].as_u64().unwrap() > 0);
    assert!(json["data"]["ticket_id"].as_u64().unwrap() > 0);
    redact_common(&mut json);
    insta::assert_json_snapshot!("scan_request_outputs_durable_session_and_ticket", json);
}

#[tokio::test]
async fn inventory_request_uses_the_distinct_scope_without_changing_full_scan_defaults() {
    let seeded = seed().await;
    let output = scan_command(&seeded)
        .args(["--inventory-only", "--no-wait"])
        .output()
        .unwrap();
    assert_status(&output, Some(0));
    let requested = envelope(output.stdout);
    assert_eq!(requested["status"], "ok");
    let cp = ControlPlane::open(&seeded.url).await.unwrap();
    let session = cp
        .scan_session(voom_core::ScanSessionId(
            requested["data"]["scan_session_id"].as_u64().unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(session.scope, voom_core::ScanScope::Inventory);
    let output = Command::new(env!("CARGO_BIN_EXE_voom"))
        .args([
            "--database-url",
            &seeded.url,
            "inventory",
            "list",
            "--root",
            &session.storage_root_id.to_string(),
        ])
        .output()
        .unwrap();
    assert_status(&output, Some(0));
    let listing = envelope(output.stdout);
    assert_eq!(listing["command"], "inventory list");
    assert_eq!(listing["data"], serde_json::json!([]));
}

#[tokio::test]
async fn scan_blocked_root_emits_blocked_envelope() {
    let seeded = seed().await;
    let pool = voom_store::connect(&seeded.url).await.unwrap();
    sqlx::query("UPDATE library_roots SET enabled = 0 WHERE id = ?")
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let output = scan_command(&seeded).arg("--no-wait").output().unwrap();

    assert_status(&output, Some(2));
    let mut json = envelope(output.stdout);

    assert_eq!(json["command"], "scan");
    assert_eq!(json["error"]["code"], "BLOCKED");
    assert_eq!(json["data"]["status"], "blocked");
    assert_eq!(json["data"]["reason"], "root_disabled");
    assert_eq!(json["data"]["library_id"], 9_000_001);
    assert_eq!(
        json["data"]["storage_root_id"],
        voom_store::test_support::TEST_STORAGE_ROOT_ID.0
    );
    json["data"]["provider_locator"] = Value::String("[provider-locator]".to_owned());
    redact_common(&mut json);
    insta::assert_json_snapshot!("scan_blocked_root_emits_blocked_envelope", json);
}

#[tokio::test]
async fn scan_wait_reports_terminal_outcome() {
    let (json, code) = waited_scan(None, false).await;
    assert_eq!(code, Some(0));
    assert_eq!(json["data"]["status"], "succeeded");
    assert_eq!(json["warnings"], serde_json::json!([]));
}

#[tokio::test]
async fn scan_wait_explains_what_an_unsuccessful_scan_keeps() {
    let (json, code) = waited_scan(Some("worker stopped"), false).await;
    assert_eq!(code, Some(2));
    assert_eq!(json["data"]["status"], "failed");
    assert_eq!(
        json["warnings"],
        serde_json::json!(["Previously published observations remain in the catalog. \
             Only successful scan completion reconciles absent locations."])
    );
}

/// The wait follows the deadline of the session, which work on the scan moves.
#[tokio::test]
async fn a_waited_scan_gives_up_after_the_deadline_of_its_session() {
    let seeded = seed().await;
    let pool = voom_store::connect(&seeded.url).await.unwrap();
    let mut child = scan_command(&seeded)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let session = wait_for_requested_session(&pool).await;
    sqlx::query(
        "UPDATE scan_sessions SET \
         progress_deadline_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-2 minutes') WHERE id = ?",
    )
    .bind(i64::try_from(session.0).unwrap())
    .execute(&pool)
    .await
    .unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(30) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the scan still waits for a session whose deadline is over");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(envelope(output.stdout)["error"]["code"], "REQUEST_TIMEOUT");
}

#[tokio::test]
async fn inventory_request_waited_walk_follows_admission() {
    let (json, code) = waited_scan(None, true).await;
    assert_eq!(code, Some(0));
    assert_eq!(json["data"]["status"], "succeeded");
}

async fn admit_queued_walk(cp: &ControlPlane, pool: &sqlx::SqlitePool) {
    let prior = wait_for_requested_session(pool).await;
    cp.cancel_scan_session(
        prior,
        voom_core::ScanTerminalReason::new("release slot").unwrap(),
    )
    .await
    .unwrap();
    cp.remote_recover(cp.clock().now()).await.unwrap();
}

async fn register_scan_driver(
    seeded: &Seeded,
    cp: &ControlPlane,
) -> (
    voom_control_plane::workers::RegisteredNode,
    sqlx::SqlitePool,
    WorkerId,
) {
    // Claim the root to a driver node this test holds credentials for, so the
    // CLI-requested session can be pumped to completion from here.
    let registered = cp
        .register_node(RegisterNodeInput {
            name: "scan-envelope-driver".to_owned(),
            kind: NodeKind::Remote,
            heartbeat_ttl_seconds: 600,
            metadata: serde_json::json!({}),
        })
        .await
        .unwrap();
    let incarnation: NodeIncarnationId = DRIVER_INCARNATION.parse().unwrap();
    let activation = cp
        .remote_activate(RemoteActivateInput {
            storage_roots: Vec::new(),
            max_parallel_jobs: 1,
            node_id: registered.node.id,
            token: registered.token.clone(),
            idempotency_key: "scan-envelope-driver-activate".to_owned(),
            request_hash: DRIVER_REQUEST_HASH.to_owned(),
            incarnation_id: incarnation,
            workers: vec![RemoteWorkerDeclaration {
                logical_name: "scan-envelope-driver".to_owned(),
                operations: vec![OperationKind::ScanLibrary],
                artifact_access: vec![ArtifactAccessMode::SharedMount],
                accelerator: None,
                max_parallel: 1,
            }],
        })
        .await
        .unwrap();
    let pool = voom_store::connect(&seeded.url).await.unwrap();
    sqlx::query("UPDATE library_roots SET owner_node_id = ? WHERE id = ?")
        .bind(i64::try_from(registered.node.id.0).unwrap())
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let worker_id = activation.workers[0].worker_id;
    cp.remote_worker_readiness(RemoteWorkerReadinessInput {
        node_id: registered.node.id,
        token: registered.token.clone(),
        incarnation_id: incarnation,
        worker_id,
        readiness: voom_core::WorkerReadiness::Ready,
        quality_metrics: Vec::new(),
        scorers: Vec::new(),
    })
    .await
    .unwrap();
    (registered, pool, worker_id)
}

async fn lease_queued_walk(cp: &ControlPlane, id: i64, worker_id: WorkerId) -> Lease {
    let request = cp
        .scan_request(ScanRequestId(id.try_into().unwrap()))
        .await
        .unwrap();
    cp.acquire_lease(NewLease {
        ticket_id: request.ticket_id.unwrap(),
        worker_id,
        ttl: time::Duration::seconds(60),
        now: cp.clock().now(),
    })
    .await
    .unwrap()
}

/// Run `voom scan` and end its session as the owner agent: fail it with
/// `failure`, or complete it. Returns the envelope and the exit code.
async fn waited_scan(failure: Option<&str>, queued: bool) -> (serde_json::Value, Option<i32>) {
    let seeded = seed().await;
    let cp = ControlPlane::open(&seeded.url).await.unwrap();
    let (registered, pool, worker_id) = register_scan_driver(&seeded, &cp).await;
    let incarnation = DRIVER_INCARNATION.parse().unwrap();

    if queued {
        hold_verification_slot(&pool).await;
    }
    // The waited CLI polls until the session reaches a terminal state; the
    // test plays the owner-node agent and completes it under the CLI's feet.
    let child = scan_command(&seeded)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lease = if queued {
        let id = wait_for_queued_walk(&pool).await;
        admit_queued_walk(&cp, &pool).await;
        Some(lease_queued_walk(&cp, id, worker_id).await)
    } else {
        None
    };
    let scan_session_id = wait_for_requested_session(&pool).await;
    let token = registered.token;
    cp.start_scan_session(RemoteScanStartInput {
        node_id: registered.node.id,
        scan_session_id,
        incarnation_id: incarnation,
        token: token.clone(),
        idempotency_key: "scan-envelope-driver-start".to_owned(),
        request_hash: DRIVER_REQUEST_HASH.to_owned(),
    })
    .await
    .unwrap();
    if let Some(reason) = failure {
        cp.fail_scan_session(RemoteScanFailInput {
            node_id: registered.node.id,
            scan_session_id,
            incarnation_id: incarnation,
            token,
            idempotency_key: "scan-envelope-driver-fail".to_owned(),
            request_hash: DRIVER_REQUEST_HASH.to_owned(),
            reason: voom_core::ScanTerminalReason::new(reason).unwrap(),
        })
        .await
        .unwrap();
    } else {
        cp.complete_scan_session(RemoteScanCompleteInput {
            node_id: registered.node.id,
            scan_session_id,
            incarnation_id: incarnation,
            token,
            idempotency_key: "scan-envelope-driver-complete".to_owned(),
            request_hash: DRIVER_REQUEST_HASH.to_owned(),
            last_sequence: None,
            observation_count: 0,
            unread: Vec::new(),
        })
        .await
        .unwrap();
        if let Some(lease) = lease {
            cp.release_lease(lease.id, serde_json::json!({}), cp.clock().now())
                .await
                .unwrap();
        }
    }

    let output = child.wait_with_output().unwrap();
    let code = output.status.code();
    let json = envelope(output.stdout);
    assert_eq!(json["command"], "scan");
    assert_eq!(json["status"], "ok");
    assert_eq!(json["data"]["scan_session_id"], scan_session_id.0);
    assert_eq!(json["data"]["observation_count"], 0);
    assert_eq!(json["data"]["retired_location_count"], 0);
    (json, code)
}

#[tokio::test]
async fn policy_input_create_from_scan_outputs_ids_for_scanned_file() {
    let seeded = seed().await;
    let source = seed_one_media_file(&seeded).await;
    let file_version_id = source.file_version_id.0.to_string();
    let media_snapshot_id = source.media_snapshot_id.0.to_string();

    let output = policy_input_from_scan_command(
        &seeded.url,
        "scan-h264",
        &file_version_id,
        &media_snapshot_id,
        "mp4",
        "h264",
    )
    .output()
    .unwrap();

    assert_status(&output, Some(0));
    let json = envelope(output.stdout);
    assert_eq!(json["command"], "policy");
    assert_eq!(json["status"], "ok");
    assert!(json["data"]["input_set"]["input_set_id"].as_u64().unwrap() > 0);
    assert_eq!(json["data"]["input_set"]["slug"], "scan-h264");
    assert_eq!(json["data"]["input_set"]["source_kind"], "imported");
    assert_eq!(
        json["data"]["input_set"]["file_version_id"],
        source.file_version_id.0
    );
    assert_eq!(
        json["data"]["input_set"]["media_snapshot_id"],
        source.media_snapshot_id.0
    );
}

#[tokio::test]
async fn policy_input_create_from_scan_can_feed_plan_show() {
    let seeded = seed().await;
    let source = seed_one_media_file(&seeded).await;
    let file_version_id = source.file_version_id.0.to_string();
    let media_snapshot_id = source.media_snapshot_id.0.to_string();
    let cp = voom_control_plane::ControlPlane::open(&seeded.url)
        .await
        .unwrap();
    let policy = cp
        .create_policy_document(
            "video-transcode-hevc",
            &load_policy_fixture("fixtures/policies/video-transcode-hevc.voom").unwrap(),
        )
        .await
        .unwrap();
    let create = policy_input_from_scan_command(
        &seeded.url,
        "scan-h264-plan",
        &file_version_id,
        &media_snapshot_id,
        "mp4",
        "h264",
    )
    .output()
    .unwrap();
    assert_status(&create, Some(0));
    let create_json = envelope(create.stdout);
    let input_set_id = create_json["data"]["input_set"]["input_set_id"]
        .as_u64()
        .unwrap()
        .to_string();

    let output = Command::new(env!("CARGO_BIN_EXE_voom"))
        .args([
            "--database-url",
            &seeded.url,
            "plan",
            "show",
            "--policy-version-id",
            &policy.version.id.0.to_string(),
            "--input-set-id",
            &input_set_id,
        ])
        .output()
        .unwrap();

    assert_status(&output, Some(0));
    let json = envelope(output.stdout);
    assert_eq!(json["command"], "plan");
    assert_eq!(json["status"], "ok");
    assert_eq!(
        json["data"]["plan"]["input"]["input_set_id"],
        input_set_id.parse::<u64>().unwrap()
    );
}

#[tokio::test]
async fn policy_input_create_from_scan_all_builds_whole_library() {
    let seeded = seed().await;
    seed_one_media_file(&seeded).await;

    let output = policy_input_whole_scan_command(&seeded.url, "whole")
        .output()
        .unwrap();

    assert_status(&output, Some(0));
    let json = envelope(output.stdout);
    assert_eq!(json["command"], "policy");
    assert_eq!(json["status"], "ok");
    assert!(json["data"]["input_set"]["input_set_id"].as_u64().unwrap() > 0);
    assert_eq!(json["data"]["input_set"]["slug"], "whole");
    assert_eq!(json["data"]["input_set"]["included_count"], 1);
    assert_eq!(json["data"]["input_set"]["skipped_count"], 0);
}

#[tokio::test]
async fn policy_input_create_from_scan_all_conflicts_with_single_file_args() {
    let seeded = seed().await;

    let output = Command::new(env!("CARGO_BIN_EXE_voom"))
        .args([
            "--database-url",
            &seeded.url,
            "policy",
            "input",
            "create-from-scan",
            "--slug",
            "whole",
            "--all",
            "--file-version-id",
            "1",
            "--media-snapshot-id",
            "1",
            "--container",
            "mp4",
            "--video-codec",
            "h264",
        ])
        .output()
        .unwrap();

    assert_status(&output, Some(1));
    let json = envelope(output.stdout);
    assert_eq!(json["status"], "error");
    assert_eq!(json["error"]["code"], "BAD_ARGS");
}

#[tokio::test]
async fn policy_input_create_from_scan_without_a_mode_is_bad_args() {
    let seeded = seed().await;

    let output = Command::new(env!("CARGO_BIN_EXE_voom"))
        .args([
            "--database-url",
            &seeded.url,
            "policy",
            "input",
            "create-from-scan",
            "--slug",
            "whole",
        ])
        .output()
        .unwrap();

    assert_status(&output, Some(1));
    let json = envelope(output.stdout);
    assert_eq!(json["command"], "policy");
    assert_eq!(json["status"], "error");
    assert_eq!(json["error"]["code"], "BAD_ARGS");
}

#[tokio::test]
async fn policy_input_create_from_scan_missing_rows_is_not_found() {
    let seeded = seed().await;

    let output = policy_input_from_scan_command(
        &seeded.url,
        "missing-scan",
        "999998",
        "999999",
        "mp4",
        "h264",
    )
    .output()
    .unwrap();

    assert_status(&output, Some(2));
    let json = envelope(output.stdout);
    assert_eq!(json["command"], "policy");
    assert_eq!(json["status"], "error");
    assert_eq!(json["error"]["code"], "NOT_FOUND");
}

struct Seeded {
    _tmp: TempDatabase,
    root: TempDir,
    url: String,
}

async fn seed() -> Seeded {
    let tmp = TempDatabase::new().unwrap();
    let root = TempDir::new().unwrap();
    let url = sqlite_url_for(tmp.path());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    voom_store::test_support::seed_test_storage_root(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE library_roots SET provider_locator = ?, display_locator = ? WHERE id = ?")
        .bind(root.path().display().to_string())
        .bind(root.path().display().to_string())
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    Seeded {
        _tmp: tmp,
        root,
        url,
    }
}

/// Seed one tiny media fixture through the real scan-session chain and return
/// its published identity ids.
async fn seed_one_media_file(seeded: &Seeded) -> voom_test_support::scan_seed::SeededSource {
    let media = seeded.root.path().join("tiny.mp4");
    std::fs::copy(tiny_media_fixture(), &media).unwrap();
    let cp = ControlPlane::open(&seeded.url).await.unwrap();
    let seeded_sources = seed_scanned_files(
        &cp,
        &seeded.url,
        voom_store::test_support::TEST_STORAGE_ROOT_ID,
        &[SeedFile {
            locator: "tiny.mp4",
            path: &media,
            probe_snapshot: basic_mp4_probe_snapshot(),
            sidecars: Vec::new(),
        }],
    )
    .await
    .unwrap();
    seeded_sources[0]
}

/// Canned normalized probe snapshot matching what the real ffprobe worker
/// reports for the tiny fixture (`basic-mp4.json` once normalized).
fn basic_mp4_probe_snapshot() -> Value {
    serde_json::json!({
        "format": "sprint10-v1",
        "container": {
            "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
            "format_long_name": "QuickTime / MOV",
        },
        "streams": [
            {
                "index": 0,
                "kind": "video",
                "codec_name": "h264",
                "width": 320,
                "height": 180,
            },
            {
                "index": 1,
                "kind": "audio",
                "codec_name": "aac",
                "channels": 2,
            },
        ],
    })
}

fn scan_command(seeded: &Seeded) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_voom"));
    command
        .args([
            "--database-url",
            &seeded.url,
            "scan",
            "--root",
            &voom_store::test_support::TEST_STORAGE_ROOT_ID.0.to_string(),
        ])
        .env(
            "VOOM_LOCAL_NODE_ID",
            voom_store::test_support::TEST_STORAGE_ROOT_ID.0.to_string(),
        );
    command
}

/// Poll for the scan session the waited CLI just requested (the newest row in
/// the `requested` state).
async fn wait_for_requested_session(pool: &sqlx::SqlitePool) -> voom_core::ScanSessionId {
    let started = Instant::now();
    loop {
        let row: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM scan_sessions WHERE status = 'requested' \
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(pool)
        .await
        .unwrap();
        if let Some(id) = row {
            return voom_core::ScanSessionId(u64::try_from(id).unwrap());
        }
        assert!(
            started.elapsed() <= Duration::from_secs(10),
            "the waited scan never requested a session"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn policy_input_from_scan_command(
    url: &str,
    slug: &str,
    file_version_id: &str,
    media_snapshot_id: &str,
    container: &str,
    video_codec: &str,
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_voom"));
    command.args([
        "--database-url",
        url,
        "policy",
        "input",
        "create-from-scan",
        "--slug",
        slug,
        "--file-version-id",
        file_version_id,
        "--media-snapshot-id",
        media_snapshot_id,
        "--container",
        container,
        "--video-codec",
        video_codec,
    ]);
    command
}

fn policy_input_whole_scan_command(url: &str, slug: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_voom"));
    command.args([
        "--database-url",
        url,
        "policy",
        "input",
        "create-from-scan",
        "--slug",
        slug,
        "--all",
    ]);
    command
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn tiny_media_fixture() -> PathBuf {
    workspace_root()
        .join("crates/voom-ffprobe-worker/fixtures/media/tiny.mp4")
        .canonicalize()
        .unwrap()
}

fn assert_status(output: &Output, expected: Option<i32>) {
    assert_eq!(
        output.status.code(),
        expected,
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn envelope(stdout: Vec<u8>) -> Value {
    let stdout = String::from_utf8(stdout).unwrap();
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|err| panic!("stdout must be one JSON envelope; got {stdout:?}: {err}"))
}

fn redact_common(json: &mut Value) {
    json["local"]["db_url"] = Value::String("[db-url]".to_owned());
    json["local"]["config_path"] = Value::String("[config-path]".to_owned());
}

#[tokio::test]
async fn inventory_verify_requires_completed_inventory_and_explains_recovery() {
    let seeded = seed().await;
    seed_one_media_file(&seeded).await;
    let pool = voom_store::connect(&seeded.url).await.unwrap();
    let id: i64 = sqlx::query_scalar(
        "SELECT id FROM inventory_entries WHERE provider_relative_locator='tiny.mp4'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // The shared seeder temporarily borrows the root and restores its old
    // owner. Keep this fixture with the node that actually published the
    // full scan so that the conflict is about membership alone.
    sqlx::query("UPDATE library_roots SET owner_node_id=(
        SELECT s.owner_node_id FROM inventory_entries i JOIN scan_sessions s ON s.id=i.last_session_id
        WHERE i.id=?1) WHERE id=(SELECT storage_root_id FROM inventory_entries WHERE id=?1)")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let id = u64::try_from(id).unwrap();
    for (target, code) in [
        (id, "CONFLICT"),
        (id + 1, "NOT_FOUND"),
        (1_u64 << 63, "NOT_FOUND"),
        (id, "CONFLICT"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_voom"))
            .args([
                "--database-url",
                &seeded.url,
                "inventory",
                "verify",
                "--id",
                &target.to_string(),
            ])
            .output()
            .unwrap();
        assert_status(&output, Some(2));
        let json = envelope(output.stdout);
        assert_eq!(json["command"], "inventory verify");
        assert_eq!(json["error"]["code"], code);
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--inventory-only")
        );
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("inventory list")
        );
        sqlx::query(
            "UPDATE inventory_entries SET missing=1, verified_at=NULL, verified_session_id=NULL",
        )
        .execute(&pool)
        .await
        .unwrap();
    }
    let active: i64 = sqlx::query_scalar("SELECT count(*) FROM scan_sessions WHERE scope='verify'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(active, 0);
}

fn inventory_request_command(seeded: &Seeded, action: &str, id: i64) -> Output {
    Command::new(env!("CARGO_BIN_EXE_voom"))
        .args([
            "--database-url",
            &seeded.url,
            "inventory",
            action,
            "--request-id",
            &id.to_string(),
        ])
        .output()
        .unwrap()
}

#[tokio::test]
async fn inventory_request_unknown_id_is_not_a_parse_failure() {
    let seeded = seed().await;
    for action in ["status", "cancel"] {
        let output = inventory_request_command(&seeded, action, 123);
        assert_status(&output, Some(2));
        assert_eq!(envelope(output.stdout)["error"]["code"], "NOT_FOUND");
    }
}

#[tokio::test]
async fn inventory_request_queued_walk_can_end_before_admission() {
    let seeded = seed().await;
    let pool = voom_store::connect(&seeded.url).await.unwrap();
    // A pre-upgrade verification still occupies the one active slot.
    hold_verification_slot(&pool).await;
    let output = scan_command(&seeded).arg("--no-wait").output().unwrap();
    assert_status(&output, Some(0));
    let data = &envelope(output.stdout)["data"];
    assert_eq!(data["status"], "waiting");
    assert!(data["ticket_id"].is_null());
    let id = data["request_id"].as_i64().unwrap();
    let cancelled = envelope(inventory_request_command(&seeded, "cancel", id).stdout);
    assert_eq!(cancelled["data"]["status"], "cancelled");
    assert_eq!(cancelled["warnings"], serde_json::json!([]));
    let child = scan_command(&seeded)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let next = wait_for_queued_walk(&pool).await;
    assert!(next > id);
    assert_status(&inventory_request_command(&seeded, "cancel", next), Some(0));
    let result = child.wait_with_output().unwrap();
    assert_status(&result, Some(2));
    let json = envelope(result.stdout);
    assert_eq!(json["data"]["request_id"], next);
    assert_eq!(json["data"]["status"], "cancelled");
    assert!(json["data"]["reason"].is_string());
}

#[tokio::test]
async fn inventory_request_cancellation_explains_retained_publication() {
    let seeded = seed().await;
    let cp = ControlPlane::open(&seeded.url).await.unwrap();
    let (registered, pool, worker_id) = register_scan_driver(&seeded, &cp).await;
    for inventory in [false, true] {
        hold_verification_slot(&pool).await;
        let mut command = scan_command(&seeded);
        if inventory {
            command.arg("--inventory-only");
        }
        let output = command.arg("--no-wait").output().unwrap();
        assert_status(&output, Some(0));
        let id = envelope(output.stdout)["data"]["request_id"]
            .as_i64()
            .unwrap();
        admit_queued_walk(&cp, &pool).await;
        let warning = if inventory {
            "Accepted sightings remain visible."
        } else {
            lease_queued_walk(&cp, id, worker_id).await;
            let session = wait_for_requested_session(&pool).await;
            publish_request_batch(&cp, &registered, session).await;
            "Previously published observations remain in the catalog."
        };
        let output = inventory_request_command(&seeded, "cancel", id);
        assert_status(&output, Some(0));
        let cancelled = envelope(output.stdout);
        assert_eq!(
            cancelled["data"]["observation_count"],
            u64::from(!inventory)
        );
        assert!(
            cancelled["warnings"][0]
                .as_str()
                .is_some_and(|text| text.contains(warning)),
            "{cancelled}"
        );
    }
}

async fn publish_request_batch(
    cp: &ControlPlane,
    registered: &voom_control_plane::workers::RegisteredNode,
    session: voom_core::ScanSessionId,
) {
    cp.start_scan_session(RemoteScanStartInput {
        node_id: registered.node.id,
        scan_session_id: session,
        incarnation_id: DRIVER_INCARNATION.parse().unwrap(),
        token: registered.token.clone(),
        idempotency_key: "cancel-after-batch-start".to_owned(),
        request_hash: DRIVER_REQUEST_HASH.to_owned(),
    })
    .await
    .unwrap();
    cp.accept_scan_observation_batch(super::scan_session_envelope::batch_input(
        registered.node.id,
        session,
        &registered.token,
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn inventory_request_cancellation_conflict_reports_committed_history() {
    for expected in ["failed", "succeeded", "blocked"] {
        let seeded = seed().await;
        let cp = ControlPlane::open(&seeded.url).await.unwrap();
        let (registered, pool, worker_id) = register_scan_driver(&seeded, &cp).await;
        hold_verification_slot(&pool).await;
        let output = scan_command(&seeded).arg("--no-wait").output().unwrap();
        assert_status(&output, Some(0));
        let id = envelope(output.stdout)["data"]["request_id"]
            .as_i64()
            .unwrap();
        if expected == "blocked" {
            let prior = wait_for_requested_session(&pool).await;
            cp.cancel_scan_session(
                prior,
                voom_core::ScanTerminalReason::new("release slot").unwrap(),
            )
            .await
            .unwrap();
            sqlx::query("UPDATE library_roots SET enabled=0")
                .execute(&pool)
                .await
                .unwrap();
            cp.remote_recover(cp.clock().now()).await.unwrap();
        } else {
            admit_queued_walk(&cp, &pool).await;
            let lease = lease_queued_walk(&cp, id, worker_id).await;
            let session = wait_for_requested_session(&pool).await;
            publish_request_batch(&cp, &registered, session).await;
            if expected == "succeeded" {
                cp.complete_scan_session(RemoteScanCompleteInput {
                    node_id: registered.node.id,
                    scan_session_id: session,
                    incarnation_id: DRIVER_INCARNATION.parse().unwrap(),
                    token: registered.token,
                    idempotency_key: "complete-before-cancel".to_owned(),
                    request_hash: DRIVER_REQUEST_HASH.to_owned(),
                    last_sequence: Some(0),
                    observation_count: 1,
                    unread: Vec::new(),
                })
                .await
                .unwrap();
                cp.release_lease(lease.id, serde_json::json!({}), cp.clock().now())
                    .await
                    .unwrap();
            } else {
                sqlx::query(
                    "UPDATE scan_sessions SET progress_deadline_at=requested_at WHERE id=?",
                )
                .bind(i64::try_from(session.0).unwrap())
                .execute(&pool)
                .await
                .unwrap();
            }
        }
        // First cancellation can commit staleness. A second sees the already
        // failed request. Both must explain which evidence survived.
        for _ in 0..2 {
            let output = inventory_request_command(&seeded, "cancel", id);
            assert_status(&output, Some(2));
            let response = envelope(output.stdout);
            assert_eq!(response["error"]["code"], "CONFLICT");
            assert_eq!(response["data"]["request_id"], id, "{response}");
            assert_eq!(response["data"]["status"], expected);
            assert_eq!(
                response["data"]["observation_count"],
                u64::from(expected != "blocked")
            );
            let status = envelope(inventory_request_command(&seeded, "status", id).stdout);
            assert_eq!(response["data"], status["data"]);
            assert_eq!(response["warnings"], status["warnings"]);
            if expected == "failed" {
                assert!(
                    response["warnings"][0]
                        .as_str()
                        .unwrap()
                        .contains("Previously published observations remain")
                );
            } else {
                assert_eq!(response["warnings"], serde_json::json!([]));
            }
        }
    }
}

async fn hold_verification_slot(pool: &sqlx::SqlitePool) {
    sqlx::query(
        "INSERT INTO scan_sessions (storage_root_id,root_epoch,owner_node_id,status,
        idle_timeout_seconds,progress_deadline_at,requested_at,scope,target_locator)
        SELECT id,root_epoch,owner_node_id,'requested',600,
        strftime('%Y-%m-%dT%H:%M:%SZ','now','+10 minutes'),strftime('%Y-%m-%dT%H:%M:%SZ','now'),
        'verify','held.mkv' FROM library_roots WHERE id=9000001",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn wait_for_queued_walk(pool: &sqlx::SqlitePool) -> i64 {
    let started = Instant::now();
    loop {
        let row: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM scan_requests WHERE status='waiting' AND scope='full'",
        )
        .fetch_optional(pool)
        .await
        .unwrap();
        if let Some(id) = row {
            return id;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no waiting walk"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn inventory_reporting() {
    let seeded = seed().await;
    let root = voom_store::test_support::TEST_STORAGE_ROOT_ID.to_string();
    let run = |action: &str, args: &[&str], exit| {
        let output = Command::new(env!("CARGO_BIN_EXE_voom"))
            .args([
                "--database-url",
                &seeded.url,
                "inventory",
                action,
                "--root",
                &root,
            ])
            .args(args)
            .output()
            .unwrap();
        assert_status(&output, Some(exit));
        envelope(output.stdout)
    };
    let coverage = run("coverage", &[], 0);
    assert_eq!(coverage["command"], "inventory coverage");
    assert_eq!(coverage["data"]["total"], 0);
    for field in [
        "measured_hash_bytes",
        "measured_tool_bytes",
        "measured_network_bytes",
    ] {
        assert_eq!(coverage["data"].get(field), Some(&Value::Null));
    }
    assert_eq!(
        run("list", &["--path", "%", "--state", "pending"], 0)["data"],
        serde_json::json!([])
    );
    assert_eq!(
        run("list", &["--state", "unknown"], 1)["error"]["code"],
        "BAD_ARGS"
    );
    let names = ["a.mp4", "b%.mp4", "c.mp4", "d%.mp4"];
    let paths = names.map(|name| seeded.root.path().join(name));
    let files: Vec<_> = names
        .iter()
        .zip(&paths)
        .map(|(&locator, path)| {
            std::fs::write(path, locator.as_bytes()).unwrap();
            SeedFile {
                locator,
                path,
                probe_snapshot: basic_mp4_probe_snapshot(),
                sidecars: Vec::new(),
            }
        })
        .collect();
    let cp = ControlPlane::open(&seeded.url).await.unwrap();
    seed_scanned_files(
        &cp,
        &seeded.url,
        voom_store::test_support::TEST_STORAGE_ROOT_ID,
        &files,
    )
    .await
    .unwrap();
    // Keep the generated root with its publisher after the seeder restores ownership.
    let pool = voom_store::connect(&seeded.url).await.unwrap();
    sqlx::query("UPDATE library_roots SET owner_node_id=(
        SELECT s.owner_node_id FROM inventory_entries i JOIN scan_sessions s ON s.id=i.last_session_id
        WHERE i.storage_root_id=?1 ORDER BY i.id LIMIT 1) WHERE id=?1")
        .bind(i64::try_from(voom_store::test_support::TEST_STORAGE_ROOT_ID.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let mut filters = vec!["--state", "verified", "--path", "%", "--limit", "1"];
    let first = run("list", &filters, 0);
    assert_eq!(first["data"][0]["provider_relative_locator"], "b%.mp4");
    let cursor = first["next_cursor"].as_u64().unwrap();
    assert_eq!(first["data"][0]["id"], cursor);
    let after = cursor.to_string();
    filters.extend(["--after-id", &after]);
    let last = run("list", &filters, 0);
    assert_eq!(last["data"][0]["provider_relative_locator"], "d%.mp4");
    assert!(last["data"][0]["id"].as_u64().unwrap() > cursor);
    assert!(last.get("next_cursor").is_none());
    assert_eq!(run("coverage", &[], 0)["data"]["verified"], 4);
}
