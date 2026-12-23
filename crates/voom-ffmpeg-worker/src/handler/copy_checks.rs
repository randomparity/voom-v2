use crate::ffmpeg::InputProbe;
use voom_core::{expected_output_pixel_format, pixel_format_conforms};
use voom_worker_protocol::{TranscodeVideoProfile, TranscodeVideoRequest};

use super::{TranscodeVideoError, malformed_worker_result};

/// Before emitting `-c:v copy`, confirm the source satisfies all constraints
/// the profile imposes. Fails loudly on any mismatch — never silently
/// re-encodes or copies a non-conforming stream.
pub(super) fn validate_copy_video_preconditions(
    request: &TranscodeVideoRequest,
    probe: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    let profile = &request.profile;
    if !profile.deinterlace.is_off() {
        return Err(malformed_worker_result(
            "copy_video",
            "copy_video cannot deinterlace; the video must be encoded".to_owned(),
        ));
    }
    validate_copy_codec(&request.output.video_codec, probe)?;
    validate_copy_dimensions(profile, probe)?;
    validate_copy_pixel_format(profile, probe)?;
    validate_copy_codec_profile(profile, probe)?;
    validate_copy_codec_level(profile, probe)?;
    Ok(())
}

fn validate_copy_codec(target_codec: &str, probe: &InputProbe) -> Result<(), TranscodeVideoError> {
    if codec_tokens_match(&probe.codec, target_codec) {
        return Ok(());
    }
    Err(malformed_worker_result(
        "copy_video",
        format!(
            "copy_video requested but source codec `{}` != target `{}`",
            probe.codec, target_codec
        ),
    ))
}

/// Compares two codec tokens for copy-precondition equality. Resolves known
/// aliases (e.g. `h265` -> `hevc`) via `canonical_video_codec` so an
/// `h265`-spelled probe matches an `hevc` target — mirroring control-plane
/// `decide_copy_video`. Falls back to a normalized literal compare only when
/// either side is an unrecognized codec.
pub(super) fn codec_tokens_match(source: &str, target: &str) -> bool {
    if let (Some(source_canonical), Some(target_canonical)) = (
        voom_worker_protocol::canonical_video_codec(source),
        voom_worker_protocol::canonical_video_codec(target),
    ) {
        return source_canonical == target_canonical;
    }
    voom_worker_protocol::normalize_codec_token(source)
        == voom_worker_protocol::normalize_codec_token(target)
}

fn validate_copy_dimensions(
    profile: &TranscodeVideoProfile,
    probe: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    if let Some(max_w) = profile.max_width
        && probe.width > max_w
    {
        return Err(malformed_worker_result(
            "copy_video",
            format!(
                "copy_video source width {} exceeds profile cap {}",
                probe.width, max_w
            ),
        ));
    }
    if let Some(max_h) = profile.max_height
        && probe.height > max_h
    {
        return Err(malformed_worker_result(
            "copy_video",
            format!(
                "copy_video source height {} exceeds profile cap {}",
                probe.height, max_h
            ),
        ));
    }
    Ok(())
}

/// An unknown (empty) probe value under a constraint is non-conforming — we
/// cannot prove the stream matches, so fail loudly.
/// `-c:v copy` runs no encoder, so a stream copy under a hardware profile is not a
/// hardware operation and must be allowed when the source already conforms. The source's
/// pixel format is a *file* format, so it is compared against the format a conforming
/// output file carries — not the profile's `pixel_format`, which for a hardware profile
/// names the surface the encoder would have consumed. Comparing the surface refused every
/// legitimate copy under a VAAPI profile.
fn validate_copy_pixel_format(
    profile: &TranscodeVideoProfile,
    probe: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    let required_pf = expected_output_pixel_format(profile).map_err(|error| {
        malformed_worker_result("copy_video", format!("copy_video precondition: {error}"))
    })?;
    let Some(required_pf) = required_pf else {
        return Ok(());
    };
    if probe.pixel_format.is_empty() {
        return Err(malformed_worker_result(
            "copy_video",
            format!(
                "copy_video requires pixel_format `{required_pf}` but source pixel_format is unknown"
            ),
        ));
    }
    if !pixel_format_conforms(required_pf, &probe.pixel_format) {
        return Err(malformed_worker_result(
            "copy_video",
            format!(
                "copy_video source pixel_format `{}` != required `{}`",
                probe.pixel_format, required_pf
            ),
        ));
    }
    Ok(())
}

/// An unknown (None) probe value under a constraint is non-conforming — fail
/// loudly rather than copy blind.
fn validate_copy_codec_profile(
    profile: &TranscodeVideoProfile,
    probe: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    let Some(required_cp) = &profile.codec_profile else {
        return Ok(());
    };
    let Some(source_cp) = &probe.codec_profile else {
        return Err(malformed_worker_result(
            "copy_video",
            format!(
                "copy_video requires codec_profile `{required_cp}` but source codec_profile is unknown"
            ),
        ));
    };
    if voom_worker_protocol::normalize_codec_token(source_cp)
        != voom_worker_protocol::normalize_codec_token(required_cp)
    {
        return Err(malformed_worker_result(
            "copy_video",
            format!("copy_video source codec_profile `{source_cp}` != required `{required_cp}`"),
        ));
    }
    Ok(())
}

/// An unknown (None) probe value under a constraint is non-conforming — fail
/// loudly rather than copy blind.
fn validate_copy_codec_level(
    profile: &TranscodeVideoProfile,
    probe: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    let Some(required_cl) = &profile.codec_level else {
        return Ok(());
    };
    let Some(source_cl) = &probe.codec_level else {
        return Err(malformed_worker_result(
            "copy_video",
            format!(
                "copy_video requires codec_level `{required_cl}` but source codec_level is unknown"
            ),
        ));
    };
    if !voom_core::codec_level_conforms(profile, source_cl) {
        return Err(malformed_worker_result(
            "copy_video",
            format!("copy_video source codec_level `{source_cl}` != required `{required_cl}`"),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "copy_checks_test.rs"]
mod tests;
