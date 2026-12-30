use crate::ffmpeg::{
    FfmpegConfig, FfmpegError, InputProbe, OutputProbe, convert_to_target, film, probe_input,
    run_ffmpeg_transcode,
};
use crate::observe::observe_file_facts;
use std::path::{Path, PathBuf};
use voom_worker_protocol::{
    FilmCheck, KeptOriginal, ObservedFileFacts, OriginalKeptReason, OverSizeLimit, QualityReport,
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
    let config = &config.for_length(input_probe.duration_ms);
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

    let Conversion {
        result: converted,
        quality,
        film,
    } = convert(config, request, &input_probe, input_pre.size_bytes)
        .await
        .map_err(TranscodeVideoError::from)?;
    let input_post = observe_unchanged_input(&input_path, &input_pre).await?;
    let probe = match converted {
        Ok(probe) => probe,
        Err(kept) => {
            return Ok(TranscodeVideoResult::OriginalKept(KeptOriginal {
                provider: PROVIDER.to_owned(),
                provider_version: config.provider_version.clone(),
                input_pre,
                input_post,
                kept,
                quality,
                hardware_assignment: request.hardware_assignment.clone(),
            }));
        }
    };
    let output = observe_file_facts(&output_path)
        .await
        .map_err(TranscodeVideoError::from)?;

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
        quality,
        film,
        hardware_assignment: request.hardware_assignment.clone(),
        copied_video: request.copy_video,
    }))
}

struct Conversion {
    /// The new file, or why the original stays.
    result: Result<OutputProbe, OriginalKeptReason>,
    quality: Option<QualityReport>,
    film: Option<FilmCheck>,
}

/// Makes the new file, unless it has to be made from film and there is none.
async fn convert(
    config: &FfmpegConfig,
    request: &TranscodeVideoRequest,
    input: &InputProbe,
    source_bytes: u64,
) -> Result<Conversion, FfmpegError> {
    if request.copy_video || !request.profile.deinterlace.is_film() {
        return encode(config, request, input, source_bytes).await;
    }
    let found = film::check(config, Path::new(&request.input.path), input).await?;
    if !found.is_film() {
        return Ok(Conversion {
            result: Err(OriginalKeptReason::NotFilm(found)),
            quality: None,
            film: None,
        });
    }
    let conversion = encode(config, request, &film::rebuilt(input), source_bytes).await?;
    Ok(Conversion {
        film: Some(found),
        ..conversion
    })
}

/// Makes the new file, or says why the original stays.
async fn encode(
    config: &FfmpegConfig,
    request: &TranscodeVideoRequest,
    input: &InputProbe,
    source_bytes: u64,
) -> Result<Conversion, FfmpegError> {
    if let Some(target) = request.profile.quality_target
        && !request.copy_video
    {
        let outcome = convert_to_target(config, request, target, input, source_bytes).await?;
        return Ok(Conversion {
            result: outcome.result,
            quality: Some(outcome.report),
            film: None,
        });
    }
    let probe = run_ffmpeg_transcode(config, request, input.into()).await?;
    let output = tokio::fs::metadata(&request.output.path)
        .await
        .map_err(|err| FfmpegError::FfmpegFailed(format!("reading the new file: {err}")))?;
    let result = match over_size_limit(request, source_bytes, output.len()) {
        Some(over) => Err(OriginalKeptReason::OverSizeLimit(over)),
        None => Ok(probe),
    };
    Ok(Conversion {
        result,
        quality: None,
        film: None,
    })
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

/// Confirms that the input was untouched while the operation ran.
async fn observe_unchanged_input(
    input_path: &Path,
    input_pre: &ObservedFileFacts,
) -> Result<ObservedFileFacts, TranscodeVideoError> {
    let input_post = observe_file_facts(input_path)
        .await
        .map_err(TranscodeVideoError::from)?;
    verify_observed_match("input_post", input_pre, &input_post)?;
    Ok(input_post)
}

#[cfg(test)]
#[path = "video_test.rs"]
mod tests;
