use time::OffsetDateTime;
use voom_worker_protocol::{
    OperationDispatch, OperationRequest, ProtocolError, ScoreQualityRequest, ScoreQualityResult,
    ToolRunReports,
};

use super::stream::{decode_payload, stream_operation};
use super::{StreamingOperation, TranscodeVideoError};
use crate::ffmpeg::{FfmpegConfig, score_files};

pub(super) fn run(
    req: OperationRequest,
    accepted_at: OffsetDateTime,
    config: FfmpegConfig,
    tool_runs: ToolRunReports,
) -> Result<OperationDispatch, ProtocolError> {
    let request = match decode_payload::<ScoreQualityRequest>(
        req.payload,
        req.lease_id,
        accepted_at,
        "score_quality",
    )? {
        Ok(request) => request,
        Err(dispatch) => return Ok(dispatch),
    };
    stream_operation(
        StreamingOperation {
            lease_id: req.lease_id,
            accepted_at,
            progress_idle_deadline_ms: req.progress_idle_deadline_ms,
            started_message: "scoring of a converted file started",
            active_message: "scoring of a converted file in progress",
        },
        tool_runs,
        config.progress.clone(),
        async move { handle_score_quality(&request, &config).await },
    )
}

/// Score a converted file against its original (ADR 0189). The caller has compared both files with
/// their records.
///
/// # Errors
/// Returns an error when the files cannot be compared picture by picture, and when `FFmpeg` could not
/// be used.
pub async fn handle_score_quality(
    request: &ScoreQualityRequest,
    config: &FfmpegConfig,
) -> Result<ScoreQualityResult, TranscodeVideoError> {
    Ok(score_files(config, request).await?)
}
