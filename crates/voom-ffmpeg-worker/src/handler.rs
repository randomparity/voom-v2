mod audio;
mod binding;
mod check;
mod contract;
mod copy_checks;
mod pictures;
mod score;
mod stream;
mod verify;
mod video;

#[cfg(test)]
mod handler_test_support;

use crate::ffmpeg::{FfmpegConfig, FfmpegError, Progress};
use crate::observe::ObserveError;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use voom_core::{ErrorCode, FailureClass, LeaseId};
use voom_worker_protocol::{
    ExtractAudioRequest, OperationFuture, OperationHandler, OperationKind, OperationRequest,
    ProtocolError, ToolRunRecorder, TranscodeAudioRequest, TranscodeVideoRequest,
};

pub use audio::{handle_extract_audio, handle_transcode_audio};
pub use check::handle_check_finished_file;
pub use pictures::handle_take_pictures;
pub use score::handle_score_quality;
use stream::{decode_payload, error_dispatch, stream_operation};
pub use video::handle_transcode_video;

const PROVIDER: &str = "ffmpeg";
const MAX_PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct StreamingOperation {
    lease_id: LeaseId,
    accepted_at: OffsetDateTime,
    progress_idle_deadline_ms: u32,
    started_message: &'static str,
    active_message: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscodeVideoError {
    ConfigInvalid {
        message: String,
        payload: serde_json::Value,
    },
    ArtifactUnavailable {
        message: String,
        payload: serde_json::Value,
    },
    ArtifactChecksumMismatch {
        message: String,
        payload: serde_json::Value,
    },
    ExternalSystemUnavailable {
        message: String,
        payload: serde_json::Value,
    },
    MalformedMedia {
        message: String,
        payload: serde_json::Value,
    },
    MalformedWorkerResult {
        message: String,
        payload: serde_json::Value,
    },
    /// The system ended a tool of this step by a signal.
    WorkerCrash {
        message: String,
        payload: serde_json::Value,
    },
}

pub type TranscodeAudioError = TranscodeVideoError;
pub type ExtractAudioError = TranscodeVideoError;

impl TranscodeVideoError {
    #[must_use]
    pub const fn failure_class(&self) -> FailureClass {
        match self {
            Self::ConfigInvalid { .. } => FailureClass::WorkerConfigInvalid,
            Self::MalformedWorkerResult { .. } => FailureClass::MalformedWorkerResult,
            Self::ArtifactUnavailable { .. } => FailureClass::ArtifactUnavailable,
            Self::ArtifactChecksumMismatch { .. } => FailureClass::ArtifactChecksumMismatch,
            Self::ExternalSystemUnavailable { .. } => FailureClass::ExternalSystemUnavailable,
            Self::MalformedMedia { .. } => FailureClass::MalformedMedia,
            Self::WorkerCrash { .. } => FailureClass::WorkerCrash,
        }
    }

    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        self.failure_class().into_error_code()
    }

    #[must_use]
    pub fn payload(&self) -> serde_json::Value {
        match self {
            Self::ConfigInvalid { payload, .. }
            | Self::ArtifactUnavailable { payload, .. }
            | Self::ArtifactChecksumMismatch { payload, .. }
            | Self::ExternalSystemUnavailable { payload, .. }
            | Self::MalformedMedia { payload, .. }
            | Self::MalformedWorkerResult { payload, .. }
            | Self::WorkerCrash { payload, .. } => payload.clone(),
        }
    }
}

impl Display for TranscodeVideoError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConfigInvalid { message, .. } => write!(f, "config invalid: {message}"),
            Self::ArtifactUnavailable { message, .. } => {
                write!(f, "artifact unavailable: {message}")
            }
            Self::ArtifactChecksumMismatch { message, .. } => {
                write!(f, "artifact checksum mismatch: {message}")
            }
            Self::ExternalSystemUnavailable { message, .. } => {
                write!(f, "external system unavailable: {message}")
            }
            Self::MalformedMedia { message, .. } => {
                write!(f, "malformed media: {message}")
            }
            Self::MalformedWorkerResult { message, .. } => {
                write!(f, "malformed worker result: {message}")
            }
            Self::WorkerCrash { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for TranscodeVideoError {}

#[must_use]
pub fn handle_operation(req: OperationRequest) -> OperationFuture {
    handle_operation_with_config(req, None)
}

#[must_use]
pub fn operation_handler(config: FfmpegConfig) -> OperationHandler {
    Arc::new(move |req| handle_operation_with_config(req, Some(config.clone())))
}

const fn is_supported(operation: OperationKind) -> bool {
    matches!(
        operation,
        OperationKind::TranscodeVideo
            | OperationKind::TranscodeAudio
            | OperationKind::ExtractAudio
            | OperationKind::CheckFinishedFile
            | OperationKind::ScoreQuality
            | OperationKind::TakePictures
    )
}

fn handle_operation_with_config(
    req: OperationRequest,
    config: Option<FfmpegConfig>,
) -> OperationFuture {
    Box::pin(async move {
        let lease_id = req.lease_id;
        let accepted_at = OffsetDateTime::now_utc();
        let operation = req.operation;
        if !is_supported(operation) {
            return Err(ProtocolError::UnknownOperation {
                name: format!("{operation:?}"),
            });
        }
        let Some(mut config) = config else {
            return error_dispatch(
                lease_id,
                accepted_at,
                &config_invalid("preflight", "ffmpeg config was not provided".to_owned()),
                0,
            );
        };
        let (recorder, tool_runs) = ToolRunRecorder::channel();
        config.tool_runs = recorder;
        config.progress = Progress::default();

        match operation {
            OperationKind::TranscodeVideo => {
                let payload = match decode_payload::<TranscodeVideoRequest>(
                    req.payload,
                    lease_id,
                    accepted_at,
                    "transcode_video",
                )? {
                    Ok(payload) => payload,
                    Err(dispatch) => return Ok(dispatch),
                };
                stream_operation(
                    StreamingOperation {
                        lease_id,
                        accepted_at,
                        progress_idle_deadline_ms: req.progress_idle_deadline_ms,
                        started_message: "video transcode started",
                        active_message: "video transcode in progress",
                    },
                    tool_runs,
                    config.progress.clone(),
                    async move { handle_transcode_video(&payload, &config).await },
                )
            }
            OperationKind::TranscodeAudio => {
                let payload = match decode_payload::<TranscodeAudioRequest>(
                    req.payload,
                    lease_id,
                    accepted_at,
                    "transcode_audio",
                )? {
                    Ok(payload) => payload,
                    Err(dispatch) => return Ok(dispatch),
                };
                stream_operation(
                    StreamingOperation {
                        lease_id,
                        accepted_at,
                        progress_idle_deadline_ms: req.progress_idle_deadline_ms,
                        started_message: "audio transcode started",
                        active_message: "audio transcode in progress",
                    },
                    tool_runs,
                    config.progress.clone(),
                    async move { handle_transcode_audio(&payload, &config).await },
                )
            }
            OperationKind::ExtractAudio => {
                let payload = match decode_payload::<ExtractAudioRequest>(
                    req.payload,
                    lease_id,
                    accepted_at,
                    "extract_audio",
                )? {
                    Ok(payload) => payload,
                    Err(dispatch) => return Ok(dispatch),
                };
                stream_operation(
                    StreamingOperation {
                        lease_id,
                        accepted_at,
                        progress_idle_deadline_ms: req.progress_idle_deadline_ms,
                        started_message: "audio extraction started",
                        active_message: "audio extraction in progress",
                    },
                    tool_runs,
                    config.progress.clone(),
                    async move { handle_extract_audio(&payload, &config).await },
                )
            }
            OperationKind::CheckFinishedFile => check::run(req, accepted_at, config, tool_runs),
            OperationKind::ScoreQuality => score::run(req, accepted_at, config, tool_runs),
            OperationKind::TakePictures => pictures::run(req, accepted_at, config, tool_runs),
            _ => unreachable!("unsupported operation returned before config validation"),
        }
    })
}

impl From<ObserveError> for TranscodeVideoError {
    fn from(value: ObserveError) -> Self {
        match value {
            ObserveError::ArtifactUnavailable(message) => Self::ArtifactUnavailable {
                payload: serde_json::json!({"stage": "observe_file", "message": message}),
                message,
            },
            ObserveError::ArtifactChecksumMismatch(message) => Self::ArtifactChecksumMismatch {
                payload: serde_json::json!({"stage": "observe_file", "message": message}),
                message,
            },
        }
    }
}

impl From<FfmpegError> for TranscodeVideoError {
    fn from(value: FfmpegError) -> Self {
        match value {
            FfmpegError::FfmpegFailed(message) | FfmpegError::FfprobeFailed(message) => {
                Self::ExternalSystemUnavailable {
                    payload: serde_json::json!({"stage": "ffmpeg", "message": message}),
                    message,
                }
            }
            FfmpegError::Crashed(message) => Self::WorkerCrash {
                payload: serde_json::json!({"stage": "ffmpeg", "message": message}),
                message,
            },
            FfmpegError::MalformedMedia(message) => Self::MalformedMedia {
                payload: serde_json::json!({"stage": "ffmpeg", "message": message}),
                message,
            },
            FfmpegError::OutputFactsMismatch(message) => Self::MalformedWorkerResult {
                payload: serde_json::json!({"stage": "output_probe", "message": message}),
                message,
            },
            FfmpegError::UnsupportedInput(message) => Self::ConfigInvalid {
                payload: serde_json::json!({"stage": "input_probe", "message": message}),
                message,
            },
            FfmpegError::RequestRejected(message) => config_invalid("request", message),
        }
    }
}

fn config_invalid(stage: &str, message: String) -> TranscodeVideoError {
    TranscodeVideoError::ConfigInvalid {
        payload: serde_json::json!({"stage": stage, "message": message}),
        message,
    }
}

fn malformed_worker_result(stage: &str, message: String) -> TranscodeVideoError {
    TranscodeVideoError::MalformedWorkerResult {
        payload: serde_json::json!({"stage": stage, "message": message}),
        message,
    }
}

#[cfg(test)]
#[path = "handler_test.rs"]
mod tests;
