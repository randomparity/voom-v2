pub mod profile;

pub use profile::{cpu_cost, inline_profile_id};

use std::fmt::Write as _;

use serde_json::json;
use voom_core::video_pixel_format_depth;
use voom_policy::MediaSnapshotInput;
use voom_policy::compiled::CompiledTranscodeVideoOperation;

use crate::{
    KeptOriginalVideo, NodeStatus, PlanOperationKind, PlanningContext, PlanningDiagnostic,
    PlanningDiagnosticCode, ProvenNvenc, ResourceEstimates, TargetRef,
};

use super::remux::is_cover_art;
use super::{OperationPlan, PlanGenerationError, serialization_error, video_stream_count};

#[derive(Debug, Clone, PartialEq, Eq)]
enum TranscodeVideoShape {
    Compliant,
    /// The file keeps its video; the reason says why.
    Skipped(String),
    /// Carries the profile with the output format decided for this file.
    NeedsTranscode(Box<voom_core::TranscodeVideoProfile>),
    InsufficientFacts(String),
    UnsupportedShape(String),
}

pub(super) fn plan(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    operation: &CompiledTranscodeVideoOperation,
    resolved: &voom_core::TranscodeVideoProfile,
    context: &PlanningContext,
) -> Result<OperationPlan, PlanGenerationError> {
    let container = operation.container.as_str();
    let gpu_first = operation.is_gpu_first();
    let target_codec = &resolved.target_codec;
    let mut payload = transcode_video_payload(resolved, container, snapshot)
        .map_err(|error| serialization_error(&error))?;
    let observed_state = transcode_video_observed_state(snapshot);
    let mut notes = Vec::new();
    let mut shape = transcode_video_shape(snapshot, resolved, container);
    if matches!(shape, TranscodeVideoShape::NeedsTranscode(_))
        && let Some(reason) = kept_before(snapshot, resolved, operation, &context.kept_originals)
            .map_err(|error| serialization_error(&error))?
    {
        shape = TranscodeVideoShape::Skipped(reason);
    }
    let (status, status_reason, capability, diagnostic) = match shape {
        TranscodeVideoShape::Compliant => (
            NodeStatus::NoOp,
            format!("video is already {target_codec} in {container}"),
            None,
            None,
        ),
        TranscodeVideoShape::Skipped(message) => (NodeStatus::NoOp, message, None, None),
        TranscodeVideoShape::NeedsTranscode(output_profile) => {
            let mut reason = format!("video will be transcoded to {target_codec} in {container}");
            let output_profile = if gpu_first {
                match nvenc_profile(snapshot, resolved, container, &context.nvenc) {
                    Ok(on_gpu) => {
                        reason.push_str(" with hevc_nvenc on a GPU of this file's node");
                        on_gpu
                    }
                    Err(why) => {
                        let _ = write!(reason, " with libx265, because {why}");
                        *output_profile
                    }
                }
            } else {
                *output_profile
            };
            payload = transcode_video_payload(&output_profile, container, snapshot)
                .map_err(|error| serialization_error(&error))?;
            notes = transcode_video_notes(&output_profile, snapshot);
            (
                NodeStatus::Planned,
                reason,
                Some("transcode_video".to_owned()),
                None,
            )
        }
        TranscodeVideoShape::InsufficientFacts(message) => (
            NodeStatus::Blocked,
            message,
            None,
            Some(PlanningDiagnosticCode::InsufficientSnapshotFacts),
        ),
        TranscodeVideoShape::UnsupportedShape(message) => (
            NodeStatus::Blocked,
            message,
            None,
            Some(PlanningDiagnosticCode::UnsupportedMediaShape),
        ),
    };

    let plan = OperationPlan::new(
        PlanOperationKind::TranscodeVideo,
        payload,
        observed_state,
        status,
        status_reason,
        capability,
    )
    .with_resource_estimates(ResourceEstimates { notes });
    Ok(with_optional_diagnostic(
        plan, diagnostic, phase_name, snapshot,
    ))
}

/// The settings that a kept original is remembered for: those the policy states, not what was
/// decided for one file. The profile's name does not count.
///
/// # Errors
///
/// Returns an error when the profile cannot be written as JSON.
pub fn kept_video_settings(
    resolved: &voom_core::TranscodeVideoProfile,
    operation: &CompiledTranscodeVideoOperation,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut profile = serde_json::to_value(resolved)?;
    if let Some(fields) = profile.as_object_mut() {
        fields.remove("name");
    }
    let mut settings = json!({"container": operation.container, "profile": profile});
    if operation.is_gpu_first() {
        settings["gpu_first"] = json!(true);
    }
    Ok(settings)
}

/// The profile for this file with `hevc_nvenc` in place of the encoder that the policy names, or
/// the reason why no GPU of the file's node can take it.
fn nvenc_profile(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
    container: &str,
    proven: &[ProvenNvenc],
) -> Result<voom_core::TranscodeVideoProfile, &'static str> {
    const CANNOT_ENCODE: &str = "the format is unknown or not one that hevc_nvenc can encode";
    let mut wanted = resolved.clone();
    "hevc_nvenc".clone_into(&mut wanted.encoder);
    wanted.preset = Some("p5".to_owned());
    let codec = snapshot.video_codec.as_deref().ok_or(CANNOT_ENCODE)?;
    let profile =
        transcode_profile(snapshot, &wanted, codec, container).map_err(|_| CANNOT_ENCODE)?;
    check_nvenc_size(snapshot, &profile)?;
    let metric = profile.quality_target.map(|target| target.metric);
    let pixel_format = profile.pixel_format.as_deref().ok_or(CANNOT_ENCODE)?;
    let ten_bit = video_pixel_format_depth(pixel_format) == Some(10);
    proven
        .iter()
        .any(|gpu| {
            snapshot.target
                == TargetRef::FileVersion {
                    id: gpu.file_version_id,
                }
                && Some(gpu.metric) == metric
                && gpu.ten_bit == ten_bit
        })
        .then_some(profile)
        .ok_or("no GPU of this file's node has proven hevc_nvenc for it")
}

/// Measured with an RTX A6000 and a Quadro RTX 4000: HEVC from 130x34 to 8192x8192.
fn check_nvenc_size(
    snapshot: &MediaSnapshotInput,
    profile: &voom_core::TranscodeVideoProfile,
) -> Result<(), &'static str> {
    let source = snapshot
        .width
        .zip(snapshot.height)
        .ok_or("the picture size is unknown")?;
    let (width, height) =
        voom_core::capped_video_size(source, profile.max_width, profile.max_height);
    if (130..=8192).contains(&width) && (34..=8192).contains(&height) {
        Ok(())
    } else {
        Err("hevc_nvenc cannot encode this picture size")
    }
}

fn kept_before(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
    operation: &CompiledTranscodeVideoOperation,
    kept_originals: &[KeptOriginalVideo],
) -> Result<Option<String>, serde_json::Error> {
    if kept_originals.is_empty() {
        return Ok(None);
    }
    let settings = kept_video_settings(resolved, operation)?;
    Ok(kept_originals
        .iter()
        .find(|kept| {
            snapshot.target
                == TargetRef::FileVersion {
                    id: kept.file_version_id,
                }
                && kept.settings.as_ref() == Some(&settings)
        })
        .map(|kept| kept.reason.clone()))
}

pub(super) fn missing_resolution_diagnostic(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
) -> PlanningDiagnostic {
    let message = "transcode_video profile was not resolved before planning";
    PlanningDiagnostic::error(PlanningDiagnosticCode::InvalidPlanningRequest, message)
        .with_phase(phase_name)
        .with_operation_kind(PlanOperationKind::TranscodeVideo.as_str())
        .with_target(snapshot.target.clone())
}

fn with_optional_diagnostic(
    plan: OperationPlan,
    code: Option<PlanningDiagnosticCode>,
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
) -> OperationPlan {
    let Some(code) = code else {
        return plan;
    };
    let message = plan.status_reason.clone();
    plan.with_diagnostic(
        PlanningDiagnostic::error(code, &message)
            .with_phase(phase_name)
            .with_operation_kind(PlanOperationKind::TranscodeVideo.as_str())
            .with_target(snapshot.target.clone()),
    )
}

fn transcode_video_shape(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
    target_container: &str,
) -> TranscodeVideoShape {
    let Some(video_stream_count) = video_stream_count(snapshot) else {
        return TranscodeVideoShape::InsufficientFacts(
            "snapshot video stream count is unknown".to_owned(),
        );
    };
    if video_stream_count != 1 {
        return TranscodeVideoShape::UnsupportedShape(
            "transcode_video requires exactly one video stream".to_owned(),
        );
    }

    let Some(container) = snapshot.container.as_deref() else {
        return TranscodeVideoShape::InsufficientFacts("snapshot container is unknown".to_owned());
    };
    let Some(video_codec) = snapshot.video_codec.as_deref() else {
        return TranscodeVideoShape::InsufficientFacts(
            "snapshot video codec is unknown".to_owned(),
        );
    };
    let needs_change =
        transcode_video_needs_change(snapshot, resolved, container, video_codec, target_container);
    if needs_change != Ok(false)
        && let Some(shape) = hdr_shape(snapshot)
    {
        return shape;
    }
    let output_profile = match needs_change {
        Ok(true) => match transcode_profile(snapshot, resolved, video_codec, target_container) {
            Ok(profile) => Some(profile),
            Err(shape) => return shape,
        },
        Ok(false) => None,
        Err(shape) => return shape,
    };

    if target_container.eq_ignore_ascii_case(voom_core::TRANSCODE_VIDEO_CONTAINER_MP4)
        && let Some(shape) = mp4_gate_shape(snapshot)
    {
        return shape;
    }

    output_profile.map_or(TranscodeVideoShape::Compliant, |profile| {
        TranscodeVideoShape::NeedsTranscode(Box::new(profile))
    })
}

/// HDR files keep their video until HDR quality can be measured (ADR 0165). A file scanned before
/// the HDR fact existed is never assumed to be SDR unless it is 8-bit.
fn hdr_shape(snapshot: &MediaSnapshotInput) -> Option<TranscodeVideoShape> {
    match super::video_facts::hdr(snapshot) {
        Some("none") => None,
        Some(_) => Some(TranscodeVideoShape::Skipped(
            "HDR video is not converted yet".to_owned(),
        )),
        None => {
            let pixel_format = video_stream_field(snapshot, "pixel_format")?;
            (voom_core::pixel_format_bit_depth(pixel_format) != Some(8)).then(|| {
                TranscodeVideoShape::InsufficientFacts(format!(
                    "snapshot does not say whether this `{pixel_format}` video is HDR; rescan \
                     this file"
                ))
            })
        }
    }
}

/// The profile to encode this file with, or the per-file fact that rules the encode out.
fn transcode_profile(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
    video_codec: &str,
    target_container: &str,
) -> Result<voom_core::TranscodeVideoProfile, TranscodeVideoShape> {
    if let Some(shape) = cover_art_shape(snapshot, target_container)
        .or_else(|| unsupported_hardware_decode_shape(resolved, video_codec))
    {
        return Err(shape);
    }
    let mut profile = match video_stream_field(snapshot, "pixel_format") {
        Some(source) => voom_core::resolve_output_pixel_format(resolved, source)
            .map_err(TranscodeVideoShape::UnsupportedShape)?,
        None if resolved.pixel_format.is_some() || encoder_is_software(resolved) => {
            resolved.clone()
        }
        None => {
            return Err(TranscodeVideoShape::InsufficientFacts(
                "snapshot video pixel_format is unknown".to_owned(),
            ));
        }
    };
    if profile.tuning.keyframe_seconds.is_some()
        && super::video_facts::frame_rate(snapshot).is_none()
    {
        return Err(TranscodeVideoShape::InsufficientFacts(
            "keyframe_seconds needs the frame rate, which the snapshot does not have".to_owned(),
        ));
    }
    let deinterlaces = if resolved.deinterlace.is_film() {
        may_be_film(snapshot)?
    } else {
        needs_deinterlacing(snapshot, resolved)?
    };
    if deinterlaces {
        if let Some(shape) = deinterlace_shape(snapshot, resolved.deinterlace) {
            return Err(shape);
        }
    } else {
        profile.deinterlace = voom_core::DeinterlaceMode::Off;
    }
    let decode_shape = if profile.decode.is_video_toolbox() {
        videotoolbox_decode_shape(snapshot, &profile)
    } else if profile.decode.is_vaapi() {
        vaapi_decode_shape(snapshot, &profile)
    } else {
        None
    };
    match decode_shape.or_else(|| vaapi_dimension_shape(snapshot, &profile)) {
        Some(shape) => Err(shape),
        None => Ok(profile),
    }
}

/// Whether the worker has to look for the pictures of a film (ADR 0191). The mark of a file is often
/// wrong, so every video with the frame rate of such film is looked at.
fn may_be_film(snapshot: &MediaSnapshotInput) -> Result<bool, TranscodeVideoShape> {
    let unknown = |what: &str| {
        TranscodeVideoShape::InsufficientFacts(format!(
            "snapshot does not say {what}; rescan this file"
        ))
    };
    let rate = super::video_facts::frame_rate(snapshot)
        .ok_or_else(|| unknown("how many frames per second this video has"))?;
    if rate.is_ntsc_video() {
        return Ok(true);
    }
    match super::video_facts::interlaced(snapshot) {
        None => Err(unknown("whether this video is interlaced")),
        Some(false) => Ok(false),
        Some(true) => Err(TranscodeVideoShape::Skipped(format!(
            "`deinterlace: film` needs 30000/1001 frames per second, and this interlaced video has \
             {rate}"
        ))),
    }
}

/// Whether the profile asks to deinterlace and this file is marked interlaced (ADR 0169).
fn needs_deinterlacing(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
) -> Result<bool, TranscodeVideoShape> {
    if resolved.deinterlace.is_off() {
        return Ok(false);
    }
    super::video_facts::interlaced(snapshot).ok_or_else(|| {
        TranscodeVideoShape::InsufficientFacts(
            "snapshot does not say whether this video is interlaced; rescan this file".to_owned(),
        )
    })
}

/// The result is only checked for 4:2:0 so far, so any other layout is refused (ADR 0169). The
/// filter that finds the fields of a film knows only 8 bits.
fn deinterlace_shape(
    snapshot: &MediaSnapshotInput,
    mode: voom_core::DeinterlaceMode,
) -> Option<TranscodeVideoShape> {
    let Some(pixel_format) = video_stream_field(snapshot, "pixel_format") else {
        return Some(TranscodeVideoShape::InsufficientFacts(
            "snapshot video pixel_format is unknown".to_owned(),
        ));
    };
    let is_420 = ["yuv420p", "yuvj420p", "nv12", "p010"]
        .iter()
        .any(|prefix| pixel_format.starts_with(prefix));
    let is_8_bit = voom_core::pixel_format_bit_depth(pixel_format) == Some(8);
    if mode.is_film() && !(is_420 && is_8_bit) {
        return Some(TranscodeVideoShape::UnsupportedShape(format!(
            "`deinterlace: film` cannot use `{pixel_format}` video; only 8-bit 4:2:0 video"
        )));
    }
    (!is_420).then(|| {
        TranscodeVideoShape::UnsupportedShape(format!(
            "interlaced `{pixel_format}` video cannot be deinterlaced yet; only 4:2:0 video can"
        ))
    })
}

/// A hardware-decode backend that cannot decode this source codec at all is a
/// per-file fact, so it blocks the file at planning with an actionable reason rather
/// than producing a ticket no device can ever satisfy (ADR 0049 §5). Whether the
/// *bound device* probed a decoder for a codec the backend does support stays a
/// scheduling concern.
fn unsupported_hardware_decode_shape(
    resolved: &voom_core::TranscodeVideoProfile,
    video_codec: &str,
) -> Option<TranscodeVideoShape> {
    if resolved.decode.is_nvidia()
        && voom_core::nvidia_decoder_for_video_codec(video_codec).is_none()
    {
        return Some(TranscodeVideoShape::UnsupportedShape(format!(
            "NVIDIA decode does not support source video codec `{video_codec}`"
        )));
    }
    if resolved.decode.is_vaapi() && voom_core::vaapi_video_decode_codec(video_codec).is_none() {
        return Some(TranscodeVideoShape::UnsupportedShape(format!(
            "VAAPI decode does not support source video codec `{video_codec}`"
        )));
    }
    None
}

fn videotoolbox_decode_shape(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
) -> Option<TranscodeVideoShape> {
    let Some(source_pixel_format) = video_stream_field(snapshot, "pixel_format") else {
        return Some(TranscodeVideoShape::InsufficientFacts(
            "snapshot video pixel_format is unknown".to_owned(),
        ));
    };
    let Some(source_depth) = video_pixel_format_depth(source_pixel_format) else {
        return Some(TranscodeVideoShape::UnsupportedShape(format!(
            "VideoToolbox decode does not support source pixel format `{source_pixel_format}`"
        )));
    };
    let output_pixel_format = resolved.pixel_format.as_deref().unwrap_or("unknown");
    if video_pixel_format_depth(output_pixel_format) == Some(source_depth) {
        return None;
    }
    Some(TranscodeVideoShape::UnsupportedShape(format!(
        "VideoToolbox decode source pixel format `{source_pixel_format}` is incompatible with \
         output pixel format `{output_pixel_format}`"
    )))
}

/// The VAAPI counterpart of [`videotoolbox_decode_shape`], and blocking here is the
/// whole point: a hardware-decoded VAAPI source reaches the encoder at the depth the
/// decoder chose, because the command carries no filter to convert it. The worker
/// refuses the pairing, so without this gate the planner would keep producing tickets
/// that can only fail — a per-file fact turned into a dispatch loop (ADR 0049 §5).
fn vaapi_decode_shape(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
) -> Option<TranscodeVideoShape> {
    let Some(source_pixel_format) = video_stream_field(snapshot, "pixel_format") else {
        return Some(TranscodeVideoShape::InsufficientFacts(
            "snapshot video pixel_format is unknown".to_owned(),
        ));
    };
    let Some(source_depth) = video_pixel_format_depth(source_pixel_format) else {
        return Some(TranscodeVideoShape::UnsupportedShape(format!(
            "VAAPI decode does not support source pixel format `{source_pixel_format}`"
        )));
    };
    let surface_format = resolved.pixel_format.as_deref().unwrap_or("unknown");
    if video_pixel_format_depth(surface_format) == Some(source_depth) {
        return None;
    }
    Some(TranscodeVideoShape::UnsupportedShape(format!(
        "VAAPI decode source pixel format `{source_pixel_format}` is incompatible with profile \
         surface format `{surface_format}`"
    )))
}

/// `hevc_vaapi` has no verified scale filter in this slice, so a VAAPI profile
/// carrying a dimension cap fails at the worker on every source that exceeds it.
/// Both are ordinary policy fields, so the pairing is easy to author by accident —
/// and without this gate the planner would emit a ticket per attempt for a file no
/// device can ever satisfy, the same per-file-fact rule `vaapi_decode_shape` and
/// `unsupported_hardware_decode_shape` already apply (ADR 0049 §5).
///
/// This keys on the *encoder* backend rather than the decode mode: the refusal is
/// the encoder's missing filter, so it holds for a software-decoded source too.
fn vaapi_dimension_shape(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
) -> Option<TranscodeVideoShape> {
    if !encoder_is_vaapi(resolved) {
        return None;
    }
    let (Some(source_width), Some(source_height)) = (snapshot.width, snapshot.height) else {
        return None;
    };
    let capped_width = resolved.max_width.unwrap_or(source_width);
    let capped_height = resolved.max_height.unwrap_or(source_height);
    if source_width <= capped_width && source_height <= capped_height {
        return None;
    }
    Some(TranscodeVideoShape::UnsupportedShape(format!(
        "profile `{}` caps output at {capped_width}x{capped_height} but the source is \
         {source_width}x{source_height}, and `hevc_vaapi` has no verified scale filter in this \
         slice",
        resolved.name
    )))
}

fn encoder_is_vaapi(resolved: &voom_core::TranscodeVideoProfile) -> bool {
    voom_core::encoder_descriptor(&resolved.encoder)
        .is_some_and(|descriptor| descriptor.backend == voom_core::VideoEncoderBackend::Vaapi)
}

fn encoder_is_software(resolved: &voom_core::TranscodeVideoProfile) -> bool {
    voom_core::encoder_descriptor(&resolved.encoder)
        .is_some_and(|descriptor| descriptor.backend == voom_core::VideoEncoderBackend::Software)
}

fn transcode_video_needs_change(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
    container: &str,
    video_codec: &str,
    target_container: &str,
) -> Result<bool, TranscodeVideoShape> {
    let mut needs_change = false;

    let codec_matches = voom_core::canonical_video_codec(video_codec)
        .is_some_and(|canonical| canonical.eq_ignore_ascii_case(&resolved.target_codec));
    if !codec_matches {
        needs_change = true;
    }
    if !container.eq_ignore_ascii_case(target_container) {
        needs_change = true;
    }

    needs_change |= dimensions_need_change(snapshot, resolved)?;
    needs_change |= pixel_format_needs_change(snapshot, resolved)?;
    needs_change |= codec_profile_needs_change(snapshot, resolved)?;
    needs_change |= codec_level_needs_change(snapshot, resolved)?;
    needs_change |= needs_deinterlacing(snapshot, resolved)?;

    Ok(needs_change)
}

fn dimensions_need_change(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
) -> Result<bool, TranscodeVideoShape> {
    let mut needs_change = false;
    if let Some(cap_w) = resolved.max_width {
        let Some(width) = snapshot.width else {
            return Err(TranscodeVideoShape::InsufficientFacts(
                "snapshot video width is unknown".to_owned(),
            ));
        };
        needs_change |= width > cap_w;
    }
    if let Some(cap_h) = resolved.max_height {
        let Some(height) = snapshot.height else {
            return Err(TranscodeVideoShape::InsufficientFacts(
                "snapshot video height is unknown".to_owned(),
            ));
        };
        needs_change |= height > cap_h;
    }
    Ok(needs_change)
}

/// Compares the snapshot's pixel format against the format a conforming output *file*
/// carries, not against the profile's `pixel_format`. For a hardware profile those
/// differ: `pixel_format` names the surface the encoder consumes, which no file records,
/// so comparing it directly would mark a conforming output non-compliant and re-plan the
/// same transcode on every run — a plan that never converges.
fn pixel_format_needs_change(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
) -> Result<bool, TranscodeVideoShape> {
    let target = voom_core::expected_output_pixel_format(resolved)
        .map_err(TranscodeVideoShape::UnsupportedShape)?;
    let Some(target) = target else {
        return Ok(false);
    };
    let Some(observed) = video_stream_field(snapshot, "pixel_format") else {
        return Err(TranscodeVideoShape::InsufficientFacts(
            "snapshot video pixel_format is unknown".to_owned(),
        ));
    };
    Ok(!voom_core::pixel_format_conforms(target, observed))
}

fn codec_profile_needs_change(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
) -> Result<bool, TranscodeVideoShape> {
    let Some(target) = resolved.codec_profile.as_deref() else {
        return Ok(false);
    };
    let Some(observed) = video_stream_field(snapshot, "profile") else {
        return Err(TranscodeVideoShape::InsufficientFacts(
            "snapshot video codec profile is unknown".to_owned(),
        ));
    };
    Ok(voom_core::normalize_codec_token(observed) != voom_core::normalize_codec_token(target))
}

fn codec_level_needs_change(
    snapshot: &MediaSnapshotInput,
    resolved: &voom_core::TranscodeVideoProfile,
) -> Result<bool, TranscodeVideoShape> {
    if resolved.codec_level.is_none() {
        return Ok(false);
    }
    let Some(observed) = video_stream_field(snapshot, "level") else {
        return Err(TranscodeVideoShape::InsufficientFacts(
            "snapshot video codec level is unknown".to_owned(),
        ));
    };
    Ok(!voom_core::codec_level_conforms(resolved, observed))
}

fn cover_art_shape(snapshot: &MediaSnapshotInput, container: &str) -> Option<TranscodeVideoShape> {
    let streams = snapshot.stream_summary.get("streams")?.as_array()?;
    for stream in streams.iter().filter(|stream| is_cover_art(stream)) {
        let Some(codec) = stream.get("codec_name").and_then(serde_json::Value::as_str) else {
            return Some(TranscodeVideoShape::InsufficientFacts(
                "cover art codec is unknown".to_owned(),
            ));
        };
        let supported = match container {
            "mkv" => matches!(codec, "mjpeg" | "png" | "gif" | "tiff"),
            "mp4" => matches!(codec, "mjpeg" | "png"),
            _ => false,
        };
        if !supported {
            return Some(TranscodeVideoShape::UnsupportedShape(format!(
                "{container} target cannot preserve cover art codec `{codec}`"
            )));
        }
    }
    None
}

fn mp4_gate_shape(snapshot: &MediaSnapshotInput) -> Option<TranscodeVideoShape> {
    let Some(streams) = snapshot
        .stream_summary
        .get("streams")
        .and_then(serde_json::Value::as_array)
    else {
        return Some(TranscodeVideoShape::InsufficientFacts(
            "mp4 target requires fully enumerated streams".to_owned(),
        ));
    };
    let mut offenders = Vec::new();
    for stream in streams {
        let Some(object) = stream.as_object() else {
            return Some(TranscodeVideoShape::InsufficientFacts(
                "mp4 target requires fully enumerated streams".to_owned(),
            ));
        };
        let kind = object.get("kind").and_then(serde_json::Value::as_str);
        if kind == Some("video") {
            continue;
        }
        let codec_name = object.get("codec_name").and_then(serde_json::Value::as_str);
        let (Some(kind), Some(codec_name)) = (kind, codec_name) else {
            return Some(TranscodeVideoShape::InsufficientFacts(
                "mp4 target requires fully enumerated streams".to_owned(),
            ));
        };
        if !mp4_muxable(kind, codec_name) {
            offenders.push(format!("{kind}:{codec_name}"));
        }
    }
    if offenders.is_empty() {
        None
    } else {
        Some(TranscodeVideoShape::UnsupportedShape(format!(
            "mp4 target cannot mux stream(s) {}",
            offenders.join(", ")
        )))
    }
}

fn mp4_muxable(kind: &str, codec_name: &str) -> bool {
    match kind {
        "audio" => matches!(codec_name, "aac" | "ac3" | "eac3" | "opus"),
        _ => false,
    }
}

/// Returns a field from the first primary video stream (excluding cover art) in the snapshot's
/// `stream_summary.streams` array.
#[must_use]
pub fn video_stream_field<'a>(snapshot: &'a MediaSnapshotInput, key: &str) -> Option<&'a str> {
    super::video_facts::primary_video_stream(snapshot)?
        .get(key)
        .and_then(serde_json::Value::as_str)
}

fn transcode_video_payload(
    resolved: &voom_core::TranscodeVideoProfile,
    container: &str,
    snapshot: &MediaSnapshotInput,
) -> Result<serde_json::Value, serde_json::Error> {
    let source_video_pixel_format = video_stream_field(snapshot, "pixel_format");
    let mut payload = json!({
        "type": "transcode_video",
        "target_codec": resolved.target_codec,
        "container": container,
        "profile": resolved.name,
        "resolved_profile": serde_json::to_value(resolved)?,
        "source_video_codec": snapshot.video_codec,
    });
    if let Some(source_video_pixel_format) = source_video_pixel_format {
        payload["source_video_pixel_format"] = json!(source_video_pixel_format);
    }
    Ok(payload)
}

fn transcode_video_notes(
    resolved: &voom_core::TranscodeVideoProfile,
    snapshot: &MediaSnapshotInput,
) -> Vec<String> {
    let mut notes = vec![format!("encoder={}", resolved.encoder)];
    // An encoder with no speed knob contributes no speed note and no speed-derived
    // cpu-cost note rather than a placeholder.
    if let Some(preset) = &resolved.preset {
        notes.push(format!("speed={preset}"));
        notes.push(format!(
            "cpu_cost={}",
            profile::cpu_cost(&resolved.encoder, preset)
        ));
    }
    notes.extend(quality_note(resolved));
    if let Some(target) = &resolved.quality_target {
        notes.extend(target.parts());
    }
    match resolved.deinterlace {
        voom_core::DeinterlaceMode::Off => {}
        voom_core::DeinterlaceMode::Auto => notes.push("deinterlace=bwdif".to_owned()),
        voom_core::DeinterlaceMode::Film => notes.push("deinterlace=film".to_owned()),
    }
    notes.extend(resolved.tuning.parts());
    notes.extend(resolved.encoder_options.parts());
    // Never on a VAAPI profile: that combination is blocked at planning, so a
    // `downscale=` note there would describe work no device will perform.
    if !encoder_is_vaapi(resolved)
        && let (Some(src_w), Some(src_h)) = (snapshot.width, snapshot.height)
    {
        let cap_w = resolved.max_width.unwrap_or(src_w);
        let cap_h = resolved.max_height.unwrap_or(src_h);
        if src_w > cap_w || src_h > cap_h {
            notes.push(format!("downscale={src_w}x{src_h}->{cap_w}x{cap_h}"));
        }
    }
    notes
}

/// The quality note names whichever parameter the profile actually carries.
///
/// Exactly one is legal per encoder — the one its `QualityDomain` names — so the
/// note is driven off the descriptor's domain rather than off a tuple of the
/// fields. A tuple match is only exhaustive over the fields that existed when it
/// was written: the `(crf, cq, qp)` version silently reported *no* quality
/// parameter for every bitrate-domain profile once that domain was added, which is
/// exactly the drift the old comment claimed the match prevented. Adding a
/// `QualityDomain` variant now fails to compile until it decides what it prints.
///
/// An absent value yields no note rather than a zero standing in for it: notes are
/// operator-facing plan and compliance-report output, and `cq=0` on a qp-domain
/// profile was a false statement about the profile naming a knob `hevc_vaapi` has
/// no flag for.
fn quality_note(resolved: &voom_core::TranscodeVideoProfile) -> Option<String> {
    let descriptor = voom_core::encoder_descriptor(&resolved.encoder)?;
    match descriptor.quality_domain {
        voom_core::QualityDomain::Crf { .. } => resolved.crf.map(|crf| format!("crf={crf}")),
        voom_core::QualityDomain::Cq { .. } => resolved.cq.map(|cq| format!("cq={cq}")),
        voom_core::QualityDomain::Qp { .. } => resolved.qp.map(|qp| format!("qp={qp}")),
        voom_core::QualityDomain::BitrateKbps { .. } => resolved
            .bitrate_kbps
            .map(|bitrate_kbps| format!("bitrate_kbps={bitrate_kbps}")),
    }
}

fn transcode_video_observed_state(snapshot: &MediaSnapshotInput) -> Option<serde_json::Value> {
    let mut observed = serde_json::Map::new();
    if let Some(container) = &snapshot.container {
        observed.insert("container".to_owned(), json!(container));
    }
    if let Some(video_codec) = &snapshot.video_codec {
        observed.insert("video_codec".to_owned(), json!(video_codec));
    }
    if let Some(video_stream_count) = video_stream_count(snapshot) {
        observed.insert("video_stream_count".to_owned(), json!(video_stream_count));
    }
    if observed.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(observed))
    }
}
