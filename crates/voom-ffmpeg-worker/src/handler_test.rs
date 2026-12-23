use crate::ffmpeg::{FfmpegConfig, FfmpegError};
use voom_core::{ErrorCode, FailureClass, LeaseId};
use voom_worker_protocol::{
    OperationDispatch, OperationFuture, OperationKind, OperationRequest, ProgressFrame,
    ProtocolError,
};

use super::*;
use crate::handler::handler_test_support::config;

/// Returns a config backed by stub binaries plus the `TempDir` guard. Hold the
/// guard for the test's duration so the tempdir is cleaned up afterward.
fn config_path() -> (FfmpegConfig, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    (config, dir)
}

fn handle_operation_with_test_config(
    req: OperationRequest,
    config: FfmpegConfig,
) -> OperationFuture {
    operation_handler(config)(req)
}

fn dispatch_frames(dispatch: OperationDispatch) -> Vec<ProgressFrame> {
    let voom_worker_protocol::http::OperationBody::Buffered(body) = dispatch.body else {
        panic!("ffmpeg worker should buffer test responses");
    };
    body.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

fn assert_terminal_error(frame: &ProgressFrame, class: FailureClass, code: ErrorCode) {
    let ProgressFrame::Error {
        class: actual_class,
        code: actual_code,
        message,
        payload,
        ..
    } = frame
    else {
        panic!("expected terminal error frame, got {frame:?}");
    };
    assert_eq!(*actual_class, class);
    assert_eq!(*actual_code, code);
    assert!(!message.trim().is_empty());
    assert!(payload.is_some());
}

#[test]
fn ffmpeg_malformed_media_maps_to_non_retriable_malformed_media() {
    // The transient tool failures stay ExternalSystemUnavailable...
    let transient: TranscodeVideoError = FfmpegError::FfmpegFailed("boom".to_owned()).into();
    assert_eq!(
        transient.failure_class(),
        FailureClass::ExternalSystemUnavailable
    );
    assert!(transient.failure_class().is_retriable());
    // ...while a structural-input fault surfaces the permanent MalformedMedia
    // class + code (#248).
    let malformed: TranscodeVideoError =
        FfmpegError::MalformedMedia("Invalid data found when processing input".to_owned()).into();
    assert_eq!(malformed.failure_class(), FailureClass::MalformedMedia);
    assert_eq!(malformed.error_code(), ErrorCode::MalformedMedia);
    assert!(!malformed.failure_class().is_retriable());
}

#[tokio::test]
async fn malformed_request_payload_is_accepted_then_terminal_error() {
    let request = OperationRequest {
        operation: OperationKind::TranscodeVideo,
        lease_id: LeaseId(42),
        payload: serde_json::json!({"input": 1}),
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    };

    let (config, _config_dir) = config_path();
    let frames = dispatch_frames(
        handle_operation_with_test_config(request, config)
            .await
            .unwrap(),
    );

    assert_terminal_error(
        frames.last().unwrap(),
        FailureClass::MalformedWorkerResult,
        ErrorCode::MalformedWorkerResult,
    );
}

#[tokio::test]
async fn unsupported_operation_returns_unknown_operation_protocol_error() {
    let request = OperationRequest {
        operation: OperationKind::ProbeFile,
        lease_id: LeaseId(42),
        payload: serde_json::Value::Null,
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    };

    let err = handle_operation(request).await.unwrap_err();

    assert!(matches!(err, ProtocolError::UnknownOperation { .. }));
}

#[tokio::test]
async fn transcode_audio_operation_decodes_typed_payload() {
    let request = OperationRequest {
        operation: OperationKind::TranscodeAudio,
        lease_id: LeaseId(42),
        payload: serde_json::json!({"input": 1}),
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    };

    let (config, _config_dir) = config_path();
    let frames = dispatch_frames(
        handle_operation_with_test_config(request, config)
            .await
            .unwrap(),
    );

    let ProgressFrame::Error { message, .. } = frames.last().unwrap() else {
        panic!("expected terminal error");
    };
    assert!(message.contains("transcode_audio payload decode"));
}

#[tokio::test]
async fn extract_audio_operation_decodes_typed_payload() {
    let request = OperationRequest {
        operation: OperationKind::ExtractAudio,
        lease_id: LeaseId(42),
        payload: serde_json::json!({"input": 1}),
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    };

    let (config, _config_dir) = config_path();
    let frames = dispatch_frames(
        handle_operation_with_test_config(request, config)
            .await
            .unwrap(),
    );

    let ProgressFrame::Error { message, .. } = frames.last().unwrap() else {
        panic!("expected terminal error");
    };
    assert!(message.contains("extract_audio payload decode"));
}
