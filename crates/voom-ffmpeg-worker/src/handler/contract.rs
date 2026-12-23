use std::path::{Path, PathBuf};
use voom_worker_protocol::{
    ExtractAudioRequest, TranscodeAudioRequest, TranscodeVideoRequest,
    validate_extract_audio_request,
};

use super::{ExtractAudioError, TranscodeAudioError, TranscodeVideoError, config_invalid};

pub(super) fn validate_request_contract(
    request: &TranscodeVideoRequest,
) -> Result<(), TranscodeVideoError> {
    if !voom_worker_protocol::is_supported_transcode_video_container(&request.output.container) {
        return Err(config_invalid(
            "request",
            format!(
                "transcode_video output container `{}` is not supported (mkv or mp4)",
                request.output.container
            ),
        ));
    }
    if !voom_worker_protocol::is_supported_transcode_video_codec(&request.output.video_codec) {
        return Err(config_invalid(
            "request",
            format!(
                "transcode_video output codec `{}` is not supported (hevc or av1)",
                request.output.video_codec
            ),
        ));
    }
    if let Err(reason) = voom_worker_protocol::validate_profile_against_descriptor(&request.profile)
    {
        return Err(config_invalid(
            "request",
            format!(
                "transcode_video profile `{}` failed encoder descriptor validation: {reason}",
                request.profile.name,
            ),
        ));
    }
    Ok(())
}

pub(super) fn validate_transcode_audio_contract(
    request: &TranscodeAudioRequest,
) -> Result<(), TranscodeAudioError> {
    if let Some(bits) = crate::ffmpeg::pcm_precision(&request.audio.target_codec)
        && request
            .audio
            .lossless
            .as_ref()
            .and_then(|settings| settings.bits_per_sample)
            .is_some_and(|requested| requested != bits)
    {
        return Err(config_invalid(
            "request",
            "PCM precision settings must match the canonical target codec".to_owned(),
        ));
    }
    if request.audio.lossless.is_some()
        && !matches!(
            request.audio.target_codec.as_str(),
            "flac" | "alac" | "pcm_s16le" | "pcm_s24le"
        )
    {
        return Err(config_invalid(
            "request",
            "lossless audio settings require the FLAC, ALAC or integer PCM target".to_owned(),
        ));
    }
    if request.output.container != "mkv" {
        return Err(config_invalid(
            "request",
            "transcode_audio output must request mkv".to_owned(),
        ));
    }
    if !voom_worker_protocol::is_supported_transcode_audio_codec(&request.audio.target_codec) {
        return Err(config_invalid(
            "request",
            "transcode_audio target codec must be aac, opus, eac3, ac3, flac, alac, pcm_s16le, or pcm_s24le".to_owned(),
        ));
    }
    if request.audio.profile != voom_worker_protocol::AUDIO_PROFILE_DEFAULT {
        return Err(config_invalid(
            "request",
            format!(
                "transcode_audio profile `{}` is not defined for codec `{}`",
                request.audio.profile, request.audio.target_codec
            ),
        ));
    }
    if request.selection.selected_streams.is_empty() {
        return Err(config_invalid(
            "request",
            "transcode_audio must select at least one stream".to_owned(),
        ));
    }
    if request.audio.add_track
        && request
            .audio
            .target_channels
            .is_none_or(|channels| channels == 0)
    {
        return Err(config_invalid(
            "request",
            "synthesize audio (add_track) requires a positive target_channels".to_owned(),
        ));
    }
    validate_compatibility_contract(request)
}

fn validate_compatibility_contract(
    request: &TranscodeAudioRequest,
) -> Result<(), TranscodeAudioError> {
    let Some(settings) = &request.audio.compatibility else {
        return Ok(());
    };
    let invalid = || {
        config_invalid(
            "request",
            "invalid bounded compatibility companion settings".to_owned(),
        )
    };
    let [selected] = request.selection.selected_streams.as_slice() else {
        return Err(invalid());
    };
    if !request.audio.add_track
        || settings.source_channels == 0
        || settings.source_snapshot_stream_id.trim().is_empty()
        || settings.source_channel_layout.trim().is_empty()
        || settings.target_channel_layout.trim().is_empty()
        || settings.retained_streams.is_empty()
    {
        return Err(invalid());
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut previous = None;
    let mut source_present = false;
    for identity in &settings.retained_streams {
        if identity.snapshot_stream_id.trim().is_empty()
            || !ids.insert(identity.snapshot_stream_id.as_str())
            || previous.is_some_and(|index| index >= identity.provider_stream_index)
        {
            return Err(invalid());
        }
        source_present |= identity.snapshot_stream_id == settings.source_snapshot_stream_id
            && identity.provider_stream_index == selected.provider_stream_index;
        previous = Some(identity.provider_stream_index);
    }
    if !source_present || ids.contains(selected.snapshot_stream_id.as_str()) {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn validate_extract_audio_contract(
    request: &ExtractAudioRequest,
) -> Result<(), ExtractAudioError> {
    validate_extract_audio_request(request)
        .map_err(|error| config_invalid("request", error.to_string()))
}

pub(super) async fn validate_output_missing(output_path: &Path) -> Result<(), TranscodeVideoError> {
    match tokio::fs::symlink_metadata(output_path).await {
        Ok(_) => Err(config_invalid(
            "output_path",
            "output path already exists".to_owned(),
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(config_invalid("output_path", err.to_string())),
    }
}

/// Reject a path that ffmpeg would parse as an option rather than a filename.
/// ffmpeg (and the probe/remux tools) treat any argument whose first character
/// is `-` as a flag. Staging paths are absolute and so begin with `/`, but guard
/// input and output paths explicitly so a crafted request can never smuggle an
/// option through a path — and so this stays correct if staging validation is
/// ever refactored. A leading-`-` component *inside* an absolute path is fine:
/// the argument as a whole no longer starts with `-`.
pub(super) fn reject_option_like_path(field: &str, path: &Path) -> Result<(), TranscodeVideoError> {
    if path.as_os_str().as_encoded_bytes().first() == Some(&b'-') {
        return Err(config_invalid(
            field,
            "path must not begin with '-' (parsed as an option by ffmpeg)".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn validate_staging_path(
    staging_root: &Path,
    output_path: &Path,
) -> Result<(), TranscodeVideoError> {
    let root = canonical_existing_dir_no_symlink(staging_root)?;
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

fn canonical_existing_dir_no_symlink(path: &Path) -> Result<PathBuf, TranscodeVideoError> {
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

#[cfg(test)]
#[path = "contract_test.rs"]
mod tests;
