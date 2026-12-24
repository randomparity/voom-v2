use crate::ffmpeg::{
    FfmpegConfig, FfmpegError, InputProbe, VideoTranscodeInput, probe_input, run_ffmpeg_transcode,
};
use crate::observe::observe_file_facts;
use std::path::{Path, PathBuf};
use voom_worker_protocol::{
    KeptOriginal, ObservedFileFacts, OriginalKeptReason, OverSizeLimit,
    TranscodeVideoExpectedFacts, TranscodeVideoRequest, TranscodeVideoResult, TranscodedVideo,
};

use super::binding::{validate_encoder_available, validate_video_hardware_binding};
use super::contract::{
    reject_option_like_path, validate_output_missing, validate_request_contract,
    validate_staging_path,
};
use super::copy_checks::{codec_tokens_match, validate_copy_video_preconditions};
use super::verify::{reject_incomplete_input, verify_expected_facts, verify_observed_match};
use super::{PROVIDER, TranscodeVideoError, config_invalid, malformed_worker_result};

pub async fn handle_transcode_video(
    request: &TranscodeVideoRequest,
    config: &FfmpegConfig,
) -> Result<TranscodeVideoResult, TranscodeVideoError> {
    if request.output.overwrite {
        return Err(config_invalid(
            "request",
            "overwrite must be false".to_owned(),
        ));
    }
    validate_request_contract(request)?;
    validate_encoder_available(request, config)?;
    let input_path = PathBuf::from(&request.input.path);
    let output_path = PathBuf::from(&request.output.path);
    let input_pre = prepare_video_operation(
        &input_path,
        &output_path,
        Path::new(&request.output.staging_root),
        &request.input.expected,
    )
    .await?;

    // Probe input to learn source dimensions and, for copy_video, to
    // revalidate the source satisfies the profile's constraints.
    let input_probe = probe_input(config, &input_path)
        .await
        .map_err(TranscodeVideoError::from)?;
    verify_expected_video(request, &input_probe)?;
    if input_probe.video_stream_count != 1 {
        // The transcode maps one primary video; multiple primary streams
        // would silently drop the rest. Fail loud rather than lose data.
        return Err(TranscodeVideoError::from(FfmpegError::UnsupportedInput(
            format!(
                "source has {} video streams; transcode_video supports exactly one",
                input_probe.video_stream_count
            ),
        )));
    }

    crate::ffmpeg::cover_art::validate(
        &input_probe.cover_art,
        &request.output.container,
        input_probe.attachment_count,
    )
    .map_err(TranscodeVideoError::from)?;
    if request.copy_video {
        validate_copy_video_preconditions(request, &input_probe)?;
    }
    validate_video_hardware_binding(request, config, &input_probe)?;

    let probe = run_ffmpeg_transcode(
        config,
        request,
        VideoTranscodeInput {
            width: input_probe.width,
            height: input_probe.height,
            codec: &input_probe.codec,
            forced_subtitle_ordinals: &input_probe.forced_subtitle_ordinals,
            has_unnamed_subtitles: input_probe.has_unnamed_subtitles,
            cover_art: &input_probe.cover_art,
            attachment_count: input_probe.attachment_count,
            statistics_tags: &input_probe.statistics_tags,
            unstated_colour: &input_probe.unstated_colour,
            unmarked_field_order: input_probe.unmarked_field_order,
            frame_rate: input_probe.frame_rate,
            time_base: input_probe.time_base,
            tags: &input_probe.tags,
        },
    )
    .await
    .map_err(TranscodeVideoError::from)?;
    let (input_post, output) =
        finalize_video_operation(&input_path, &output_path, &input_pre).await?;
    if let Some(over) = over_size_limit(request, input_pre.size_bytes, output.size_bytes) {
        return Ok(TranscodeVideoResult::OriginalKept(KeptOriginal {
            provider: PROVIDER.to_owned(),
            provider_version: config.provider_version.clone(),
            input_pre,
            input_post,
            kept: OriginalKeptReason::OverSizeLimit(over),
            hardware_assignment: request.hardware_assignment.clone(),
        }));
    }

    Ok(TranscodeVideoResult::Transcoded(TranscodedVideo {
        provider: PROVIDER.to_owned(),
        provider_version: config.provider_version.clone(),
        input_pre,
        input_post,
        output,
        output_container: probe.container,
        output_video_codec: probe.video_codec,
        output_width: probe.width,
        output_height: probe.height,
        output_pixel_format: probe.pixel_format,
        hardware_assignment: request.hardware_assignment.clone(),
        copied_video: request.copy_video,
    }))
}

/// The source must still have the codec and pixel format that the plan was made for.
fn verify_expected_video(
    request: &TranscodeVideoRequest,
    input_probe: &InputProbe,
) -> Result<(), TranscodeVideoError> {
    if let Some(expected_codec) = &request.input.video_codec
        && !codec_tokens_match(&input_probe.codec, expected_codec)
    {
        return Err(malformed_worker_result(
            "input.video_codec",
            format!(
                "source codec `{}` does not match expected `{expected_codec}`",
                input_probe.codec
            ),
        ));
    }
    if let Some(expected_pixel_format) = &request.input.video_pixel_format
        && input_probe.pixel_format != *expected_pixel_format
    {
        return Err(malformed_worker_result(
            "input.video_pixel_format",
            format!(
                "source pixel format `{}` does not match expected `{expected_pixel_format}`",
                input_probe.pixel_format
            ),
        ));
    }
    Ok(())
}

/// A copied video is not measured: that step changes the container, not the size.
fn over_size_limit(
    request: &TranscodeVideoRequest,
    source_bytes: u64,
    result_bytes: u64,
) -> Option<OverSizeLimit> {
    let max_size_percent = request.profile.max_size_percent?;
    let over =
        u128::from(result_bytes) * 100 > u128::from(source_bytes) * u128::from(max_size_percent);
    (over && !request.copy_video).then_some(OverSizeLimit {
        source_bytes,
        result_bytes,
        max_size_percent,
    })
}

/// Shared pre-ffmpeg flow for video transcode: validate the output path
/// against the staging root, require the output to not yet exist, observe the
/// input file, verify it matches the request's expected facts, and refuse it if
/// it is incomplete.
async fn prepare_video_operation(
    input_path: &Path,
    output_path: &Path,
    staging_root: &Path,
    expected: &TranscodeVideoExpectedFacts,
) -> Result<ObservedFileFacts, TranscodeVideoError> {
    reject_option_like_path("input_path", input_path)?;
    reject_option_like_path("output_path", output_path)?;
    validate_staging_path(staging_root, output_path)?;
    validate_output_missing(output_path).await?;
    let input_pre = observe_file_facts(input_path)
        .await
        .map_err(TranscodeVideoError::from)?;
    verify_expected_facts("input_pre", &input_pre, expected)?;
    reject_incomplete_input(input_path).await?;
    Ok(input_pre)
}

/// Shared post-ffmpeg flow for video transcode: re-observe the input and
/// confirm it was untouched while the operation ran, then observe the output.
/// Returns `(input_post, output)`.
async fn finalize_video_operation(
    input_path: &Path,
    output_path: &Path,
    input_pre: &ObservedFileFacts,
) -> Result<(ObservedFileFacts, ObservedFileFacts), TranscodeVideoError> {
    let input_post = observe_file_facts(input_path)
        .await
        .map_err(TranscodeVideoError::from)?;
    verify_observed_match("input_post", input_pre, &input_post)?;
    let output = observe_file_facts(output_path)
        .await
        .map_err(TranscodeVideoError::from)?;
    Ok((input_post, output))
}

#[cfg(test)]
#[path = "video_test.rs"]
mod tests;
