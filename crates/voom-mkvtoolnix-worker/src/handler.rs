use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;
use voom_core::{ErrorCode, FailureClass, LeaseId};
use voom_worker_protocol::container_extent::find_incomplete_container;
use voom_worker_protocol::{
    ObservedFileFacts, OperationDispatch, OperationFuture, OperationHandler, OperationKind,
    OperationRequest, OperationResponse, ProgressFrame, ProtocolError, RemuxExpectedFacts,
    RemuxRequest, RemuxResult, RemuxStatus, RemuxStreamRef, RemuxTrackGroup, ToolRunRecorder,
    ToolRunReports, tool_run_frame,
};

use crate::mkvmerge::{
    MkvmergeTrack, MkvmergeTrackKind, identify_output, identify_tracks, ordered_keep_streams,
    reject_option_like_path, run_mkvmerge_remux,
};
use crate::observe::{ObserveError, observe_error, observe_file_facts};
use crate::preflight::{MkvmergeConfig, MkvtoolnixError};

const PROVIDER: &str = "mkvtoolnix";
const MAX_PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MkvtoolnixWorkerError {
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

impl MkvtoolnixWorkerError {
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

impl Display for MkvtoolnixWorkerError {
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
            Self::MalformedMedia { message, .. } => write!(f, "malformed media: {message}"),
            Self::MalformedWorkerResult { message, .. } => {
                write!(f, "malformed worker result: {message}")
            }
            Self::WorkerCrash { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for MkvtoolnixWorkerError {}

#[must_use]
pub fn handle_operation(req: OperationRequest) -> OperationFuture {
    handle_operation_with_config(req, None)
}

#[must_use]
pub fn operation_handler(config: MkvmergeConfig) -> OperationHandler {
    Arc::new(move |req| handle_operation_with_config(req, Some(config.clone())))
}

fn handle_operation_with_config(
    req: OperationRequest,
    config: Option<MkvmergeConfig>,
) -> OperationFuture {
    Box::pin(async move {
        if req.operation != OperationKind::Remux {
            return Err(ProtocolError::UnknownOperation {
                name: format!("{:?}", req.operation),
            });
        }

        let lease_id = req.lease_id;
        let accepted_at = OffsetDateTime::now_utc();
        let progress_idle_deadline_ms = req.progress_idle_deadline_ms;
        let payload = match serde_json::from_value::<RemuxRequest>(req.payload) {
            Ok(payload) => payload,
            Err(err) => {
                return error_dispatch(
                    lease_id,
                    accepted_at,
                    &malformed_worker_result(
                        "decode_request",
                        format!("remux payload decode: {err}"),
                    ),
                    0,
                );
            }
        };
        let Some(mut config) = config else {
            return error_dispatch(
                lease_id,
                accepted_at,
                &config_invalid("preflight", "mkvmerge config was not provided".to_owned()),
                0,
            );
        };

        let (recorder, tool_runs) = ToolRunRecorder::channel();
        config.tool_runs = recorder;
        stream_operation(
            lease_id,
            accepted_at,
            progress_idle_deadline_ms,
            tool_runs,
            async move { handle_remux(&payload, &config).await },
        )
    })
}

pub async fn handle_remux(
    request: &RemuxRequest,
    config: &MkvmergeConfig,
) -> Result<RemuxResult, MkvtoolnixWorkerError> {
    validate_request_contract(request)?;
    let input_path = PathBuf::from(&request.input.path);
    let output_path = PathBuf::from(&request.output.path);
    reject_option_like_path("input_path", &input_path)?;
    reject_option_like_path("output_path", &output_path)?;
    validate_staging_path(Path::new(&request.output.staging_root), &output_path)?;
    reject_existing_output_path(&output_path).await?;

    let input_pre = observe_file_facts(&input_path)
        .await
        .map_err(MkvtoolnixWorkerError::from)?;
    verify_expected_facts("input_pre", &input_pre, &request.input.expected)?;
    let config = &config.for_size(input_pre.size_bytes);
    reject_incomplete_input(&input_path).await?;
    let input_mapping = identify_tracks(config, &input_path)
        .await
        .map_err(MkvtoolnixWorkerError::from)?;
    validate_source_streams(&request.selection.source_streams, &input_mapping)?;
    if !request.selection.keep_streams.iter().any(|stream| {
        input_mapping
            .track_for_provider_index(stream.provider_stream_index)
            .is_some_and(|track| track.kind.matches_group(RemuxTrackGroup::Video))
    }) {
        return Err(config_invalid(
            "selection",
            "selection must include at least one video stream".to_owned(),
        ));
    }
    validate_all_source_video_streams_kept(request, &input_mapping)?;
    validate_source_audio_preserved(request, &input_mapping)?;
    run_mkvmerge_remux(config, request, &input_mapping)
        .await
        .map_err(MkvtoolnixWorkerError::from)?;
    let input_post = observe_file_facts(&input_path)
        .await
        .map_err(MkvtoolnixWorkerError::from)?;
    verify_observed_match("input_post", &input_pre, &input_post)?;
    let output = observe_file_facts(&output_path)
        .await
        .map_err(MkvtoolnixWorkerError::from)?;
    let output_probe = identify_output(config, &output_path)
        .await
        .map_err(MkvtoolnixWorkerError::from)?;
    validate_output_selection(request, &input_mapping, &output_probe.mapping)?;

    Ok(RemuxResult {
        status: RemuxStatus::Remuxed,
        provider: PROVIDER.to_owned(),
        provider_version: config.provider_version.clone(),
        input_pre,
        input_post,
        output,
        output_container: voom_worker_protocol::REMUX_CONTAINER_MKV.to_owned(),
        kept_snapshot_stream_ids: request
            .selection
            .keep_streams
            .iter()
            .map(|stream| stream.snapshot_stream_id.clone())
            .collect(),
        default_snapshot_stream_ids: request
            .selection
            .default_streams
            .iter()
            .map(|stream| stream.snapshot_stream_id.clone())
            .collect(),
    })
}

/// Refuse an input that is shorter than its container declares: `mkvmerge`
/// would remux it with exit 0 and write a new, shorter duration, so no later
/// step could see that content was missing.
async fn reject_incomplete_input(path: &Path) -> Result<(), MkvtoolnixWorkerError> {
    match find_incomplete_container(path)
        .await
        .map_err(observe_error)?
    {
        None => Ok(()),
        Some(incomplete) => Err(MkvtoolnixWorkerError::MalformedMedia {
            message: incomplete.to_string(),
            payload: serde_json::json!({
                "stage": "input_extent",
                "declared_bytes": incomplete.declared_bytes,
                "actual_bytes": incomplete.actual_bytes,
            }),
        }),
    }
}

fn validate_request_contract(request: &RemuxRequest) -> Result<(), MkvtoolnixWorkerError> {
    if request.output.overwrite {
        return Err(config_invalid(
            "request",
            "overwrite must be false".to_owned(),
        ));
    }
    if !voom_worker_protocol::is_supported_remux_container(&request.output.container) {
        return Err(config_invalid(
            "request",
            "remux output container must be mkv".to_owned(),
        ));
    }
    if request.selection.keep_streams.is_empty() {
        return Err(config_invalid(
            "selection",
            "selection must include at least one video stream".to_owned(),
        ));
    }
    reject_duplicate_refs("keep_streams", &request.selection.keep_streams)?;
    reject_duplicate_refs("default_streams", &request.selection.default_streams)?;
    reject_duplicate_refs(
        "clear_default_streams",
        &request.selection.clear_default_streams,
    )?;
    reject_duplicate_refs("head_streams", &request.selection.head_streams)?;
    validate_ref_subset(
        "default_streams",
        &request.selection.default_streams,
        &request.selection.keep_streams,
    )?;
    validate_ref_subset(
        "clear_default_streams",
        &request.selection.clear_default_streams,
        &request.selection.keep_streams,
    )?;
    validate_ref_subset(
        "head_streams",
        &request.selection.head_streams,
        &request.selection.keep_streams,
    )?;
    Ok(())
}

fn reject_duplicate_refs(
    field: &str,
    streams: &[RemuxStreamRef],
) -> Result<(), MkvtoolnixWorkerError> {
    let mut snapshot_ids = BTreeSet::new();
    let mut provider_indexes = BTreeSet::new();
    for stream in streams {
        if !snapshot_ids.insert(stream.snapshot_stream_id.as_str()) {
            return Err(config_invalid(
                "selection",
                format!("duplicate snapshot_stream_id in {field}"),
            ));
        }
        if !provider_indexes.insert(stream.provider_stream_index) {
            return Err(config_invalid(
                "selection",
                format!("duplicate provider_stream_index in {field}"),
            ));
        }
    }
    Ok(())
}

fn validate_ref_subset(
    field: &str,
    streams: &[RemuxStreamRef],
    keep_streams: &[RemuxStreamRef],
) -> Result<(), MkvtoolnixWorkerError> {
    for stream in streams {
        if !keep_streams.iter().any(|kept| {
            kept.snapshot_stream_id == stream.snapshot_stream_id
                && kept.provider_stream_index == stream.provider_stream_index
        }) {
            return Err(config_invalid(
                "selection",
                format!("{field} must be a subset of keep_streams"),
            ));
        }
    }
    Ok(())
}

fn validate_staging_path(
    staging_root: &Path,
    output_path: &Path,
) -> Result<(), MkvtoolnixWorkerError> {
    let root = canonical_existing_dir_no_symlink(staging_root)?;
    if staging_root != root {
        return Err(config_invalid(
            "output_path",
            "staging root must be canonical".to_owned(),
        ));
    }
    let parent = output_path.parent().ok_or_else(|| {
        config_invalid(
            "output_path",
            "output path has no parent directory".to_owned(),
        )
    })?;
    let parent = canonical_existing_dir_no_symlink(parent)?;
    if !parent.starts_with(root) {
        return Err(config_invalid(
            "output_path",
            "output parent escapes staging root".to_owned(),
        ));
    }
    Ok(())
}

async fn reject_existing_output_path(output_path: &Path) -> Result<(), MkvtoolnixWorkerError> {
    match tokio::fs::symlink_metadata(output_path).await {
        Ok(_) => Err(config_invalid(
            "output_path",
            "output path already exists".to_owned(),
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(config_invalid("output_path", err.to_string())),
    }
}

/// mkvmerge leaves out tracks that it cannot read, and the indexes of the request then name other
/// tracks. It lists the attachments behind the tracks.
fn validate_source_streams(
    expected: &[RemuxTrackGroup],
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
) -> Result<(), MkvtoolnixWorkerError> {
    if input_mapping.has_uncertain_order() {
        return Err(config_invalid(
            "selection",
            "unsupported media shape: this MPEG program stream has several tracks of one kind, and \
             mkvmerge lists them in another order than the scan, so a track could be taken for \
             another one; a policy phase with `transcode video` before this one makes an MKV file, \
             which it can use"
                .to_owned(),
        ));
    }
    let listed = input_mapping.kinds_without_attachments();
    let same = expected.len() >= listed.len()
        && listed
            .iter()
            .zip(expected)
            .all(|(kind, group)| *kind == MkvmergeTrackKind::Other || kind.matches_group(*group))
        && expected
            .iter()
            .skip(listed.len())
            .all(|group| *group == RemuxTrackGroup::Attachment);
    if expected.is_empty() || same {
        return Ok(());
    }
    Err(config_invalid(
        "selection",
        format!(
            "unsupported media shape: mkvmerge lists the tracks {listed:?}, but the scan found \
             {expected:?}, so a track could be taken for another one"
        ),
    ))
}

fn validate_all_source_video_streams_kept(
    request: &RemuxRequest,
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
) -> Result<(), MkvtoolnixWorkerError> {
    let kept_provider_indexes = request
        .selection
        .keep_streams
        .iter()
        .map(|stream| stream.provider_stream_index)
        .collect::<BTreeSet<_>>();
    let missing_video_indexes = input_mapping
        .provider_indexes_for_group(RemuxTrackGroup::Video)
        .into_iter()
        .filter(|provider_index| !kept_provider_indexes.contains(provider_index))
        .collect::<Vec<_>>();
    if missing_video_indexes.is_empty() {
        return Ok(());
    }
    Err(config_invalid(
        "selection",
        format!(
            "unsupported media shape: must keep all source video streams; missing provider indexes {missing_video_indexes:?}"
        ),
    ))
}

fn validate_source_audio_preserved(
    request: &RemuxRequest,
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
) -> Result<(), MkvtoolnixWorkerError> {
    let source_audio_indexes = input_mapping.provider_indexes_for_group(RemuxTrackGroup::Audio);
    if source_audio_indexes.is_empty() {
        return Ok(());
    }
    let keeps_source_audio = request
        .selection
        .keep_streams
        .iter()
        .any(|stream| source_audio_indexes.contains(&stream.provider_stream_index));
    if keeps_source_audio {
        return Ok(());
    }
    Err(config_invalid(
        "selection",
        "selection must include at least one source audio stream".to_owned(),
    ))
}

fn canonical_existing_dir_no_symlink(path: &Path) -> Result<PathBuf, MkvtoolnixWorkerError> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|err| config_invalid("path", format!("{}: {err}", path.display())))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(config_invalid(
            "path",
            format!("path is not a non-symlink directory: {}", path.display()),
        ));
    }
    path.canonicalize()
        .map_err(|err| config_invalid("path", format!("{}: {err}", path.display())))
}

fn verify_expected_facts(
    stage: &str,
    observed: &ObservedFileFacts,
    expected: &RemuxExpectedFacts,
) -> Result<(), MkvtoolnixWorkerError> {
    if observed.size_bytes == expected.size_bytes && observed.content_hash == expected.content_hash
    {
        if expected.modified_at.is_some() && observed.modified_at != expected.modified_at {
            return Err(MkvtoolnixWorkerError::ArtifactChecksumMismatch {
                message: "input facts differ from expected modified_at".to_owned(),
                payload: serde_json::json!({"stage": stage, "expected": expected, "observed": observed}),
            });
        }
        if expected.local_file_key.is_some() && observed.local_file_key != expected.local_file_key {
            return Err(MkvtoolnixWorkerError::ArtifactChecksumMismatch {
                message: "input facts differ from expected local_file_key".to_owned(),
                payload: serde_json::json!({"stage": stage, "expected": expected, "observed": observed}),
            });
        }
        return Ok(());
    }
    Err(MkvtoolnixWorkerError::ArtifactChecksumMismatch {
        message: "input facts differ from expected size/hash".to_owned(),
        payload: serde_json::json!({"stage": stage, "expected": expected, "observed": observed}),
    })
}

fn verify_observed_match(
    stage: &str,
    before: &ObservedFileFacts,
    after: &ObservedFileFacts,
) -> Result<(), MkvtoolnixWorkerError> {
    if before.size_bytes == after.size_bytes && before.content_hash == after.content_hash {
        Ok(())
    } else {
        Err(MkvtoolnixWorkerError::ArtifactChecksumMismatch {
            message: "input changed while remux was running".to_owned(),
            payload: serde_json::json!({"stage": stage, "before": before, "after": after}),
        })
    }
}

fn validate_output_selection(
    request: &RemuxRequest,
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
    output_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
) -> Result<(), MkvtoolnixWorkerError> {
    let expected_order = expected_output_stream_order(request, input_mapping)?;
    if output_mapping.track_count() != expected_order.len() {
        return Err(malformed_worker_result(
            "output_probe",
            format!(
                "selected stream mismatch: expected {} output tracks, got {}",
                expected_order.len(),
                output_mapping.track_count()
            ),
        ));
    }

    let saw_video = (0..expected_order.len()).any(|output_index| {
        u32::try_from(output_index)
            .ok()
            .and_then(|provider_index| output_mapping.track_for_provider_index(provider_index))
            .is_some_and(|track| track.kind.matches_group(RemuxTrackGroup::Video))
    });
    if !saw_video {
        return Err(malformed_worker_result(
            "output_probe",
            "output must include at least one video track".to_owned(),
        ));
    }

    for (output_index, kept_stream) in expected_order.iter().enumerate() {
        validate_output_track_identity(
            input_mapping,
            output_mapping,
            &expected_order,
            kept_stream,
            output_index,
        )?;
    }

    validate_output_default_flags(request, input_mapping, &expected_order, output_mapping)?;
    validate_output_forced_flags(request, input_mapping, &expected_order, output_mapping)
}

fn validate_output_default_flags(
    request: &RemuxRequest,
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
    expected_order: &[&RemuxStreamRef],
    output_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
) -> Result<(), MkvtoolnixWorkerError> {
    let selected = request
        .selection
        .default_streams
        .iter()
        .map(|stream| {
            (
                stream.snapshot_stream_id.as_str(),
                stream.provider_stream_index,
            )
        })
        .collect::<BTreeSet<_>>();
    let cleared = request
        .selection
        .clear_default_streams
        .iter()
        .map(|stream| {
            (
                stream.snapshot_stream_id.as_str(),
                stream.provider_stream_index,
            )
        })
        .collect::<BTreeSet<_>>();
    let expected_default = expected_order
        .iter()
        .filter_map(|stream| {
            let identity = (
                stream.snapshot_stream_id.as_str(),
                stream.provider_stream_index,
            );
            let is_default = if selected.contains(&identity) {
                true
            } else if cleared.contains(&identity) {
                false
            } else {
                input_mapping
                    .track_for_provider_index(stream.provider_stream_index)?
                    .default
            };
            is_default.then(|| stream.snapshot_stream_id.clone())
        })
        .collect::<Vec<_>>();
    let actual_default = expected_order
        .iter()
        .enumerate()
        .filter_map(|(index, stream)| {
            let provider_index = u32::try_from(index).ok()?;
            let track = output_mapping.track_for_provider_index(provider_index)?;
            track.default.then(|| stream.snapshot_stream_id.clone())
        })
        .collect::<Vec<_>>();
    if actual_default != expected_default {
        return Err(malformed_worker_result(
            "output_probe",
            format!(
                "default stream mismatch: expected {expected_default:?}, got {actual_default:?}"
            ),
        ));
    }
    Ok(())
}

fn validate_output_forced_flags(
    request: &RemuxRequest,
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
    expected_order: &[&RemuxStreamRef],
    output_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
) -> Result<(), MkvtoolnixWorkerError> {
    let selected = request
        .selection
        .forced_streams
        .iter()
        .map(|stream| {
            (
                stream.snapshot_stream_id.as_str(),
                stream.provider_stream_index,
            )
        })
        .collect::<BTreeSet<_>>();
    let cleared = request
        .selection
        .clear_forced_streams
        .iter()
        .map(|stream| {
            (
                stream.snapshot_stream_id.as_str(),
                stream.provider_stream_index,
            )
        })
        .collect::<BTreeSet<_>>();
    let expected = expected_order
        .iter()
        .filter_map(|stream| {
            let identity = (
                stream.snapshot_stream_id.as_str(),
                stream.provider_stream_index,
            );
            let is_forced = if selected.contains(&identity) {
                true
            } else if cleared.contains(&identity) {
                false
            } else {
                input_mapping
                    .track_for_provider_index(stream.provider_stream_index)?
                    .forced
            };
            is_forced.then(|| stream.snapshot_stream_id.clone())
        })
        .collect::<Vec<_>>();
    let actual = expected_order
        .iter()
        .enumerate()
        .filter_map(|(index, stream)| {
            let provider_index = u32::try_from(index).ok()?;
            let track = output_mapping.track_for_provider_index(provider_index)?;
            track.forced.then(|| stream.snapshot_stream_id.clone())
        })
        .collect::<Vec<_>>();
    if actual != expected {
        return Err(malformed_worker_result(
            "output_probe",
            format!("forced stream mismatch: expected {expected:?}, got {actual:?}"),
        ));
    }
    Ok(())
}

fn validate_output_track_identity(
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
    output_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
    selected_streams: &[&RemuxStreamRef],
    kept_stream: &RemuxStreamRef,
    output_index: usize,
) -> Result<(), MkvtoolnixWorkerError> {
    let expected_track = input_mapping
        .track_for_provider_index(kept_stream.provider_stream_index)
        .ok_or_else(|| {
            malformed_worker_result(
                "output_probe",
                format!(
                    "selected stream mismatch: missing input track for provider index {}",
                    kept_stream.provider_stream_index
                ),
            )
        })?;
    let output_track = output_track_at(output_mapping, output_index)?;
    if output_track.kind != expected_track.kind {
        return Err(malformed_worker_result(
            "output_probe",
            format!(
                "selected stream mismatch: expected {:?} for {}, got {:?}",
                expected_track.kind, kept_stream.snapshot_stream_id, output_track.kind
            ),
        ));
    }
    validate_ambiguous_track(
        input_mapping,
        selected_streams,
        kept_stream,
        expected_track,
        output_track,
    )?;
    if output_track.commentary != expected_track.commentary {
        return Err(malformed_worker_result(
            "output_probe",
            format!(
                "commentary disposition mismatch: expected {} at output index {output_index}",
                kept_stream.snapshot_stream_id
            ),
        ));
    }
    let identity_must_match = expected_track.kind == MkvmergeTrackKind::Attachment
        || input_mapping
            .provider_indexes_for_kind(expected_track.kind)
            .len()
            > 1;
    if identity_must_match && output_track.fingerprint != expected_track.fingerprint {
        return Err(malformed_worker_result(
            "output_probe",
            format!(
                "selected stream identity mismatch: expected {} at output index {output_index}; input fingerprint {:?}, output fingerprint {:?}",
                kept_stream.snapshot_stream_id,
                expected_track.fingerprint,
                output_track.fingerprint
            ),
        ));
    }
    Ok(())
}

/// Tracks can have the same kind, language and name. Each is selected by its `mkvmerge` ID, so such a
/// track is accepted, unless the track UIDs of a Matroska source show that it is another one.
fn validate_ambiguous_track(
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
    selected_streams: &[&RemuxStreamRef],
    kept_stream: &RemuxStreamRef,
    expected_track: &MkvmergeTrack,
    output_track: &MkvmergeTrack,
) -> Result<(), MkvtoolnixWorkerError> {
    let same_identity = input_mapping
        .provider_indexes_matching_identity(expected_track.kind, &expected_track.fingerprint);
    let selected = selected_streams
        .iter()
        .filter(|stream| same_identity.contains(&stream.provider_stream_index))
        .count();
    if expected_track.kind == MkvmergeTrackKind::Attachment {
        if same_identity.len() > 1 && selected != same_identity.len() {
            return Err(malformed_worker_result(
                "output_probe",
                format!(
                    "selected stream identity is ambiguous for {}: same-kind input provider indexes {same_identity:?} share the same observable fingerprint",
                    kept_stream.snapshot_stream_id
                ),
            ));
        }
        return Ok(());
    }
    let uids = same_identity
        .iter()
        .filter_map(|index| input_mapping.track_for_provider_index(*index)?.uid)
        .collect::<BTreeSet<_>>();
    if same_identity.len() > 1
        && uids.len() == same_identity.len()
        && output_track.uid != expected_track.uid
    {
        return Err(malformed_worker_result(
            "output_probe",
            format!(
                "selected stream identity mismatch: expected {} with track UID {:?}, got {:?}",
                kept_stream.snapshot_stream_id, expected_track.uid, output_track.uid
            ),
        ));
    }
    Ok(())
}

fn output_track_at(
    output_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
    output_index: usize,
) -> Result<&crate::mkvmerge::MkvmergeTrack, MkvtoolnixWorkerError> {
    u32::try_from(output_index)
        .ok()
        .and_then(|provider_index| output_mapping.track_for_provider_index(provider_index))
        .ok_or_else(|| {
            malformed_worker_result(
                "output_probe",
                format!("selected stream mismatch: missing output track at index {output_index}"),
            )
        })
}

fn expected_output_stream_order<'a>(
    request: &'a RemuxRequest,
    input_mapping: &crate::mkvmerge::MkvmergeTrackMapping,
) -> Result<Vec<&'a RemuxStreamRef>, MkvtoolnixWorkerError> {
    ordered_keep_streams(&request.selection, input_mapping).map_err(MkvtoolnixWorkerError::from)
}

fn stream_operation<F>(
    lease_id: LeaseId,
    accepted_at: OffsetDateTime,
    progress_idle_deadline_ms: u32,
    mut tool_runs: ToolRunReports,
    operation: F,
) -> Result<OperationDispatch, ProtocolError>
where
    F: Future<Output = Result<RemuxResult, MkvtoolnixWorkerError>> + Send + 'static,
{
    let (mut writer, dispatch) = OperationDispatch::streaming(OperationResponse {
        lease_id,
        accepted_at,
    });
    writer.write_frame(&progress_frame(lease_id, 0, accepted_at))?;
    tokio::spawn(async move {
        let interval = progress_interval(progress_idle_deadline_ms);
        let mut ticker = tokio::time::interval(interval);
        ticker.tick().await;
        let mut operation = Box::pin(operation);
        let mut seq = 1;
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
                    let frame = match result {
                        Ok(result) => match result_frame(lease_id, seq, result) {
                            Ok(frame) => frame,
                            Err(err) => error_frame(
                                lease_id,
                                &malformed_worker_result(
                                    "encode_result",
                                    format!("remux result encode: {err}"),
                                ),
                                seq,
                            ),
                        },
                        Err(err) => error_frame(lease_id, &err, seq),
                    };
                    let _ = writer.write_frame(&frame);
                    return;
                }
                _ = ticker.tick() => {
                    if writer
                        .write_frame(&progress_frame(
                            lease_id,
                            seq,
                            OffsetDateTime::now_utc(),
                        ))
                        .is_err()
                    {
                        return;
                    }
                    seq += 1;
                }
            }
        }
    });
    Ok(dispatch)
}

fn error_dispatch(
    lease_id: LeaseId,
    accepted_at: OffsetDateTime,
    err: &MkvtoolnixWorkerError,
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

fn result_frame(
    lease_id: LeaseId,
    seq: u64,
    result: RemuxResult,
) -> Result<ProgressFrame, ProtocolError> {
    let payload = serde_json::to_value(result).map_err(|err| ProtocolError::InvalidPayload {
        detail: format!("remux result encode: {err}"),
    })?;
    Ok(ProgressFrame::Result {
        lease_id,
        seq,
        emitted_at: OffsetDateTime::now_utc(),
        payload,
    })
}

fn progress_frame(lease_id: LeaseId, seq: u64, emitted_at: OffsetDateTime) -> ProgressFrame {
    ProgressFrame::Progress {
        lease_id,
        seq,
        emitted_at,
        percent: None,
        message: Some(if seq == 0 {
            "remux started".to_owned()
        } else {
            "remux in progress".to_owned()
        }),
        payload: Some(serde_json::json!({"provider": PROVIDER})),
    }
}

fn progress_interval(progress_idle_deadline_ms: u32) -> Duration {
    let half_deadline_ms = u64::from(progress_idle_deadline_ms)
        .saturating_div(2)
        .max(1);
    Duration::from_millis(half_deadline_ms).min(MAX_PROGRESS_INTERVAL)
}

fn error_frame(lease_id: LeaseId, err: &MkvtoolnixWorkerError, seq: u64) -> ProgressFrame {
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

impl From<ObserveError> for MkvtoolnixWorkerError {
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

impl From<MkvtoolnixError> for MkvtoolnixWorkerError {
    fn from(value: MkvtoolnixError) -> Self {
        match value {
            MkvtoolnixError::ConfigInvalid(message) => config_invalid("mkvmerge", message),
            MkvtoolnixError::OutputFactsMismatch(message) => {
                malformed_worker_result("output_probe", message)
            }
            MkvtoolnixError::Crashed(message) => Self::WorkerCrash {
                payload: serde_json::json!({"stage": "mkvmerge", "message": message}),
                message,
            },
            MkvtoolnixError::Preflight(message)
            | MkvtoolnixError::MkvmergeFailed(message)
            | MkvtoolnixError::IdentifyFailed(message) => Self::ExternalSystemUnavailable {
                payload: serde_json::json!({"stage": "mkvmerge", "message": message}),
                message,
            },
        }
    }
}

fn config_invalid(stage: &str, message: String) -> MkvtoolnixWorkerError {
    MkvtoolnixWorkerError::ConfigInvalid {
        payload: serde_json::json!({"stage": stage, "message": message}),
        message,
    }
}

fn malformed_worker_result(stage: &str, message: String) -> MkvtoolnixWorkerError {
    MkvtoolnixWorkerError::MalformedWorkerResult {
        payload: serde_json::json!({"stage": stage, "message": message}),
        message,
    }
}

#[cfg(test)]
#[path = "handler_test.rs"]
mod tests;
