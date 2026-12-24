use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use secrecy::SecretString;
use time::OffsetDateTime;
use voom_core::{ErrorCode, FailureClass, LeaseId, WorkerId};
use voom_worker_protocol::{
    ClientHandle, HttpServer, OperationDispatch, OperationFuture, OperationHandler, OperationKind,
    OperationRequest, OperationResponse, ProgressFrame, ProtocolError, ServerHandle,
    VerifyArtifactExpectedFacts, VerifyArtifactRequest, VerifyArtifactStatus, WorkerCredentials,
};

use super::*;

#[test]
fn duplicate_idempotency_key_maps_to_worker_crash_not_malformed() {
    // A duplicate idempotency key is a transient server-side conflict (two
    // concurrent dispatches raced on the same key), not a corrupt result.
    // It must map to a retriable WorkerCrash, never terminal
    // MalformedWorkerResult.
    let err = map_dispatch_protocol_error(&ProtocolError::DuplicateIdempotencyKey {
        key: "idem-1".to_owned(),
        original_status: "active".to_owned(),
    });
    assert_eq!(err.failure_class(), FailureClass::WorkerCrash);
    assert!(err.failure_class().is_retriable());
}

#[test]
fn service_at_capacity_maps_to_worker_crash_not_malformed() {
    // A worker reporting its idempotency cache is saturated is transient
    // backpressure, not a corrupt result. It must map to a retriable
    // WorkerCrash so the dispatch is rescheduled, never terminal
    // MalformedWorkerResult.
    let err = map_dispatch_protocol_error(&ProtocolError::ServiceAtCapacity);
    assert_eq!(err.failure_class(), FailureClass::WorkerCrash);
    assert!(err.failure_class().is_retriable());
}

#[test]
fn a_lost_connection_maps_to_worker_crash_not_malformed() {
    let err = map_dispatch_protocol_error(&ProtocolError::ConnectionLost {
        detail: "request: reset".to_owned(),
    });
    assert_eq!(err.failure_class(), FailureClass::WorkerCrash);
}

#[test]
fn dispatch_timeout_maps_to_worker_crash_not_malformed() {
    // A client-side dispatch timeout means the worker accepted the connection
    // but never sent a response — an unresponsive worker, not a corrupt result.
    // It must map to a retriable WorkerCrash so the dispatch is rescheduled,
    // never the terminal MalformedWorkerResult catch-all.
    let err = map_dispatch_protocol_error(&ProtocolError::Timeout {
        elapsed: Duration::from_secs(30),
        detail: "dispatch: worker did not send a response line".to_owned(),
    });
    assert_eq!(err.failure_class(), FailureClass::WorkerCrash);
    assert!(err.failure_class().is_retriable());
}

#[tokio::test]
async fn launched_worker_dispatches_multiple_verifications_before_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let artifact_path = write_artifact_file(dir.path(), b"verified bytes");
    let second_artifact_path = dir.path().join("second.bin");
    std::fs::write(&second_artifact_path, b"second verified bytes").unwrap();
    let worker_id = WorkerId(144);

    let mut worker = BundledWorkerProcess::launch(worker_id, verify_worker_command())
        .await
        .unwrap();

    assert_eq!(worker.worker_id(), worker_id);
    assert_eq!(worker.credentials().worker_id, worker_id);
    let handshake = worker.client().handshake(voom_core::PROTOCOL_VERSION).await;
    assert!(handshake.is_ok());
    assert_worker_rejects_different_presented_id(&worker).await;
    let result = worker
        .dispatch_verify_artifact(verify_request(&artifact_path, b"verified bytes"))
        .await
        .unwrap();

    assert_eq!(result.status, VerifyArtifactStatus::Verified);
    assert_eq!(
        result.observed.content_hash,
        blake3_checksum(b"verified bytes")
    );
    let second = worker
        .dispatch_verify_artifact(verify_request(
            &second_artifact_path,
            b"second verified bytes",
        ))
        .await
        .unwrap();
    assert_eq!(
        second.observed.content_hash,
        blake3_checksum(b"second verified bytes")
    );
    worker.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[tokio::test]
async fn worker_terminal_error_becomes_verify_worker_error() {
    let dir = tempfile::tempdir().unwrap();
    let artifact_path = write_artifact_file(dir.path(), b"changed bytes");
    let mut worker = BundledWorkerProcess::launch(WorkerId(145), verify_worker_command())
        .await
        .unwrap();

    let err = worker
        .dispatch_verify_artifact(verify_request(&artifact_path, b"expected bytes"))
        .await
        .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::ArtifactChecksumMismatch);
    assert_eq!(err.error_code(), ErrorCode::ArtifactChecksumMismatch);
    assert!(!err.should_shutdown_worker());
    worker.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[tokio::test]
async fn malformed_request_payload_is_terminal_worker_domain_error() {
    let credentials = WorkerCredentials {
        worker_id: WorkerId(146),
        worker_epoch: 0,
        secret: SecretString::from("verify-secret"),
    };
    let server = HttpServer::new(credentials.clone(), malformed_request_handler());
    let running = server
        .serve(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let client = voom_worker_protocol::HttpClient::new(running.bound);
    let dispatch = client
        .dispatch(
            &credentials,
            "malformed-request",
            OperationRequest {
                operation: OperationKind::VerifyArtifact,
                lease_id: LeaseId(1),
                payload: serde_json::json!({"path": "/tmp/staged.bin"}),
                heartbeat_deadline_ms: 1_000,
                progress_idle_deadline_ms: 1_000,
            },
        )
        .await
        .unwrap();

    let err = consume_verify_artifact_stream(dispatch, Duration::from_secs(5))
        .await
        .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::MalformedWorkerResult);
    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(!err.should_shutdown_worker());
    let _send = running.shutdown.send(());
    running.joined.await.unwrap();
}

#[tokio::test]
async fn unsupported_operation_is_protocol_error_unknown_operation() {
    let credentials = WorkerCredentials {
        worker_id: WorkerId(147),
        worker_epoch: 0,
        secret: SecretString::from("verify-secret"),
    };
    let seen = Arc::new(Mutex::new(Vec::<OperationKind>::new()));
    let server = HttpServer::new(credentials.clone(), unknown_operation_handler(seen.clone()));
    let running = server
        .serve(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let client = voom_worker_protocol::HttpClient::new(running.bound);

    let err = client
        .dispatch(
            &credentials,
            "unsupported-operation",
            OperationRequest {
                operation: OperationKind::ProbeFile,
                lease_id: LeaseId(1),
                payload: serde_json::json!({"path": "/tmp/staged.bin"}),
                heartbeat_deadline_ms: 1_000,
                progress_idle_deadline_ms: 1_000,
            },
        )
        .await
        .unwrap_err();

    assert!(matches!(err, ProtocolError::UnknownOperation { .. }));
    assert_eq!(seen.lock().unwrap().as_slice(), &[OperationKind::ProbeFile]);
    let _send = running.shutdown.send(());
    running.joined.await.unwrap();
}

#[tokio::test]
async fn malformed_result_payload_is_verify_worker_error() {
    let credentials = WorkerCredentials {
        worker_id: WorkerId(148),
        worker_epoch: 0,
        secret: SecretString::from("verify-secret"),
    };
    let server = HttpServer::new(credentials.clone(), malformed_result_handler());
    let running = server
        .serve(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let client = voom_worker_protocol::HttpClient::new(running.bound);

    let err = dispatch_verify_artifact_with_client(
        &client,
        &credentials,
        verify_request(Path::new("/tmp/staged.bin"), b"expected bytes"),
    )
    .await
    .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::MalformedWorkerResult);
    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(err.should_shutdown_worker());
    let _send = running.shutdown.send(());
    running.joined.await.unwrap();
}

#[test]
fn default_verify_worker_command_searches_profile_dir_from_test_deps_dir() {
    let dir = tempfile::tempdir().unwrap();
    let deps_dir = dir.path().join("deps");
    std::fs::create_dir(&deps_dir).unwrap();
    let current_exe = deps_dir.join("artifact_worker_test");
    let worker = dir.path().join("voom-verify-artifact-worker");
    std::fs::write(&worker, b"").unwrap();

    let command = bundled_verify_artifact_command_from(None, Ok(current_exe));

    assert_eq!(command.program, worker.as_os_str());
    assert_eq!(command.env, Vec::<(OsString, OsString)>::new());
}

#[test]
fn bundled_worker_command_from_discovers_named_worker_in_profile_dir() {
    let dir = tempfile::tempdir().unwrap();
    let deps_dir = dir.path().join("deps");
    std::fs::create_dir(&deps_dir).unwrap();
    let current_exe = deps_dir.join("artifact_worker_test");
    let worker = dir.path().join("voom-example-worker");
    std::fs::write(&worker, b"").unwrap();

    let command = bundled_worker_command_from(
        None,
        Ok(current_exe),
        "voom-example-worker",
        |command, _worker_dir| command,
    );

    assert_eq!(command.program, worker.as_os_str());
    assert_eq!(command.env, Vec::<(OsString, OsString)>::new());
}

#[test]
fn bundled_worker_command_from_allows_sibling_tool_env() {
    let dir = tempfile::tempdir().unwrap();
    let current_exe = dir.path().join("voom");
    let worker = dir.path().join("voom-example-worker");
    let tool = dir.path().join("example-tool");
    std::fs::write(&worker, b"").unwrap();
    std::fs::write(&tool, b"").unwrap();

    let command = bundled_worker_command_from(
        None,
        Ok(current_exe),
        "voom-example-worker",
        |command, worker_dir| {
            let sibling_tool = worker_dir.join("example-tool");
            if sibling_tool.is_file() {
                return command.env("VOOM_EXAMPLE_TOOL", sibling_tool);
            }
            command
        },
    );

    assert_eq!(command.program, worker.as_os_str());
    assert_eq!(
        command.env,
        vec![(OsString::from("VOOM_EXAMPLE_TOOL"), tool.into_os_string())]
    );
}

async fn assert_worker_rejects_different_presented_id(worker: &BundledWorkerProcess) {
    let mut wrong_credentials = worker.credentials().clone();
    wrong_credentials.worker_id = WorkerId(worker.worker_id().0 + 1);
    let err = worker
        .client()
        .dispatch(
            &wrong_credentials,
            "wrong-presented-worker-id",
            OperationRequest {
                operation: OperationKind::VerifyArtifact,
                lease_id: LeaseId(1),
                payload: serde_json::json!({"path": "/tmp/staged.bin"}),
                heartbeat_deadline_ms: 1_000,
                progress_idle_deadline_ms: 1_000,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ProtocolError::UnknownWorkerId { presented } if presented == wrong_credentials.worker_id
    ));
}

fn malformed_request_handler() -> OperationHandler {
    Arc::new(|req: OperationRequest| {
        Box::pin(async move {
            let now = OffsetDateTime::now_utc();
            let frame = ProgressFrame::Error {
                lease_id: req.lease_id,
                seq: 0,
                emitted_at: now,
                class: FailureClass::MalformedWorkerResult,
                code: ErrorCode::MalformedWorkerResult,
                message: "malformed worker result: verify_artifact payload decode".to_owned(),
                payload: None,
            };
            Ok(OperationDispatch::buffered(
                OperationResponse {
                    lease_id: req.lease_id,
                    accepted_at: now,
                },
                frame_body(&[frame]),
            ))
        }) as OperationFuture
    })
}

fn unknown_operation_handler(seen: Arc<Mutex<Vec<OperationKind>>>) -> OperationHandler {
    Arc::new(move |req: OperationRequest| {
        let seen = seen.clone();
        Box::pin(async move {
            seen.lock().unwrap().push(req.operation);
            if req.operation != OperationKind::VerifyArtifact {
                return Err(ProtocolError::UnknownOperation {
                    name: format!("{:?}", req.operation),
                });
            }
            unreachable!("test dispatches only unsupported operation")
        }) as OperationFuture
    })
}

fn malformed_result_handler() -> OperationHandler {
    Arc::new(|req: OperationRequest| {
        Box::pin(async move {
            let now = OffsetDateTime::now_utc();
            let frame = ProgressFrame::Result {
                lease_id: req.lease_id,
                seq: 0,
                emitted_at: now,
                payload: serde_json::json!({
                    "status": "verified",
                    "provider": "bad-test-worker"
                }),
            };
            Ok(OperationDispatch::buffered(
                OperationResponse {
                    lease_id: req.lease_id,
                    accepted_at: now,
                },
                frame_body(&[frame]),
            ))
        }) as OperationFuture
    })
}

fn verify_worker_command() -> WorkerCommand {
    let binary = voom_test_support::worker::cargo_bin_or_build(
        "voom-verify-artifact-worker",
        "voom-verify-artifact-worker",
    )
    .unwrap_or_else(|error| panic!("failed to resolve verify worker: {error}"));
    assert!(
        binary.is_file(),
        "prebuilt worker binary missing at {}; run `cargo build --workspace \
         --all-features --all-targets`",
        binary.display()
    );
    WorkerCommand::new(binary)
}

fn verify_request(path: &Path, expected_bytes: &[u8]) -> VerifyArtifactRequest {
    VerifyArtifactRequest {
        path: path.to_string_lossy().into_owned(),
        staging_root: path.parent().unwrap().to_string_lossy().into_owned(),
        expected: VerifyArtifactExpectedFacts {
            size_bytes: u64::try_from(expected_bytes.len()).unwrap(),
            content_hash: blake3_checksum(expected_bytes),
            modified_at: None,
            local_file_key: None,
        },
    }
}

fn write_artifact_file(dir: &Path, bytes: &[u8]) -> PathBuf {
    let path = dir.join("staged.bin");
    std::fs::write(&path, bytes).unwrap();
    path
}

fn frame_body(frames: &[ProgressFrame]) -> Vec<u8> {
    let mut body = Vec::new();
    for frame in frames {
        body.extend_from_slice(&serde_json::to_vec(frame).unwrap());
        body.push(b'\n');
    }
    body
}

fn blake3_checksum(bytes: &[u8]) -> String {
    format!("blake3:{}", blake3::hash(bytes).to_hex())
}

#[test]
fn prebuilt_verify_worker_does_not_invoke_cargo() {
    const PROBE: &str = "VOOM_PREBUILT_VERIFY_PROBE";
    const EXPECTED: &str = "VOOM_PREBUILT_VERIFY_EXPECTED";
    const BINARY: &str = "voom-verify-artifact-worker";
    if std::env::var_os(PROBE).is_some() {
        assert_eq!(
            verify_worker_command().program,
            std::env::var_os(EXPECTED).unwrap()
        );
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let debug = directory.path().join("debug");
    let deps = debug.join("deps");
    std::fs::create_dir_all(&deps).unwrap();
    let source = std::env::current_exe().unwrap();
    let executable = deps.join(source.file_name().unwrap());
    voom_test_support::executable::write_executable(&executable, std::fs::read(&source).unwrap())
        .unwrap();
    let worker = debug.join(format!("{BINARY}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(&source, &worker).unwrap();
    for mode in ["present", "missing", "missing-override", "fallback"] {
        if mode == "missing" {
            std::fs::remove_file(&worker).unwrap();
        }
        let mut command = Command::new(&executable);
        command
            .args([
                "--exact",
                "artifact::worker::tests::prebuilt_verify_worker_does_not_invoke_cargo",
                "--nocapture",
            ])
            .env(PROBE, mode)
            .env(EXPECTED, &worker)
            .env_remove(format!("CARGO_BIN_EXE_{BINARY}"))
            .env("PATH", "");
        if mode == "fallback" {
            command.env_remove("VOOM_TEST_PREBUILT_WORKERS");
        } else {
            command.env("VOOM_TEST_PREBUILT_WORKERS", "1");
        }
        if mode == "missing-override" {
            command.env(format!("CARGO_BIN_EXE_{BINARY}"), &worker);
        }
        let output = command.output().unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("running 1 test"));
        assert_eq!(
            output.status.success(),
            mode == "present",
            "{mode}: {output:?}"
        );
        if mode.starts_with("missing") {
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains("prebuilt worker binary missing"), "{error}");
            assert!(error.contains("cargo build --workspace"), "{error}");
        } else if mode == "fallback" {
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains("failed to resolve verify worker"), "{error}");
            assert!(!error.contains("prebuilt worker binary missing"), "{error}");
        }
    }
}
