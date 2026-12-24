use crate::DEFAULT_PROCESS_TIMEOUT;
use crate::ffmpeg::{FfmpegConfig, probe_input};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use voom_core::{FailureClass, LeaseId, WorkerId};
use voom_worker_protocol::http::{HttpClient, HttpServer};
use voom_worker_protocol::{ClientHandle, ServerHandle};
use voom_worker_protocol::{
    NdjsonOutcome, OperationFuture, OperationKind, OperationRequest, ProgressFrame,
    WorkerCredentials,
};

use super::*;
use crate::handler::handler_test_support::stub_bin;
use crate::handler::{StreamingOperation, TranscodeVideoError};

#[tokio::test]
async fn bounded_command_error_preserves_classification_and_terminal_frame() {
    for (prefix, class, termination, status) in [
        (
            "Invalid data found when processing input",
            FailureClass::MalformedMedia,
            "exit 42",
            "status 42",
        ),
        (
            "transient dependency failure",
            FailureClass::ExternalSystemUnavailable,
            "exit 42",
            "status 42",
        ),
        (
            "Invalid data found when processing input",
            FailureClass::WorkerCrash,
            "kill -TERM $$",
            "ffprobe was ended by signal 15",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let diagnostic = dir.path().join("diagnostic");
        let filler = format!("{}\n", "\u{1}".repeat(99)).repeat(700);
        std::fs::write(&diagnostic, format!("{prefix}: {filler}")).unwrap();
        let binary = stub_bin(
            dir.path(),
            "ffprobe",
            &format!(
                "#!/bin/sh\ncat '{}'\ncat '{}' >&2\n{termination}\n",
                diagnostic.display(),
                diagnostic.display()
            ),
        );
        let config = FfmpegConfig::new(
            binary.clone(),
            binary,
            "test".into(),
            DEFAULT_PROCESS_TIMEOUT,
        );
        let err: TranscodeVideoError = probe_input(&config, &dir.path().join("input"))
            .await
            .unwrap_err()
            .into();
        assert_eq!(err.failure_class(), class);
        assert_eq!(err.error_code(), class.into_error_code());
        let lease = LeaseId(u64::MAX);
        let frame = error_frame(lease, &err, 0);
        let bytes = body_from_frames(std::slice::from_ref(&frame)).unwrap();
        assert!(bytes.len() - 1 <= voom_worker_protocol::MAX_FRAME_BYTES);
        let outcome = voom_worker_protocol::NdjsonReader::new(bytes.as_slice(), lease)
            .next_frame()
            .await
            .unwrap();
        assert_eq!(outcome, NdjsonOutcome::Terminated(frame));
        assert!(err.to_string().contains(&format!("{status}: [truncated ")));
        assert!(
            !err.to_string().contains(prefix),
            "classify before bounding"
        );
    }
}

#[tokio::test]
async fn streaming_operation_acknowledges_and_reports_progress_before_completion() {
    const PROGRESS_IDLE_DEADLINE_MS: u32 = 40;

    let credentials = WorkerCredentials {
        worker_id: WorkerId(7),
        worker_epoch: 1,
        secret: "secret".to_owned().into(),
    };
    let operation_release = Arc::new(tokio::sync::Notify::new());
    let handler_release = Arc::clone(&operation_release);
    let handler = Arc::new(move |request: OperationRequest| {
        let operation_release = Arc::clone(&handler_release);
        Box::pin(async move {
            let (recorder, tool_runs) = voom_worker_protocol::ToolRunRecorder::channel();
            stream_operation(
                StreamingOperation {
                    lease_id: request.lease_id,
                    accepted_at: OffsetDateTime::now_utc(),
                    progress_idle_deadline_ms: PROGRESS_IDLE_DEADLINE_MS,
                    started_message: "started",
                    active_message: "active",
                },
                tool_runs,
                Progress::default(),
                async move {
                    let run = recorder
                        .start(
                            &std::process::Command::new("ffmpeg"),
                            voom_worker_protocol::ToolRunPurpose::Encode,
                            voom_worker_protocol::MediaTool::Ffmpeg,
                            None,
                        )
                        .unwrap();
                    operation_release.notified().await;
                    run.failed("stopped by the test");
                    Ok(serde_json::json!({"status": "done"}))
                },
            )
        }) as OperationFuture
    });
    let running = HttpServer::new(credentials.clone(), handler)
        .serve("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let client = HttpClient::with_timeouts(
        running.bound,
        Duration::from_secs(1),
        Duration::from_secs(1),
    );
    let request = OperationRequest {
        operation: OperationKind::TranscodeVideo,
        lease_id: LeaseId(42),
        payload: serde_json::json!({}),
        heartbeat_deadline_ms: 100,
        progress_idle_deadline_ms: PROGRESS_IDLE_DEADLINE_MS,
    };

    let mut dispatch = client
        .dispatch(&credentials, "streaming-ack", request)
        .await
        .unwrap();

    let mut progress_count = 0;
    let mut runs = Vec::new();
    loop {
        let outcome = tokio::time::timeout(Duration::from_secs(1), dispatch.frames.next_frame())
            .await
            .unwrap()
            .unwrap();
        match outcome {
            NdjsonOutcome::Frame(ProgressFrame::Progress { .. }) => {
                progress_count += 1;
                if progress_count == 2 {
                    operation_release.notify_one();
                }
            }
            NdjsonOutcome::Frame(ProgressFrame::ToolRun { report, .. }) => {
                runs.push((progress_count, report));
            }
            NdjsonOutcome::Terminated(ProgressFrame::Result { .. }) => break,
            other => {
                assert!(matches!(
                    other,
                    NdjsonOutcome::Terminated(ProgressFrame::Result { .. })
                ));
                break;
            }
        }
    }
    assert!(progress_count >= 2);
    let [(before, started), (_, ended)] = &runs[..] else {
        unreachable!("the start and the end both arrive before the result: {runs:?}")
    };
    assert!(*before < 2, "the start is not held back until the end");
    assert_eq!(started.run_id(), ended.run_id());
    let _ = running.shutdown.send(());
    let _ = running.joined.await;
}

#[tokio::test]
async fn an_operation_ends_when_its_caller_goes_away() {
    struct SaysWhenDropped(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for SaysWhenDropped {
        fn drop(&mut self) {
            self.0.take().map(|sender| sender.send(()));
        }
    }

    let (sender, dropped) = tokio::sync::oneshot::channel();
    let (_recorder, tool_runs) = voom_worker_protocol::ToolRunRecorder::channel();
    let guard = SaysWhenDropped(Some(sender));
    let dispatch = stream_operation(
        StreamingOperation {
            lease_id: LeaseId(42),
            accepted_at: OffsetDateTime::now_utc(),
            progress_idle_deadline_ms: 60_000,
            started_message: "started",
            active_message: "active",
        },
        tool_runs,
        Progress::default(),
        async move {
            let _guard = guard;
            std::future::pending::<()>().await;
            Ok(serde_json::json!({}))
        },
    )
    .unwrap();
    drop(dispatch);
    tokio::time::timeout(Duration::from_secs(5), dropped)
        .await
        .unwrap()
        .unwrap();
}
