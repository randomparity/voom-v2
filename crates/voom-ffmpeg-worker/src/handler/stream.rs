use serde::{Serialize, de::DeserializeOwned};
use std::future::Future;
use std::time::Duration;
use time::OffsetDateTime;
use voom_core::LeaseId;
use voom_worker_protocol::{
    OperationDispatch, OperationResponse, ProgressFrame, ProtocolError, ToolRunReports,
    tool_run_frame,
};

use crate::ffmpeg::Progress;

use super::{
    MAX_PROGRESS_INTERVAL, PROVIDER, StreamingOperation, TranscodeVideoError,
    malformed_worker_result,
};

pub(super) fn stream_operation<T, F>(
    context: StreamingOperation,
    mut tool_runs: ToolRunReports,
    progress: Progress,
    operation: F,
) -> Result<OperationDispatch, ProtocolError>
where
    T: Serialize + Send + 'static,
    F: Future<Output = Result<T, TranscodeVideoError>> + Send + 'static,
{
    let response = OperationResponse {
        lease_id: context.lease_id,
        accepted_at: context.accepted_at,
    };
    let (mut writer, dispatch) = OperationDispatch::streaming(response);
    writer.write_frame(&progress_frame(
        context.lease_id,
        0,
        context.accepted_at,
        context.started_message,
    ))?;
    tokio::spawn(async move {
        let interval = progress_interval(context.progress_idle_deadline_ms);
        let mut ticker = tokio::time::interval(interval);
        ticker.tick().await;
        let mut operation = Box::pin(operation);
        let mut seq = 1;
        loop {
            tokio::select! {
                biased;
                report = tool_runs.next() => {
                    if writer.write_frame(&tool_run_frame(context.lease_id, seq, report)).is_err() {
                        return;
                    }
                    seq += 1;
                }
                result = &mut operation => {
                    while let Some(report) = tool_runs.try_next() {
                        if writer
                            .write_frame(&tool_run_frame(context.lease_id, seq, report))
                            .is_err()
                        {
                            return;
                        }
                        seq += 1;
                    }
                    let frame = match result {
                        Ok(result) => match result_frame(context.lease_id, seq, result) {
                            Ok(frame) => frame,
                            Err(err) => error_frame(
                                context.lease_id,
                                &malformed_worker_result(
                                    "encode_result",
                                    format!("operation result encode: {err}"),
                                ),
                                seq,
                            ),
                        },
                        Err(err) => error_frame(context.lease_id, &err, seq),
                    };
                    let _ = writer.write_frame(&frame);
                    return;
                }
                // Returning drops the operation, which ends its tools.
                () = writer.closed() => return,
                _ = ticker.tick() => {
                    let message = progress.get();
                    let frame = progress_frame(
                        context.lease_id,
                        seq,
                        OffsetDateTime::now_utc(),
                        message.as_deref().unwrap_or(context.active_message),
                    );
                    if writer.write_frame(&frame).is_err() {
                        return;
                    }
                    seq += 1;
                }
            }
        }
    });
    Ok(dispatch)
}

pub(super) fn error_dispatch(
    lease_id: LeaseId,
    accepted_at: OffsetDateTime,
    err: &TranscodeVideoError,
    seq: u64,
) -> Result<OperationDispatch, ProtocolError> {
    Ok(OperationDispatch::buffered(
        OperationResponse {
            lease_id,
            accepted_at,
        },
        body_from_frames(&[error_frame(lease_id, err, seq)])?,
    ))
}

fn result_frame<T: Serialize>(
    lease_id: LeaseId,
    seq: u64,
    result: T,
) -> Result<ProgressFrame, ProtocolError> {
    let payload = serde_json::to_value(result).map_err(|err| ProtocolError::InvalidPayload {
        detail: format!("operation result encode: {err}"),
    })?;
    Ok(ProgressFrame::Result {
        lease_id,
        seq,
        emitted_at: OffsetDateTime::now_utc(),
        payload,
    })
}

fn progress_frame(
    lease_id: LeaseId,
    seq: u64,
    emitted_at: OffsetDateTime,
    message: &str,
) -> ProgressFrame {
    ProgressFrame::Progress {
        lease_id,
        seq,
        emitted_at,
        percent: None,
        message: Some(message.to_owned()),
        payload: Some(serde_json::json!({"provider": PROVIDER})),
    }
}

fn progress_interval(progress_idle_deadline_ms: u32) -> Duration {
    let half_deadline_ms = u64::from(progress_idle_deadline_ms)
        .saturating_div(2)
        .max(1);
    Duration::from_millis(half_deadline_ms).min(MAX_PROGRESS_INTERVAL)
}

pub(super) fn decode_payload<T: DeserializeOwned>(
    payload: serde_json::Value,
    lease_id: LeaseId,
    accepted_at: OffsetDateTime,
    operation: &str,
) -> Result<Result<T, OperationDispatch>, ProtocolError> {
    match serde_json::from_value::<T>(payload) {
        Ok(payload) => Ok(Ok(payload)),
        Err(err) => {
            let worker_err = malformed_worker_result(
                "decode_request",
                format!("{operation} payload decode: {err}"),
            );
            Ok(Err(error_dispatch(lease_id, accepted_at, &worker_err, 0)?))
        }
    }
}

fn error_frame(lease_id: LeaseId, err: &TranscodeVideoError, seq: u64) -> ProgressFrame {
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

#[cfg(test)]
#[path = "stream_test.rs"]
mod tests;
