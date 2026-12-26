use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use time::OffsetDateTime;
use voom_core::format_iso8601;
use voom_worker_protocol::{
    OperationDispatch, OperationFuture, OperationHandler, OperationKind, OperationRequest,
    OperationResponse, ProbeFileRequest, ProbeFileResult, ProbeFileStatus, ProgressFrame,
    ProtocolError, ToolRunRecorder, ToolRunReports, tool_run_frame,
};

use crate::WorkerError;
use crate::ffprobe::{FfprobeConfig, FfprobeError, malformed_worker_result};
use crate::observe::observe_file_facts_counted;
use crate::video_facts::probe_snapshot;

#[must_use]
pub fn operation_handler(config: FfprobeConfig) -> OperationHandler {
    Arc::new(move |req| handle_operation(req, config.clone()))
}

fn handle_operation(req: OperationRequest, mut config: FfprobeConfig) -> OperationFuture {
    Box::pin(async move {
        if req.operation != OperationKind::ProbeFile {
            return Err(ProtocolError::UnknownOperation {
                name: format!("{:?}", req.operation),
            });
        }

        let lease_id = req.lease_id;
        let accepted_at = OffsetDateTime::now_utc();
        // A malformed payload is a terminal worker result on HTTP 200 so
        // retries replay it; a protocol error would evict the idempotency row.
        let payload: ProbeFileRequest = match serde_json::from_value(req.payload) {
            Ok(payload) => payload,
            Err(err) => {
                let worker_err = malformed_worker_result(
                    "decode_request",
                    format!("probe_file payload decode: {err}"),
                );
                return error_dispatch(lease_id, accepted_at, &worker_err);
            }
        };

        let (recorder, tool_runs) = ToolRunRecorder::channel();
        config.tool_runs = recorder;
        let progress = Arc::new(AtomicU64::new(0));
        stream_operation(
            lease_id,
            accepted_at,
            req.progress_idle_deadline_ms,
            tool_runs,
            progress.clone(),
            async move { Box::pin(probe_file(&payload, &config, &progress)).await },
        )
    })
}

async fn probe_file(
    request: &ProbeFileRequest,
    config: &FfprobeConfig,
    progress: &AtomicU64,
) -> Result<ProbeFileResult, FfprobeError> {
    // ADRs 0120 and 0145 admit only positively identified native files.
    #[cfg(target_os = "linux")]
    if let Some(guard) = &request.guard
        && let Some(result) =
            Box::pin(crate::guard::probe_reused(request, guard, config, progress)).await?
    {
        return Ok(result);
    }
    let path = PathBuf::from(&request.path);
    let pre_probe = Box::pin(observe_file_facts_counted(&path, progress))
        .await
        .map_err(FfprobeError::from)?;
    verify_expected_facts("pre_probe", &pre_probe, &request.expected)?;

    let probed_at = format_iso8601(OffsetDateTime::now_utc());
    let snapshot = count_while(progress, probe_snapshot(&path, config, &probed_at)).await?;

    let post_probe = Box::pin(observe_file_facts_counted(&path, progress))
        .await
        .map_err(FfprobeError::from)?;
    verify_expected_facts("post_probe", &post_probe, &request.expected)?;
    verify_pre_post_match(&pre_probe, &post_probe)?;

    Ok(ProbeFileResult {
        status: ProbeFileStatus::Probed,
        provider: "ffprobe".to_owned(),
        provider_version: config.provider_version().to_owned(),
        pre_probe,
        post_probe,
        snapshot,
        hash_source: None,
    })
}

/// Counts on while ffprobe runs. Each run of it has a time limit of its own.
pub(crate) async fn count_while<F: Future>(progress: &AtomicU64, runs: F) -> F::Output {
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    let mut runs = std::pin::pin!(runs);
    loop {
        tokio::select! {
            biased;
            output = &mut runs => return output,
            _ = ticker.tick() => {
                progress.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

fn verify_expected_facts(
    stage: &str,
    observed: &voom_worker_protocol::ObservedFileFacts,
    expected: &voom_worker_protocol::ExpectedFileFacts,
) -> Result<(), FfprobeError> {
    if observed.size_bytes == expected.size_bytes && observed.content_hash == expected.content_hash
    {
        return Ok(());
    }
    Err(checksum_mismatch(
        stage,
        "observed file facts differ from expected size/hash",
        serde_json::json!({
            "stage": stage,
            "expected": expected,
            "observed": observed,
        }),
    ))
}

fn verify_pre_post_match(
    pre_probe: &voom_worker_protocol::ObservedFileFacts,
    post_probe: &voom_worker_protocol::ObservedFileFacts,
) -> Result<(), FfprobeError> {
    if pre_probe.size_bytes == post_probe.size_bytes
        && pre_probe.content_hash == post_probe.content_hash
    {
        return Ok(());
    }
    Err(checksum_mismatch(
        "post_probe",
        "post-probe file facts differ from pre-probe facts",
        serde_json::json!({
            "stage": "post_probe",
            "pre_probe": pre_probe,
            "post_probe": post_probe,
        }),
    ))
}

/// Reports while more of the file is read or ffprobe runs. A read that hangs is silent, so the
/// agent ends it.
fn stream_operation<F>(
    lease_id: voom_core::LeaseId,
    accepted_at: OffsetDateTime,
    progress_idle_deadline_ms: u32,
    mut tool_runs: ToolRunReports,
    progress: Arc<AtomicU64>,
    operation: F,
) -> Result<OperationDispatch, ProtocolError>
where
    F: Future<Output = Result<ProbeFileResult, FfprobeError>> + Send + 'static,
{
    let (mut writer, dispatch) = OperationDispatch::streaming(OperationResponse {
        lease_id,
        accepted_at,
    });
    writer.write_frame(&progress_frame(lease_id, 0))?;
    tokio::spawn(async move {
        let interval_ms = (u64::from(progress_idle_deadline_ms) / 2).clamp(1, 5_000);
        let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms));
        ticker.tick().await;
        let mut operation = Box::pin(operation);
        let mut seq = 1;
        let mut reported = 0;
        loop {
            tokio::select! {
                biased;
                report = tool_runs.next() => {
                    if writer.write_frame(&tool_run_frame(lease_id, seq, report)).is_err() {
                        return;
                    }
                    seq += 1;
                }
                result = &mut operation => {
                    while let Some(report) = tool_runs.try_next() {
                        if writer.write_frame(&tool_run_frame(lease_id, seq, report)).is_err() {
                            return;
                        }
                        seq += 1;
                    }
                    let frame = terminal_frame(lease_id, seq, result);
                    let _ = writer.write_frame(&frame);
                    return;
                }
                // Returning drops the operation, which ends its ffprobe.
                () = writer.closed() => return,
                _ = ticker.tick() => {
                    let reached = progress.load(Ordering::Relaxed);
                    if reached == reported {
                        continue;
                    }
                    reported = reached;
                    if writer.write_frame(&progress_frame(lease_id, seq)).is_err() {
                        return;
                    }
                    seq += 1;
                }
            }
        }
    });
    Ok(dispatch)
}

fn progress_frame(lease_id: voom_core::LeaseId, seq: u64) -> ProgressFrame {
    ProgressFrame::Progress {
        lease_id,
        seq,
        emitted_at: OffsetDateTime::now_utc(),
        percent: None,
        message: Some("ffprobe active".to_owned()),
        payload: Some(serde_json::json!({"provider": "ffprobe"})),
    }
}

fn terminal_frame(
    lease_id: voom_core::LeaseId,
    seq: u64,
    result: Result<ProbeFileResult, FfprobeError>,
) -> ProgressFrame {
    let result = result.and_then(|result| {
        serde_json::to_value(result).map_err(|err| {
            malformed_worker_result("encode_result", format!("operation result encode: {err}"))
        })
    });
    match result {
        Ok(payload) => ProgressFrame::Result {
            lease_id,
            seq,
            emitted_at: OffsetDateTime::now_utc(),
            payload,
        },
        Err(err) => error_frame(lease_id, seq, &err),
    }
}

fn error_dispatch(
    lease_id: voom_core::LeaseId,
    accepted_at: OffsetDateTime,
    err: &FfprobeError,
) -> Result<OperationDispatch, ProtocolError> {
    let frame = error_frame(lease_id, 0, err);
    Ok(OperationDispatch::buffered(
        OperationResponse {
            lease_id,
            accepted_at,
        },
        body_from_frames(&[frame])?,
    ))
}

fn error_frame(lease_id: voom_core::LeaseId, seq: u64, err: &FfprobeError) -> ProgressFrame {
    ProgressFrame::Error {
        lease_id,
        seq,
        emitted_at: OffsetDateTime::now_utc(),
        class: err.failure_class(),
        code: err.error_code(),
        message: err.to_string(),
        payload: Some(err.payload()),
    }
}

fn body_from_frames(frames: &[ProgressFrame]) -> Result<Vec<u8>, ProtocolError> {
    let mut body = Vec::new();
    for frame in frames {
        body.extend_from_slice(&serde_json::to_vec(frame).map_err(|err| {
            ProtocolError::InvalidPayload {
                detail: format!("frame encode: {err}"),
            }
        })?);
        body.push(b'\n');
    }
    Ok(body)
}

impl From<WorkerError> for FfprobeError {
    fn from(value: WorkerError) -> Self {
        match value {
            WorkerError::ArtifactUnavailable(message) => Self::ArtifactUnavailable {
                payload: serde_json::json!({
                    "stage": "observe_file",
                    "message": message,
                }),
                message,
            },
            WorkerError::ArtifactChecksumMismatch(message) => Self::ArtifactChecksumMismatch {
                payload: serde_json::json!({
                    "stage": "observe_file",
                    "message": message,
                }),
                message,
            },
            WorkerError::MalformedMedia(message) => Self::MalformedMedia {
                payload: serde_json::json!({
                    "stage": "normalize_snapshot",
                    "message": message,
                }),
                message,
            },
            WorkerError::MalformedWorkerResult(message) => malformed_worker_result(
                "normalize_ffprobe_json",
                format!("ffprobe JSON normalization failed: {message}"),
            ),
        }
    }
}

fn checksum_mismatch(stage: &str, message: &str, payload: serde_json::Value) -> FfprobeError {
    FfprobeError::ArtifactChecksumMismatch {
        payload,
        message: format!("{stage}: {message}"),
    }
}

#[cfg(test)]
#[path = "handler_test.rs"]
mod tests;
