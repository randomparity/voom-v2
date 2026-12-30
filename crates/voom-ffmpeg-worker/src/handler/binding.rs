use crate::ffmpeg::{FfmpegConfig, InputProbe, VaapiDeviceBinding};
use voom_core::{DeinterlaceMode, nvidia_decoder_for_video_codec, video_pixel_format_depth};
use voom_worker_protocol::{TranscodeVideoRequest, VideoHardwareAssignment, vaapi_hardware_token};

use super::copy_checks::codec_tokens_match;
use super::{TranscodeVideoError, config_invalid};

/// Rejects a transcode request whose profile needs a video encoder or filter this ffmpeg
/// build does not advertise, before any ffmpeg process is launched. A
/// `copy_video` request emits `-c:v copy` and uses no encoder, so it is exempt.
pub(super) fn validate_encoder_available(
    request: &TranscodeVideoRequest,
    config: &FfmpegConfig,
) -> Result<(), TranscodeVideoError> {
    if request.copy_video {
        return Ok(());
    }
    let missing = config.missing_film_filters();
    if request.profile.deinterlace.is_film() && !missing.is_empty() {
        return Err(config_invalid(
            "transcode_video",
            format!(
                "this ffmpeg build has no `{}` filter, so it cannot rebuild film; use a worker \
                 with an FFmpeg build that has it",
                missing.join("`, `")
            ),
        ));
    }
    if request.profile.deinterlace == DeinterlaceMode::Auto && !config.has_deinterlace_filter() {
        return Err(config_invalid(
            "transcode_video",
            "this ffmpeg build has no `bwdif` filter, so it cannot deinterlace; use a worker \
             with an FFmpeg build that has it"
                .to_owned(),
        ));
    }
    if let Some(target) = request.profile.quality_target
        && !config.has_quality_metric(target.metric)
    {
        return Err(config_invalid(
            "transcode_video",
            format!(
                "this worker cannot measure `{}` for a quality target; use a worker with an \
                 FFmpeg build that can",
                target.metric.as_str()
            ),
        ));
    }
    let encoder = &request.profile.encoder;
    if config.has_video_encoder(encoder) {
        return Ok(());
    }
    Err(config_invalid(
        "transcode_video",
        format!("encoder `{encoder}` is not available in this ffmpeg build"),
    ))
}

pub(super) fn validate_audio_encoder_available(
    codec: &str,
    config: &FfmpegConfig,
) -> Result<(), TranscodeVideoError> {
    let encoder = crate::ffmpeg::audio_encoder(codec)?;
    if config.has_audio_encoder(encoder) {
        if crate::ffmpeg::pcm_precision(codec).is_some() && !config.has_pcm_wavex() {
            return Err(config_invalid(
                "pcm_muxer",
                "integer PCM requires the pcm_wavex Matroska capability; configure the paired project container launchers".to_owned(),
            ));
        }
        return Ok(());
    }
    Err(config_invalid(
        "audio_encoder",
        format!(
            "encoder `{encoder}` is not available in this ffmpeg build; \
                 use a worker with an FFmpeg build providing `{encoder}`"
        ),
    ))
}

/// Each encoder must run on the device the scheduler assigned it, and nowhere else.
/// Dispatch is on the encoder's declared backend rather than on its name so a new
/// hardware encoder cannot fall into a wildcard arm and be validated as software
/// work on an unbound worker — the silent software fallback issue #409 forbids.
pub(super) fn validate_video_hardware_binding(
    request: &TranscodeVideoRequest,
    config: &FfmpegConfig,
    source: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    let descriptor = voom_core::encoder_descriptor(&request.profile.encoder).ok_or_else(|| {
        config_invalid(
            "transcode_video",
            format!("unknown video encoder `{}`", request.profile.encoder),
        )
    })?;
    match descriptor.backend {
        voom_core::VideoEncoderBackend::Software => validate_software_binding(request, config),
        voom_core::VideoEncoderBackend::Nvidia => {
            validate_nvidia_binding(request, config, &source.codec)
        }
        voom_core::VideoEncoderBackend::Vaapi => validate_vaapi_binding(request, config, source),
        voom_core::VideoEncoderBackend::VideoToolbox => {
            validate_videotoolbox_binding(request, config, source)
        }
    }
}

/// Software video work belongs on an unbound worker: a device-bound one would
/// occupy the accelerator with an encode any worker could have run (ADR 0049 §5).
fn validate_software_binding(
    request: &TranscodeVideoRequest,
    config: &FfmpegConfig,
) -> Result<(), TranscodeVideoError> {
    let software_assignment = match &request.hardware_assignment {
        None | Some(VideoHardwareAssignment::Software(_)) => true,
        Some(
            VideoHardwareAssignment::Nvidia(_)
            | VideoHardwareAssignment::Vaapi(_)
            | VideoHardwareAssignment::VideoToolbox(_),
        ) => false,
    };
    if config.accelerator().is_none() && software_assignment {
        return Ok(());
    }
    Err(config_invalid(
        "transcode_video",
        "software video work requires an unbound software worker".to_owned(),
    ))
}

/// and a `vaapi`-decode profile must name a codec that actually decoded on it at
/// startup (ADR 0052 §2). Every failure here is terminal: there is no software
/// encoder to fall back to.
fn validate_vaapi_binding(
    request: &TranscodeVideoRequest,
    config: &FfmpegConfig,
    source: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    let Some(VideoHardwareAssignment::Vaapi(assignment)) = &request.hardware_assignment else {
        return Err(config_invalid(
            "transcode_video",
            "hevc_vaapi requires scheduler assignment; start a configured worker with: \
             voom worker run-local --kind ffmpeg --vaapi-device <pci-address>"
                .to_owned(),
        ));
    };
    let Some(binding) = config.vaapi() else {
        return Err(config_invalid(
            "transcode_video",
            "assigned VAAPI work reached an unbound worker".to_owned(),
        ));
    };
    let bound_address = &binding.descriptor.pci_address;
    if &assignment.pci_address != bound_address
        || assignment.hardware_token != vaapi_hardware_token(bound_address)
    {
        return Err(config_invalid(
            "transcode_video",
            format!(
                "VAAPI assignment {} ({}) does not match worker {} ({bound_address})",
                assignment.hardware_token,
                assignment.pci_address,
                vaapi_hardware_token(bound_address),
            ),
        ));
    }
    if !request.profile.decode.is_vaapi() {
        return Ok(());
    }
    validate_vaapi_decoder_probed(binding, &source.codec)?;
    validate_vaapi_bit_depth(request, &source.pixel_format)
}

/// VAAPI hardware decode is the one path that carries the *decoder's* surface
/// format straight into the encoder: `vaapi_filter_args` emits no `-vf` there, on
/// purpose, so that frames never leave the GPU. Nothing downstream can therefore
/// reconcile a source bit depth the profile disagrees with — `hevc_vaapi` reports
/// only `No usable encoding profile found`, which reaches the operator as an
/// opaque worker crash carrying an `FFmpeg` dump.
///
/// Software decode needs no such check: its `format=<surface>,hwupload` filter
/// converts the frame to the profile's surface before upload, so a depth change
/// there is the operator asking for exactly that.
fn validate_vaapi_bit_depth(
    request: &TranscodeVideoRequest,
    source_pixel_format: &str,
) -> Result<(), TranscodeVideoError> {
    let surface_format = request.profile.pixel_format.as_deref().unwrap_or("unset");
    let source_depth = video_pixel_format_depth(source_pixel_format);
    if source_depth.is_some() && source_depth == video_pixel_format_depth(surface_format) {
        return Ok(());
    }
    Err(config_invalid(
        "transcode_video",
        format!(
            "VAAPI decode source pixel format `{source_pixel_format}` is incompatible with \
             profile surface format `{surface_format}`; a hardware-decoded source reaches the \
             encoder at its own bit depth, so pair a 10-bit source with `p010`/`main10` and an \
             8-bit source with `nv12`/`main`, or set the profile to software decode to convert \
             the frame on upload"
        ),
    ))
}

/// Compares through `vaapi_video_decode_codec`, which is what the planner and the
/// scheduler compare through. An exact string test here accepted a narrower set
/// than they did: a source ffprobe spells `h265` — the alias the helper folds onto
/// `hevc` — passed both of them and was refused here, blocking work the device had
/// genuinely probed a decoder for.
fn validate_vaapi_decoder_probed(
    binding: &VaapiDeviceBinding,
    source_codec: &str,
) -> Result<(), TranscodeVideoError> {
    if let Some(canonical) = voom_core::vaapi_video_decode_codec(source_codec)
        && binding
            .descriptor
            .decoders
            .iter()
            .any(|decoder| decoder.eq_ignore_ascii_case(canonical))
    {
        return Ok(());
    }
    Err(config_invalid(
        "transcode_video",
        format!(
            "VAAPI device {} did not probe a decoder for source codec `{source_codec}`",
            binding.descriptor.pci_address
        ),
    ))
}

fn validate_nvidia_binding(
    request: &TranscodeVideoRequest,
    config: &FfmpegConfig,
    source_codec: &str,
) -> Result<(), TranscodeVideoError> {
    let Some(VideoHardwareAssignment::Nvidia(assignment)) = &request.hardware_assignment else {
        return Err(config_invalid(
            "transcode_video",
            "hevc_nvenc requires scheduler assignment; start a configured worker with: \
             voom worker run-local --kind ffmpeg --nvidia-device GPU-<uuid>"
                .to_owned(),
        ));
    };
    let Some(accelerator) = config.nvidia() else {
        return Err(config_invalid(
            "transcode_video",
            "assigned NVIDIA work reached an unbound worker".to_owned(),
        ));
    };
    if assignment.hardware_token != accelerator.hardware_token
        || assignment.device_uuid != accelerator.device_uuid
    {
        return Err(config_invalid(
            "transcode_video",
            format!(
                "NVIDIA assignment {} ({}) does not match worker {} ({})",
                assignment.hardware_token,
                assignment.device_uuid,
                accelerator.hardware_token,
                accelerator.device_uuid
            ),
        ));
    }
    if !request.profile.decode.is_nvidia() {
        return Ok(());
    }
    let Some(decoder) = nvidia_decoder_for_video_codec(source_codec) else {
        return Err(config_invalid(
            "transcode_video",
            format!("NVIDIA decode does not support source codec `{source_codec}`"),
        ));
    };
    if !accelerator.decoders.iter().any(|item| item == decoder) {
        return Err(config_invalid(
            "transcode_video",
            format!(
                "NVIDIA device {} did not probe decoder `{decoder}`",
                accelerator.device_uuid
            ),
        ));
    }
    Ok(())
}

fn validate_videotoolbox_binding(
    request: &TranscodeVideoRequest,
    config: &FfmpegConfig,
    source: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    let Some(VideoHardwareAssignment::VideoToolbox(assignment)) = &request.hardware_assignment
    else {
        return Err(config_invalid(
            "transcode_video",
            format!(
                "{} requires a VideoToolbox scheduler assignment",
                request.profile.encoder
            ),
        ));
    };
    let Some(accelerator) = config.videotoolbox() else {
        return Err(config_invalid(
            "transcode_video",
            "assigned VideoToolbox work reached an unbound worker".to_owned(),
        ));
    };
    if assignment.hardware_token != accelerator.hardware_token
        || assignment.resource_id != accelerator.resource_id
    {
        return Err(config_invalid(
            "transcode_video",
            "VideoToolbox assignment does not match the bound host resource".to_owned(),
        ));
    }
    if !accelerator
        .encoders
        .iter()
        .any(|encoder| encoder == &request.profile.encoder)
    {
        return Err(config_invalid(
            "transcode_video",
            format!(
                "VideoToolbox host did not prove encoder `{}`",
                request.profile.encoder
            ),
        ));
    }
    if !request.profile.decode.is_video_toolbox() {
        return Ok(());
    }
    let decoder_matches = accelerator.decoders.iter().any(|decoder| {
        codec_tokens_match(&decoder.codec, &source.codec)
            && decoder
                .pixel_formats
                .iter()
                .any(|pixel_format| pixel_format == &source.pixel_format)
    });
    if !decoder_matches {
        return Err(config_invalid(
            "transcode_video",
            format!(
                "VideoToolbox host did not prove decoder `{}/{}`",
                source.codec, source.pixel_format
            ),
        ));
    }
    validate_videotoolbox_bit_depth(request, &source.pixel_format)
}

fn validate_videotoolbox_bit_depth(
    request: &TranscodeVideoRequest,
    source_pixel_format: &str,
) -> Result<(), TranscodeVideoError> {
    let source_depth = video_pixel_format_depth(source_pixel_format);
    let output_depth = request
        .profile
        .pixel_format
        .as_deref()
        .and_then(video_pixel_format_depth);
    if source_depth.is_some() && source_depth == output_depth {
        return Ok(());
    }
    Err(config_invalid(
        "transcode_video",
        format!(
            "VideoToolbox decode source pixel format `{source_pixel_format}` is incompatible \
             with output pixel format `{}`",
            request.profile.pixel_format.as_deref().unwrap_or("unknown")
        ),
    ))
}

#[cfg(test)]
#[path = "binding_test.rs"]
mod tests;
