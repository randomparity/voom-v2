use crate::DEFAULT_PROCESS_TIMEOUT;
use crate::ffmpeg::FfmpegConfig;
use std::path::Path;
use voom_core::{ErrorCode, FailureClass};
use voom_worker_protocol::{
    TranscodeVideoProfile, TranscodeVideoRequest, TranscodeVideoResult, TranscodedVideo,
    VideoHardwareAssignment, vaapi_hardware_token,
};

use super::*;
use crate::handler::TranscodeVideoError;
use crate::handler::handler_test_support::{
    CUT_MATROSKA, config, request, stub_bin, vaapi_binding,
};

async fn convert(
    request: &TranscodeVideoRequest,
    config: &FfmpegConfig,
) -> Result<TranscodedVideo, TranscodeVideoError> {
    handle_transcode_video(request, config)
        .await
        .map(|result| match result {
            TranscodeVideoResult::Transcoded(video) => video,
            TranscodeVideoResult::OriginalKept(kept) => unreachable!("kept: {}", kept.kept),
        })
}

fn vaapi_copy_profile() -> TranscodeVideoProfile {
    let mut profile = TranscodeVideoProfile::default_hevc();
    profile.name = "hevc-vaapi-copy".to_owned();
    profile.encoder = "hevc_vaapi".to_owned();
    profile.crf = None;
    profile.qp = Some(24);
    profile.preset = None;
    profile.pixel_format = Some("nv12".to_owned());
    profile.copy_compatible = true;
    profile
}

fn config_with_probe(root: &Path, probe_script: &str) -> FfmpegConfig {
    let ffmpeg = stub_bin(
        root,
        "ffmpeg",
        "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
    );
    let ffprobe = stub_bin(root, "ffprobe", probe_script);
    FfmpegConfig::new(
        ffmpeg,
        ffprobe,
        "ffmpeg version test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
}

#[tokio::test]
async fn missing_input_is_artifact_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let request = request(dir.path(), &dir.path().join("missing.mkv")).await;

    let err = handle_transcode_video(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::ArtifactUnavailable);
}

#[tokio::test]
async fn output_path_escape_is_config_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request = request(dir.path(), &input).await;
    request.output.path = dir
        .path()
        .join("../escape.mkv")
        .to_string_lossy()
        .into_owned();

    let err = handle_transcode_video(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
}

#[tokio::test]
async fn dash_leading_input_path_is_config_invalid_not_unavailable() {
    // M14: a path beginning with '-' is parsed by ffmpeg as an option, not a
    // filename. The input path is not staging-validated (only existence-checked),
    // so without an explicit guard a leading-'-' input would slip through as a
    // missing file (ArtifactUnavailable) rather than a rejected contract.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request = request(dir.path(), &input).await;
    request.input.path = "-injected.mkv".to_owned();

    let err = handle_transcode_video(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
}

#[cfg(unix)]
#[tokio::test]
async fn existing_video_output_symlink_is_config_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = request(dir.path(), &input).await;
    std::os::unix::fs::symlink(dir.path().join("missing-target.mkv"), &request.output.path)
        .unwrap();

    let err = handle_transcode_video(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("already exists"));
}

#[tokio::test]
async fn unsupported_output_contract_is_rejected_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request = request(dir.path(), &input).await;
    // mp4 is now supported; use avi which is not supported
    request.output.container = "avi".to_owned();

    let err = handle_transcode_video(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn unsupported_profile_contract_is_rejected_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request = request(dir.path(), &input).await;
    // libx264 is not a recognized encoder — descriptor validation rejects it
    request.profile.encoder = "libx264".to_owned();

    let err = handle_transcode_video(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    let message = err.to_string();
    assert!(
        message.contains("default-hevc") && message.contains("unknown encoder `libx264`"),
        "unexpected error: {err}"
    );
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn unavailable_encoder_is_config_invalid_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request = request(dir.path(), &input).await;
    request.profile = TranscodeVideoProfile {
        name: "av1-archive".to_owned(),
        target_codec: "av1".to_owned(),
        encoder: "libaom-av1".to_owned(),
        crf: Some(35),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("8".to_owned()),
        tune: None,
        codec_profile: None,
        codec_level: None,
        pixel_format: None,
        max_width: None,
        max_height: None,
        copy_compatible: false,
        decode: voom_core::VideoDecodeMode::default(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    };
    request.output.video_codec = "av1".to_owned();
    let config = config(dir.path())
        .with_available_video_encoders(["libx265".to_owned(), "libsvtav1".to_owned()]);

    let err = handle_transcode_video(&request, &config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(
        err.to_string().contains("libaom-av1") && err.to_string().contains("not available"),
        "unexpected error: {err}"
    );
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn copy_video_with_nonconforming_codec_fails_loudly() {
    // copy_video=true but ffprobe reports h264 (not the target hevc)
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut req = request(dir.path(), &input).await;
    req.copy_video = true;
    // ffprobe reports h264 for the input
    let config = config_with_probe(
        dir.path(),
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"matroska\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    );

    let err = handle_transcode_video(&req, &config).await.unwrap_err();

    assert!(
        matches!(
            err,
            TranscodeVideoError::MalformedWorkerResult { .. }
                | TranscodeVideoError::ConfigInvalid { .. }
        ),
        "expected MalformedWorkerResult or ConfigInvalid, got: {err}"
    );
}

#[tokio::test]
async fn mp4_output_contract_now_accepted() {
    // mp4 was previously rejected; now it is a supported container
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut req = request(dir.path(), &input).await;
    req.output.container = "mp4".to_owned();
    req.output.path = dir
        .path()
        .join("stage")
        .join("input.hevc.mp4")
        .to_string_lossy()
        .into_owned();
    // ffprobe returns mp4/hevc for output validation
    let config = config_with_probe(
        dir.path(),
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"mp4\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    );

    // Should succeed — mp4 is now accepted
    let result = convert(&req, &config).await;
    assert!(
        result.is_ok(),
        "mp4 output should now be accepted: {result:?}"
    );
    let result = result.unwrap();
    assert_eq!(result.output_container, "mp4");
}

#[tokio::test]
async fn incomplete_input_is_malformed_media_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, CUT_MATROSKA).await.unwrap();
    let req = request(dir.path(), &input).await;

    let err = handle_transcode_video(&req, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::MalformedMedia);
    assert_eq!(
        err.to_string(),
        "malformed media: media ends early: the Matroska container declares 212 bytes but the \
         file has 17"
    );
    assert_eq!(err.payload()["declared_bytes"], 212);
    assert!(!Path::new(&req.output.path).exists());
}

#[tokio::test]
async fn output_dims_and_pixfmt_populated_from_probe() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let req = request(dir.path(), &input).await;
    let config = config(dir.path());

    let result = convert(&req, &config).await.unwrap();
    assert_eq!(result.output_width, 1920);
    assert_eq!(result.output_height, 1080);
    assert_eq!(result.output_pixel_format, "yuv420p");
    assert!(!result.copied_video);
}

#[tokio::test]
async fn expected_source_pixel_format_mismatch_fails_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request = request(dir.path(), &input).await;
    request.input.video_pixel_format = Some("yuv420p10le".to_owned());

    let error = handle_transcode_video(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        TranscodeVideoError::MalformedWorkerResult { .. }
    ));
    assert!(error.to_string().contains("source pixel format"));
    assert!(!Path::new(&request.output.path).exists());
}

#[tokio::test]
async fn copy_video_sets_copied_video_flag() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut req = request(dir.path(), &input).await;
    req.copy_video = true;
    // ffprobe returns hevc/mkv — matches the target codec
    let config = config(dir.path());

    let result = convert(&req, &config).await.unwrap();
    assert!(result.copied_video);
}

/// `-c:v copy` runs no encoder, so a stream copy under a VAAPI profile is not a hardware
/// operation and must be allowed when the source already conforms. The source's pixel
/// format is a *file* format (`yuv420p`), while the profile names the `nv12` surface the
/// encoder would have consumed; comparing those two refused every legitimate copy.
///
/// The worker still requires the VAAPI assignment even for a copy — the scheduler leased
/// this device for this ticket, and accepting work for another device would break the
/// per-device model regardless of whether an encoder runs.
#[tokio::test]
async fn copy_video_is_allowed_under_a_vaapi_profile_when_the_source_conforms() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut req = request(dir.path(), &input).await;
    req.copy_video = true;
    req.profile = vaapi_copy_profile();
    req.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        vaapi_hardware_token("0000:f4:00.0"),
        "0000:f4:00.0",
    ));
    let config =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));

    let result = convert(&req, &config).await.unwrap();

    assert!(result.copied_video);
    assert_eq!(result.output_pixel_format, "yuv420p");
}

/// The mapping is not a blanket exemption: a source whose file format is not what the
/// requested surface writes still cannot be copied.
#[tokio::test]
async fn copy_video_is_refused_under_a_vaapi_profile_when_the_source_bit_depth_differs() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut req = request(dir.path(), &input).await;
    req.copy_video = true;
    let mut profile = vaapi_copy_profile();
    // A p010 surface writes yuv420p10le; the stubbed source is yuv420p.
    profile.pixel_format = Some("p010".to_owned());
    req.profile = profile;
    req.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        vaapi_hardware_token("0000:f4:00.0"),
        "0000:f4:00.0",
    ));
    let config =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));

    let err = handle_transcode_video(&req, &config).await.unwrap_err();

    assert!(
        matches!(err, TranscodeVideoError::MalformedWorkerResult { .. }),
        "expected MalformedWorkerResult, got: {err}"
    );
    assert!(err.to_string().contains("yuv420p10le"), "{err}");
}

#[tokio::test]
async fn copy_video_with_constrained_profile_but_unknown_source_profile_fails_loudly() {
    // Profile constrains codec_profile=main10, but the source probe reports no
    // profile field (None). We cannot prove conformance → must fail loudly.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut req = request(dir.path(), &input).await;
    req.copy_video = true;
    req.profile.codec_profile = Some("main10".to_owned());
    req.profile.pixel_format = Some("yuv420p10le".to_owned());
    // ffprobe reports hevc (matches codec) but emits NO "profile" key → None.
    let config = config_with_probe(
        dir.path(),
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"matroska\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p10le\"}]}\nJSON\n",
    );

    let err = handle_transcode_video(&req, &config).await.unwrap_err();

    assert!(
        matches!(err, TranscodeVideoError::MalformedWorkerResult { .. }),
        "expected MalformedWorkerResult for unknown source codec_profile, got: {err}"
    );
    assert!(
        err.to_string().contains("codec_profile"),
        "error should mention codec_profile: {err}"
    );
}

#[tokio::test]
async fn multi_video_stream_source_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let req = request(dir.path(), &input).await;
    // ffprobe reports two video streams.
    let config = config_with_probe(
        dir.path(),
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"matroska\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"},{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":640,\"height\":360,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    );

    let err = handle_transcode_video(&req, &config).await.unwrap_err();

    assert!(
        matches!(err, TranscodeVideoError::ConfigInvalid { .. }),
        "expected ConfigInvalid for multi-video-stream source, got: {err}"
    );
    assert!(
        err.to_string().contains('2'),
        "error should name the video stream count: {err}"
    );
}

#[tokio::test]
async fn a_size_cap_the_encoder_cannot_apply_is_config_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut req = request(dir.path(), &input).await;
    let mut profile = vaapi_copy_profile();
    profile.copy_compatible = false;
    profile.max_width = Some(640);
    profile.max_height = Some(360);
    req.profile = profile;
    req.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        vaapi_hardware_token("0000:f4:00.0"),
        "0000:f4:00.0",
    ));
    let config =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));

    let err = handle_transcode_video(&req, &config).await.unwrap_err();

    assert!(err.to_string().contains("caps output at 640x360"), "{err}");
    assert_eq!(err.failure_class(), FailureClass::WorkerConfigInvalid);
    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
}

#[tokio::test]
async fn deinterlacing_needs_an_ffmpeg_with_the_filter_and_a_new_encode() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("input.mkv");
    std::fs::write(&input, b"input").unwrap();
    let mut request = request(root.path(), &input).await;
    request.profile.deinterlace = voom_core::DeinterlaceMode::Auto;

    let without = config(root.path());
    let error = handle_transcode_video(&request, &without)
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(error.to_string().contains("bwdif"), "{error}");

    let with = config(root.path()).with_deinterlace_filter(true);
    let mut copy = request.clone();
    copy.copy_video = true;
    let error = handle_transcode_video(&copy, &with).await.unwrap_err();
    assert!(error.to_string().contains("cannot deinterlace"), "{error}");

    handle_transcode_video(&request, &with).await.unwrap();
}

/// The stub writes 6 bytes, whatever the source is.
#[tokio::test]
async fn a_result_over_the_size_limit_keeps_the_original() {
    for (source_bytes, limit, kept) in [
        (6, None, false),
        (6, Some(100), false),
        (5, Some(100), true),
        (5, Some(120), false),
        (12, Some(50), false),
        (12, Some(49), true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.mkv");
        tokio::fs::write(&input, vec![b'i'; source_bytes])
            .await
            .unwrap();
        let mut request = request(dir.path(), &input).await;
        request.profile.max_size_percent = limit;

        let result = handle_transcode_video(&request, &config(dir.path()))
            .await
            .unwrap();

        let reason = match result {
            TranscodeVideoResult::Transcoded(_) => None,
            TranscodeVideoResult::OriginalKept(kept) => Some(kept.kept),
        };
        let expected = kept.then(|| {
            OriginalKeptReason::OverSizeLimit(OverSizeLimit {
                source_bytes: source_bytes as u64,
                result_bytes: 6,
                max_size_percent: limit.unwrap(),
            })
        });
        assert_eq!(reason, expected, "{source_bytes} bytes, limit {limit:?}");
    }
}

#[tokio::test]
async fn the_size_limit_does_not_count_for_a_copied_video() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"i").await.unwrap();
    let mut request = request(dir.path(), &input).await;
    request.profile.max_size_percent = Some(1);
    request.copy_video = true;

    let result = convert(&request, &config(dir.path())).await.unwrap();

    assert!(result.copied_video);
}
