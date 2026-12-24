#![expect(
    clippy::expect_used,
    reason = "integration tests use expect for direct setup and process assertions"
)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use secrecy::SecretString;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use voom_core::{ErrorCode, FailureClass, LeaseId, WorkerId};
use voom_ffprobe_worker::{FFPROBE_BIN_ENV, FfprobeConfig, observe_file_facts, operation_handler};
use voom_worker_protocol::{
    ClientHandle, ExpectedFileFacts, FFPROBE_STARTUP_TIMEOUT, FFPROBE_VERSION_TIMEOUT, HttpClient,
    HttpServer, NdjsonOutcome, OperationKind, OperationRequest, ProbeFileRequest, ProgressFrame,
    ProtocolError, ServerHandle, ServerRunning, WorkerCredentials,
};

const BASIC_FFPROBE_JSON: &str = include_str!("../fixtures/ffprobe/basic-mp4.json");

#[tokio::test]
async fn oversized_ffprobe_stderr_preserves_classification_through_default_reader() {
    for (prefix, tail, class, code, termination, status) in [
        (
            "Invalid data found when processing input",
            "\u{1}é🙂".repeat(20_000),
            FailureClass::MalformedMedia,
            ErrorCode::MalformedMedia,
            "exit 42",
            "ffprobe exited with status 42",
        ),
        (
            "transient dependency failure",
            "\u{1}".repeat(70_000),
            FailureClass::ExternalSystemUnavailable,
            ErrorCode::ExternalSystemUnavailable,
            "exit 42",
            "ffprobe exited with status 42",
        ),
        (
            "Invalid data found when processing input",
            "\u{1}".repeat(70_000),
            FailureClass::WorkerCrash,
            ErrorCode::WorkerCrash,
            "kill -TERM $$",
            "ffprobe was ended by signal 15",
        ),
    ] {
        let dir = tempfile::tempdir().expect("temporary probe fixture");
        let media_path = write_wav(dir.path());
        let diagnostic_path = dir.path().join("diagnostic");
        let mut diagnostic = format!("{prefix}: {tail}").into_bytes();
        diagnostic.push(0xff);
        std::fs::write(&diagnostic_path, &diagnostic).expect("write oversized diagnostic");
        let fake_ffprobe = write_fake_ffprobe(
            dir.path(),
            &format!("cat '{}' >&2\n{termination}\n", diagnostic_path.display()),
        );
        let frame = Box::pin(dispatch_terminal_frame(
            &media_path,
            configured_ffprobe(&fake_ffprobe),
            "oversized-stderr",
        ))
        .await;
        let encoded = serde_json::to_vec(&frame).expect("serialize complete terminal frame");
        assert!(encoded.len() <= voom_worker_protocol::MAX_FRAME_BYTES);
        let ProgressFrame::Error {
            message, payload, ..
        } = &frame
        else {
            assert!(matches!(frame, ProgressFrame::Error { .. }));
            return;
        };
        let decoded = String::from_utf8_lossy(&diagnostic);
        let start = decoded
            .char_indices()
            .find(|(index, _)| decoded.len() - index <= 4096)
            .expect("retained UTF-8 suffix")
            .0;
        let expected = format!(
            "{status}: [truncated {start} UTF-8 bytes] {}",
            &decoded[start..]
        );
        assert_eq!(
            payload.as_ref().expect("error payload")["message"],
            expected
        );
        assert!(message.ends_with(&expected));
        assert!(
            !message.contains(prefix),
            "classifying must precede truncation"
        );
        assert_terminal_error(frame, class, code);
    }
}

#[tokio::test]
async fn missing_ffprobe_returns_terminal_domain_error_over_http_success() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let media_path = write_wav(dir.path());
    let ffprobe = write_fake_ffprobe(dir.path(), "exit 0\n");
    let config = configured_ffprobe(&ffprobe);
    std::fs::remove_file(ffprobe).expect("fake ffprobe should be removed");

    let terminal = Box::pin(dispatch_terminal_frame(
        &media_path,
        config,
        "missing-ffprobe",
    ))
    .await;

    assert_terminal_error(
        terminal,
        FailureClass::ExternalSystemUnavailable,
        ErrorCode::ExternalSystemUnavailable,
    );
}

#[tokio::test]
async fn nonzero_ffprobe_returns_terminal_domain_error_over_http_success() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let media_path = write_wav(dir.path());
    let fake_ffprobe = write_fake_ffprobe(dir.path(), "printf 'boom\\n' >&2\nexit 42\n");
    let config = configured_ffprobe(&fake_ffprobe);

    let terminal = Box::pin(dispatch_terminal_frame(
        &media_path,
        config,
        "nonzero-ffprobe",
    ))
    .await;

    assert_terminal_error(
        terminal,
        FailureClass::ExternalSystemUnavailable,
        ErrorCode::ExternalSystemUnavailable,
    );
}

#[tokio::test]
async fn invalid_ffprobe_json_returns_terminal_domain_error_over_http_success() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let media_path = write_wav(dir.path());
    let fake_ffprobe = write_fake_ffprobe(dir.path(), "printf 'not-json\\n'\nexit 0\n");
    let config = configured_ffprobe(&fake_ffprobe);

    let terminal = Box::pin(dispatch_terminal_frame(&media_path, config, "invalid-json")).await;

    assert_terminal_error(
        terminal,
        FailureClass::MalformedWorkerResult,
        ErrorCode::MalformedWorkerResult,
    );
}

#[tokio::test]
async fn content_drift_returns_terminal_domain_error_over_http_success() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let media_path = write_wav(dir.path());
    let fake_ffprobe = write_fake_ffprobe(
        dir.path(),
        "last=''\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf drift >> \"$last\"\nprintf '{\"format\":{},\"streams\":[]}\\n'\nexit 0\n",
    );
    let config = configured_ffprobe(&fake_ffprobe);

    let terminal = Box::pin(dispatch_terminal_frame(
        &media_path,
        config,
        "content-drift",
    ))
    .await;

    assert_terminal_error(
        terminal,
        FailureClass::ArtifactChecksumMismatch,
        ErrorCode::ArtifactChecksumMismatch,
    );
}

#[tokio::test]
async fn ffprobe_success_returns_progress_and_probe_result() {
    let dir_result = tempfile::tempdir();
    assert!(dir_result.is_ok());
    let Ok(dir) = dir_result else {
        return;
    };
    let media_path = write_wav(dir.path());
    let fake_ffprobe = write_fake_ffprobe(
        dir.path(),
        &format!("cat <<'JSON'\n{BASIC_FFPROBE_JSON}\nJSON\nexit 0\n"),
    );
    let config = configured_ffprobe(&fake_ffprobe);
    let running_result = running_server(config).await;
    assert!(running_result.is_ok());
    let Ok((addr, running)) = running_result else {
        return;
    };
    let client = HttpClient::new(addr);
    let request = Box::pin(probe_request(&media_path, LeaseId(42))).await;

    let dispatch_result = client
        .dispatch(&credentials(), "ffprobe-success", request)
        .await;

    assert!(
        dispatch_result.is_ok(),
        "worker-domain success must be an HTTP-success dispatch"
    );
    let Ok(mut dispatch) = dispatch_result else {
        stop_server(running).await;
        return;
    };
    let first_result = dispatch.frames.next_frame().await;
    assert!(first_result.is_ok());
    let Ok(first) = first_result else {
        stop_server(running).await;
        return;
    };
    assert!(matches!(
        first,
        NdjsonOutcome::Frame(ProgressFrame::Progress { .. })
    ));
    let terminal_result = loop {
        match dispatch.frames.next_frame().await {
            Ok(NdjsonOutcome::Frame(_)) => {}
            terminal => break terminal,
        }
    };
    assert!(terminal_result.is_ok());
    let Ok(terminal) = terminal_result else {
        stop_server(running).await;
        return;
    };
    let payload = match terminal {
        NdjsonOutcome::Terminated(ProgressFrame::Result { payload, .. }) => payload,
        other => {
            assert!(
                matches!(
                    other,
                    NdjsonOutcome::Terminated(ProgressFrame::Result { .. })
                ),
                "expected terminal result frame"
            );
            stop_server(running).await;
            return;
        }
    };
    let parsed = serde_json::from_value::<voom_worker_protocol::ProbeFileResult>(payload);
    assert!(parsed.is_ok());
    let Ok(result) = parsed else {
        stop_server(running).await;
        return;
    };
    assert_eq!(result.provider, "ffprobe");
    assert_eq!(result.status, voom_worker_protocol::ProbeFileStatus::Probed);
    assert_eq!(result.pre_probe.size_bytes, result.post_probe.size_bytes);
    assert_eq!(
        result.pre_probe.content_hash,
        result.post_probe.content_hash
    );
    assert_eq!(result.snapshot["format"], "sprint10-v1");
    stop_server(running).await;
}

/// ffprobe JSON with `streams` subtitle streams, each carrying `bulk` bytes of a tag the
/// normalizer drops and a title of `title_len` bytes, which it keeps.
fn dense_ffprobe_json(streams: usize, bulk: usize, title_len: usize) -> serde_json::Value {
    let streams: Vec<serde_json::Value> = (0..streams)
        .map(|index| {
            serde_json::json!({"index": index, "codec_type": "subtitle", "codec_name": "subrip",
                "tags": {"title": "t".repeat(title_len), "_STATISTICS_WRITING_APP": "w".repeat(bulk)}})
        })
        .collect();
    serde_json::json!({"format": {"format_name": "matroska,webm"}, "streams": streams})
}

async fn dispatch_with_ffprobe_output(
    dir: &Path,
    output: &serde_json::Value,
    idempotency_key: &str,
) -> ProgressFrame {
    let media_path = write_wav(dir);
    let json_path = dir.join("probe.json");
    std::fs::write(&json_path, output.to_string()).expect("probe JSON should be written");
    let fake_ffprobe =
        write_fake_ffprobe(dir, &format!("cat \"{}\"\nexit 0\n", json_path.display()));
    Box::pin(dispatch_terminal_frame(
        &media_path,
        configured_ffprobe(&fake_ffprobe),
        idempotency_key,
    ))
    .await
}

/// #816: a 64-stream probe whose raw JSON alone exceeds the frame cap still reaches the
/// default-cap reader as one result frame, with every normalized stream intact.
#[tokio::test]
async fn dense_ffprobe_output_returns_bounded_snapshot_over_http() {
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let output = dense_ffprobe_json(64, 1200, 8);
    assert!(output.to_string().len() > voom_worker_protocol::MAX_FRAME_BYTES);

    let terminal = dispatch_with_ffprobe_output(dir.path(), &output, "dense-probe").await;

    let frame_bytes = serde_json::to_vec(&terminal)
        .expect("frame should encode")
        .len();
    assert!(frame_bytes <= voom_worker_protocol::MAX_FRAME_BYTES);
    assert!(
        matches!(terminal, ProgressFrame::Result { .. }),
        "expected a result frame, got {terminal:?}"
    );
    let ProgressFrame::Result { payload, .. } = terminal else {
        return;
    };
    let snapshot = &payload["snapshot"];
    assert_eq!(snapshot["streams"].as_array().map(Vec::len), Some(64));
    assert!(snapshot["raw"]["ffprobe_json_omitted_bytes"].is_u64());
    assert!(snapshot["raw"].get("ffprobe_json").is_none());
}

/// ADR 0122: normalized facts too large for any frame are refused as a permanent
/// per-file `MalformedMedia` failure instead of an oversized frame.
#[tokio::test]
async fn oversized_normalized_snapshot_returns_malformed_media_over_http() {
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let output = dense_ffprobe_json(1, 0, voom_worker_protocol::MAX_PROBE_SNAPSHOT_BYTES);

    let terminal = dispatch_with_ffprobe_output(dir.path(), &output, "oversized-probe").await;

    assert_terminal_error(
        terminal,
        FailureClass::MalformedMedia,
        ErrorCode::MalformedMedia,
    );
}

#[tokio::test]
async fn binary_prints_bound_address_and_stops_on_stdin_close() {
    let binary = env!("CARGO_BIN_EXE_voom-ffprobe-worker");
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let fake_ffprobe = write_fake_ffprobe(dir.path(), "exit 0\n");
    let mut child = tokio::process::Command::new(binary)
        .env("VOOM_WORKER_ID", "7")
        .env("VOOM_WORKER_EPOCH", "3")
        .env("VOOM_WORKER_SECRET", "secret")
        .env("VOOM_WORKER_BIND", "127.0.0.1:0")
        .env(FFPROBE_BIN_ENV, fake_ffprobe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("worker binary should spawn");

    let stdout = child.stdout.take().expect("worker stdout should be piped");
    let mut lines = BufReader::new(stdout).lines();
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("worker should print bound address before timeout")
        .expect("worker stdout read should succeed")
        .expect("worker should print one stdout line");
    assert!(
        line.strip_prefix("BOUND addr=")
            .and_then(|addr| addr.parse::<std::net::SocketAddr>().ok())
            .is_some(),
        "unexpected worker bound line: {line}"
    );

    drop(child.stdin.take());
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("worker should stop after stdin closes")
        .expect("worker wait should succeed");

    if !status.success() {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _read = pipe.read_to_string(&mut stderr).await;
        }
        assert!(status.success(), "worker exited {status}: {stderr}");
    }
}

#[tokio::test]
async fn binary_does_not_bind_when_ffprobe_dependency_is_missing() {
    let binary = env!("CARGO_BIN_EXE_voom-ffprobe-worker");
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(binary)
            .env("VOOM_WORKER_ID", "7")
            .env("VOOM_WORKER_EPOCH", "3")
            .env("VOOM_WORKER_SECRET", "secret")
            .env("VOOM_WORKER_BIND", "127.0.0.1:0")
            .env(FFPROBE_BIN_ENV, dir.path().join("missing-ffprobe"))
            .output(),
    )
    .await
    .expect("worker startup should finish before timeout")
    .expect("worker process should launch");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success(), "worker unexpectedly succeeded");
    assert!(
        !stdout.contains("BOUND addr="),
        "worker advertised readiness without ffprobe: {stdout}"
    );
    assert!(
        stderr.contains("ffprobe"),
        "startup error should identify ffprobe: {stderr}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[expect(
    clippy::panic,
    reason = "outer-timeout failure is emitted only after bounded process cleanup"
)]
async fn delayed_worker_hung_version_probe_reports_inner_timeout_and_reaps() {
    let binary = env!("CARGO_BIN_EXE_voom-ffprobe-worker");
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let pid_file = dir.path().join("ffprobe.pid");
    let fake_ffprobe = write_hung_version_ffprobe(dir.path(), &pid_file);
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", "sleep 1; exec \"$1\"", "delayed-worker", binary])
        .env("VOOM_FFPROBE_PROFILE", "native")
        .env("VOOM_WORKER_ID", "7")
        .env("VOOM_WORKER_EPOCH", "3")
        .env("VOOM_WORKER_SECRET", "secret")
        .env("VOOM_WORKER_BIND", "127.0.0.1:0")
        .env(FFPROBE_BIN_ENV, &fake_ffprobe)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command.spawn().expect("worker process should launch");
    let process_group = child.id().expect("worker should have PID");
    let mut process_group_guard = ProcessGroupGuard::new(process_group);
    let stdout = child.stdout.take().expect("stdout should be piped");
    let stderr = child.stderr.take().expect("stderr should be piped");
    let mut stdout = tokio::spawn(read_all(stdout));
    let mut stderr = tokio::spawn(read_all(stderr));

    let Ok(status) = tokio::time::timeout(FFPROBE_STARTUP_TIMEOUT, child.wait()).await else {
        let mut cleanup_errors = Vec::new();
        if let Err(error) = process_group_guard.kill_now() {
            cleanup_errors.push(format!("process-group kill: {error}"));
        }
        bounded_child_cleanup(&mut child, &mut cleanup_errors).await;
        bounded_pipe_cleanup(&mut stdout, "stdout", &mut cleanup_errors).await;
        bounded_pipe_cleanup(&mut stderr, "stderr", &mut cleanup_errors).await;
        if let Err(error) = cleanup_recorded_process(&pid_file) {
            cleanup_errors.push(error);
        }
        panic!(
            "outer ffprobe supervisor timeout won before inner cleanup; cleanup: {}",
            cleanup_errors.join("; ")
        );
    };
    let status = status.expect("worker wait should succeed");
    let stdout = stdout.await.expect("stdout drain task should succeed");
    let stderr = stderr.await.expect("stderr drain task should succeed");
    let recorded_pid = wait_for_pid_file(&pid_file, Duration::from_secs(5));
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    let expected_timeout = format!(
        "version check exceeded {} seconds",
        FFPROBE_VERSION_TIMEOUT.as_secs()
    );

    assert!(!status.success(), "worker unexpectedly succeeded");
    assert!(
        !stdout.contains("BOUND addr="),
        "worker advertised readiness before dependency validation: {stdout}"
    );
    assert!(
        stderr.contains("ffprobe"),
        "startup error should identify ffprobe: {stderr}"
    );
    assert!(
        stderr.contains(&expected_timeout),
        "startup error should report {expected_timeout:?}: {stderr}"
    );
    assert_process_exited(recorded_pid.trim());
    process_group_guard.disarm();
}

#[tokio::test]
async fn malformed_payload_returns_terminal_domain_error_over_http_success() {
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let fake_ffprobe = write_fake_ffprobe(dir.path(), "exit 0\n");
    let config = configured_ffprobe(&fake_ffprobe);
    let (addr, running) = running_server(config).await.expect("server starts");
    let client = HttpClient::new(addr);

    // `path` must be a string; an integer makes ProbeFileRequest decoding
    // fail. The worker must answer HTTP 200 with a terminal
    // MalformedWorkerResult frame, not an HTTP 400 transport error.
    let request = OperationRequest {
        operation: OperationKind::ProbeFile,
        lease_id: LeaseId(42),
        payload: serde_json::json!({"path": 12}),
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    };
    let dispatch_result = client
        .dispatch(&credentials(), "malformed-payload", request)
        .await;
    assert!(
        dispatch_result.is_ok(),
        "malformed payload must not become a transport error: {dispatch_result:?}"
    );
    let mut dispatch = dispatch_result.expect("dispatch ok");
    let terminal = dispatch.frames.next_frame().await.expect("terminal frame");
    stop_server(running).await;
    match terminal {
        NdjsonOutcome::Terminated(frame) => assert_terminal_error(
            frame,
            FailureClass::MalformedWorkerResult,
            ErrorCode::MalformedWorkerResult,
        ),
        other => assert!(
            matches!(other, NdjsonOutcome::Terminated(_)),
            "expected terminal error frame, got {other:?}"
        ),
    }
}

async fn dispatch_terminal_frame(
    media_path: &Path,
    config: FfprobeConfig,
    idempotency_key: &str,
) -> ProgressFrame {
    let running_result = running_server(config).await;
    assert!(running_result.is_ok());
    let Ok((addr, running)) = running_result else {
        return fallback_error_frame();
    };
    let client = HttpClient::new(addr);
    let request = Box::pin(probe_request(media_path, LeaseId(42))).await;
    let dispatch_result = client
        .dispatch(&credentials(), idempotency_key, request)
        .await;
    assert!(
        dispatch_result.is_ok(),
        "worker-domain failures must not become transport errors"
    );
    let Ok(mut dispatch) = dispatch_result else {
        stop_server(running).await;
        return fallback_error_frame();
    };
    let terminal_result = loop {
        match dispatch.frames.next_frame().await {
            Ok(NdjsonOutcome::Frame(_)) => {}
            terminal => break terminal,
        }
    };
    assert!(terminal_result.is_ok(), "{terminal_result:?}");
    stop_server(running).await;
    let Ok(terminal) = terminal_result else {
        return fallback_error_frame();
    };
    match terminal {
        NdjsonOutcome::Terminated(frame) => frame,
        other => {
            assert!(
                matches!(other, NdjsonOutcome::Terminated(_)),
                "expected terminal frame"
            );
            fallback_error_frame()
        }
    }
}

fn assert_terminal_error(frame: ProgressFrame, class: FailureClass, code: ErrorCode) {
    let (actual_class, actual_code, message, payload) = match frame {
        ProgressFrame::Error {
            class,
            code,
            message,
            payload,
            ..
        } => (class, code, message, payload),
        other => {
            assert!(
                matches!(other, ProgressFrame::Error { .. }),
                "expected terminal error frame"
            );
            return;
        }
    };
    assert_eq!(actual_class, class);
    assert_eq!(actual_code, code);
    assert!(!message.trim().is_empty());
    assert!(payload.is_some());
}

async fn running_server(
    config: FfprobeConfig,
) -> Result<(std::net::SocketAddr, ServerRunning), ProtocolError> {
    let server = HttpServer::new(credentials(), operation_handler(config));
    let running = server
        .serve(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .await?;
    Ok((running.bound, running))
}

async fn stop_server(running: ServerRunning) {
    let _send_result = running.shutdown.send(());
    let _join_result = running.joined.await;
}

fn credentials() -> WorkerCredentials {
    WorkerCredentials {
        worker_id: WorkerId(7),
        worker_epoch: 3,
        secret: SecretString::from("secret"),
    }
}

async fn probe_request(path: &Path, lease_id: LeaseId) -> OperationRequest {
    let observed_result = Box::pin(observe_file_facts(path)).await;
    assert!(observed_result.is_ok());
    let Ok(observed) = observed_result else {
        return OperationRequest {
            operation: OperationKind::ProbeFile,
            lease_id,
            payload: serde_json::Value::Null,
            heartbeat_deadline_ms: 1_000,
            progress_idle_deadline_ms: 1_000,
        };
    };
    let request = ProbeFileRequest {
        path: path.to_string_lossy().into_owned(),
        expected: ExpectedFileFacts {
            size_bytes: observed.size_bytes,
            content_hash: observed.content_hash,
            modified_at: observed.modified_at,
            local_file_key: observed.local_file_key,
        },
        guard: None,
    };
    let payload_result = serde_json::to_value(request);
    assert!(payload_result.is_ok());
    let Ok(payload) = payload_result else {
        return OperationRequest {
            operation: OperationKind::ProbeFile,
            lease_id,
            payload: serde_json::Value::Null,
            heartbeat_deadline_ms: 1_000,
            progress_idle_deadline_ms: 1_000,
        };
    };
    OperationRequest {
        operation: OperationKind::ProbeFile,
        lease_id,
        payload,
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    }
}

fn write_wav(dir: &Path) -> PathBuf {
    let path = dir.join("tone.wav");
    let bytes = tiny_wav_bytes();
    let write_result = std::fs::write(&path, bytes);
    assert!(write_result.is_ok());
    path
}

fn tiny_wav_bytes() -> Vec<u8> {
    let samples: [i16; 8] = [0, 6000, 0, -6000, 0, 6000, 0, -6000];
    let data_len = u32::try_from(samples.len() * 2).unwrap_or(0);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&8_000_u32.to_le_bytes());
    bytes.extend_from_slice(&16_000_u32.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

fn write_fake_ffprobe(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("ffprobe");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"${{1:-}}\" = '-version' ]; then printf 'ffprobe version test-helper Copyright\\n'; exit 0; fi\n\
         {body}"
    );
    let write_result = voom_test_support::executable::write_executable(&path, script);
    assert!(write_result.is_ok(), "{write_result:?}");
    path
}

fn write_hung_version_ffprobe(dir: &Path, pid_file: &Path) -> PathBuf {
    let path = dir.join("ffprobe-hung-version");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"${{1:-}}\" = '-version' ]; then \
         printf '%s' $$ > '{}'; exec sleep 60; fi\n\
         exit 1\n",
        pid_file.display()
    );
    voom_test_support::executable::write_executable(&path, script)
        .expect("hung ffprobe fixture should be executable");
    path
}

async fn read_all(mut pipe: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)
        .await
        .expect("worker output should be readable");
    bytes
}

fn wait_for_pid_file(path: &Path, timeout: Duration) -> String {
    let started = Instant::now();
    loop {
        if let Ok(pid) = std::fs::read_to_string(path) {
            return pid;
        }
        assert!(
            started.elapsed() < timeout,
            "ffprobe helper did not create PID file {}",
            path.display()
        );
        std::thread::yield_now();
    }
}

fn process_exists(pid: &str) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid)
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn assert_process_exited(pid: &str) {
    assert!(!process_exists(pid), "child process {pid} still exists");
}

fn signal_process_group(process_group: u32) -> std::io::Result<()> {
    let status = std::process::Command::new("kill")
        .arg("-KILL")
        .arg("--")
        .arg(format!("-{process_group}"))
        .status()?;
    if status.success() {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "kill exited with {status} for process group {process_group}"
    )))
}

struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    const fn new(process_group: u32) -> Self {
        Self(Some(process_group))
    }

    fn kill_now(&mut self) -> std::io::Result<()> {
        let Some(process_group) = self.0 else {
            return Ok(());
        };
        signal_process_group(process_group)?;
        self.0 = None;
        Ok(())
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(process_group) = self.0 {
            let _result = signal_process_group(process_group);
        }
    }
}

async fn bounded_child_cleanup(child: &mut tokio::process::Child, errors: &mut Vec<String>) {
    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(_status)) => return,
        Ok(Err(error)) => errors.push(format!("direct worker wait: {error}")),
        Err(_) => errors.push("direct worker wait exceeded five seconds".to_owned()),
    }
    if let Err(error) = child.start_kill() {
        errors.push(format!("direct worker kill: {error}"));
    }
    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(_status)) => {}
        Ok(Err(error)) => errors.push(format!("post-kill worker wait: {error}")),
        Err(_) => errors.push("post-kill worker wait exceeded five seconds".to_owned()),
    }
}

async fn bounded_pipe_cleanup(
    pipe: &mut tokio::task::JoinHandle<Vec<u8>>,
    name: &str,
    errors: &mut Vec<String>,
) {
    match tokio::time::timeout(Duration::from_secs(5), &mut *pipe).await {
        Ok(Ok(_bytes)) => {}
        Ok(Err(error)) => errors.push(format!("{name} drain task: {error}")),
        Err(_) => {
            pipe.abort();
            errors.push(format!("{name} drain exceeded five seconds"));
        }
    }
}

fn cleanup_recorded_process(pid_file: &Path) -> Result<(), String> {
    let Ok(pid) = std::fs::read_to_string(pid_file) else {
        return Ok(());
    };
    let pid = pid.trim();
    if process_exists(pid) {
        let status = std::process::Command::new("kill")
            .arg("-KILL")
            .arg(pid)
            .status()
            .map_err(|error| format!("ffprobe helper kill failed: {error}"))?;
        if !status.success() {
            return Err(format!("ffprobe helper kill exited with {status}"));
        }
    }
    let started = Instant::now();
    while process_exists(pid) {
        if started.elapsed() >= Duration::from_secs(5) {
            return Err(format!("ffprobe helper {pid} survived cleanup"));
        }
        std::thread::yield_now();
    }
    Ok(())
}

fn configured_ffprobe(path: &Path) -> FfprobeConfig {
    FfprobeConfig::from_env_pairs([(FFPROBE_BIN_ENV, path.as_os_str())])
        .expect("fake ffprobe version check should succeed")
}

fn fallback_error_frame() -> ProgressFrame {
    ProgressFrame::Error {
        lease_id: LeaseId(42),
        seq: 0,
        emitted_at: time::OffsetDateTime::now_utc(),
        class: FailureClass::WorkerCrash,
        code: ErrorCode::WorkerCrash,
        message: "test fallback".to_owned(),
        payload: None,
    }
}
