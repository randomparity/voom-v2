use time::OffsetDateTime;
use voom_worker_protocol::{
    OperationDispatch, OperationRequest, ProtocolError, TakePicturesRequest, TakePicturesResult,
    ToolRunReports,
};

use super::stream::{decode_payload, stream_operation};
use super::{StreamingOperation, TranscodeVideoError};
use crate::ffmpeg::{FfmpegConfig, take_pictures};

pub(super) fn run(
    req: OperationRequest,
    accepted_at: OffsetDateTime,
    config: FfmpegConfig,
    tool_runs: ToolRunReports,
) -> Result<OperationDispatch, ProtocolError> {
    let request = match decode_payload::<TakePicturesRequest>(
        req.payload,
        req.lease_id,
        accepted_at,
        "take_pictures",
    )? {
        Ok(request) => request,
        Err(dispatch) => return Ok(dispatch),
    };
    stream_operation(
        StreamingOperation {
            lease_id: req.lease_id,
            accepted_at,
            progress_idle_deadline_ms: req.progress_idle_deadline_ms,
            started_message: "taking pictures of a scene started",
            active_message: "taking pictures of a scene in progress",
        },
        tool_runs,
        config.progress.clone(),
        async move { handle_take_pictures(&request, &config).await },
    )
}

/// Take the picture at the same time out of a converted file and its original (ADR 0189).
///
/// # Errors
/// Returns an error when one of the files has no picture at that time, when they cannot be compared
/// picture by picture, and when `FFmpeg` could not be used.
pub async fn handle_take_pictures(
    request: &TakePicturesRequest,
    config: &FfmpegConfig,
) -> Result<TakePicturesResult, TranscodeVideoError> {
    Ok(take_pictures(config, request).await?)
}
