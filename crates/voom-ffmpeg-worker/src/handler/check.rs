use std::path::Path;

use time::OffsetDateTime;
use voom_worker_protocol::{
    CheckFinishedFileRequest, CheckFinishedFileResult, FileContent, OperationDispatch,
    OperationRequest, ProtocolError, ToolRunReports,
};

use super::stream::{decode_payload, stream_operation};
use super::{StreamingOperation, TranscodeVideoError};
use crate::ffmpeg::FfmpegConfig;
use crate::ffmpeg::content::{
    decode_original, finished_content, finished_problems, needs_decoded_original, original_content,
    original_problems,
};
use crate::ffmpeg::film;
use crate::observe::observe_file_facts;

pub(super) fn run(
    req: OperationRequest,
    accepted_at: OffsetDateTime,
    config: FfmpegConfig,
    tool_runs: ToolRunReports,
) -> Result<OperationDispatch, ProtocolError> {
    let request = match decode_payload::<CheckFinishedFileRequest>(
        req.payload,
        req.lease_id,
        accepted_at,
        "check_finished_file",
    )? {
        Ok(request) => request,
        Err(dispatch) => return Ok(dispatch),
    };
    stream_operation(
        StreamingOperation {
            lease_id: req.lease_id,
            accepted_at,
            progress_idle_deadline_ms: req.progress_idle_deadline_ms,
            started_message: "check of a finished file started",
            active_message: "check of a finished file in progress",
        },
        tool_runs,
        config.progress.clone(),
        async move { handle_check_finished_file(&request, &config).await },
    )
}

/// Compare a finished file with its original (ADR 0183).
///
/// The caller has compared the finished file with its record. What is wrong with one of the files
/// is part of the result.
///
/// # Errors
/// Returns an error when a file or `FFmpeg` could not be used, so that nothing was found out.
pub async fn handle_check_finished_file(
    request: &CheckFinishedFileRequest,
    config: &FfmpegConfig,
) -> Result<CheckFinishedFileResult, TranscodeVideoError> {
    let mut result = CheckFinishedFileResult {
        problems: Vec::new(),
        original: None,
        finished: None,
    };
    let path = Path::new(&request.original_path);
    let observed = observe_file_facts(path).await?;
    let expected = &request.original_expected;
    if observed.size_bytes != expected.size_bytes || observed.content_hash != expected.content_hash
    {
        let problem = "the original has changed since it was scanned";
        result.problems.push(problem.to_owned());
        return Ok(result);
    }
    let mut original = original_content(config, path).await?;
    let config = &config.for_length(original.stated_ms.and_then(|ms| ms.try_into().ok()));
    result.problems = original_problems(&original);
    if result.problems.is_empty() {
        let finished = finished_content(config, Path::new(&request.finished_path)).await?;
        let expected = |original: &FileContent| {
            if request.film_rebuilt {
                film::expected_content(original)
            } else {
                original.clone()
            }
        };
        if needs_decoded_original(&finished, &expected(&original)) {
            decode_original(config, path, &mut original).await?;
            result.problems = original_problems(&original);
        }
        let problems = finished_problems(&finished, &expected(&original));
        result.problems.extend(problems);
        result.finished = Some(finished);
    }
    result.original = Some(original);
    Ok(result)
}
