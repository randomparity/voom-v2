//! Per-encoder ffmpeg conformance tests.
//!
//! These tests require a real ffmpeg installation with the universally
//! available libx265 and libsvtav1 encoders. A missing required encoder is a
//! **loud setup failure**, not a skipped test (spec §10): each test calls
//! `preflight_from_process_env()` at the top and fails immediately with a
//! diagnostic. The optional libaom-av1 encoder is not present in every ffmpeg
//! build (e.g. Homebrew); the single test that runs a libaom-av1 encode does a
//! **loud, logged skip** when it is absent rather than failing.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "conformance tests use unwrap/expect for assertion plumbing"
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use tokio::io::{AsyncBufReadExt, BufReader};
use voom_ffmpeg_worker::handler::{
    TranscodeVideoError, handle_extract_audio, handle_transcode_audio,
};
use voom_ffmpeg_worker::{
    DEFAULT_PROCESS_TIMEOUT, FfmpegConfig, handle_transcode_video, preflight_from_process_env,
};
use voom_worker_protocol::{
    AUDIO_PROFILE_DEFAULT, AudioCompatibilitySettings, AudioExpectedFacts, AudioStreamRef,
    ClientHandle, CompatibilityStreamIdentity, ConversionTag, ExtractAudioInput,
    ExtractAudioOutput, ExtractAudioRequest, HttpClient, NdjsonOutcome, OperationKind,
    OperationRequest, ProgressFrame, TranscodeAudioInput, TranscodeAudioOutput,
    TranscodeAudioRequest, TranscodeAudioResult, TranscodeAudioSelection, TranscodeAudioSettings,
    TranscodeVideoExpectedFacts, TranscodeVideoInput, TranscodeVideoOutput, TranscodeVideoProfile,
    TranscodeVideoRequest, TranscodeVideoResult, TranscodedVideo, WorkerCredentials,
};

// ---------------------------------------------------------------------------
// Fixture generation
// ---------------------------------------------------------------------------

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

/// Generates a tiny (64x64, 2 seconds, 10fps) H.264 source file at `path`,
/// using the same ffmpeg binary the worker uses. A larger/longer source avoids
/// pts/dts issues in mp4 muxing.
fn generate_h264_fixture(ffmpeg: &Path, path: &Path) {
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x64:rate=10",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            path.to_str().unwrap(),
        ])
        .status()
        .expect("ffmpeg fixture generation failed to start");
    assert!(
        status.success(),
        "ffmpeg H.264 fixture generation failed: {status}"
    );
}

/// Generates a tiny (64x64, 1 second) HEVC source file at `path` (for
/// `copy_video` tests), using the same ffmpeg binary the worker uses.
fn generate_hevc_fixture(ffmpeg: &Path, path: &Path) {
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x64:rate=1",
            "-t",
            "1",
            "-c:v",
            "libx265",
            "-pix_fmt",
            "yuv420p",
            "-x265-params",
            "log-level=error",
            path.to_str().unwrap(),
        ])
        .status()
        .expect("ffmpeg HEVC fixture generation failed to start");
    assert!(
        status.success(),
        "ffmpeg HEVC fixture generation failed: {status}"
    );
}

/// Generates a (160x90, 2 seconds, 10fps) H.264 file for downscale tests, using
/// the same ffmpeg binary the worker uses.
fn generate_h264_oversized(ffmpeg: &Path, path: &Path) {
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x90:rate=10",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            path.to_str().unwrap(),
        ])
        .status()
        .expect("ffmpeg oversized fixture generation failed to start");
    assert!(
        status.success(),
        "ffmpeg oversized H.264 fixture generation failed: {status}"
    );
}

// ---------------------------------------------------------------------------
// Config helpers
// ---------------------------------------------------------------------------

fn ffmpeg_config(preflight: &voom_ffmpeg_worker::FfmpegPreflight) -> FfmpegConfig {
    FfmpegConfig::new(
        preflight.ffmpeg_path.clone(),
        preflight.ffprobe_path.clone(),
        preflight.ffmpeg_version.clone(),
        DEFAULT_PROCESS_TIMEOUT,
    )
    .with_ffprobe_version(preflight.ffprobe_version.clone())
    .with_pcm_wavex(preflight.pcm_wavex)
    .with_audio_duration(preflight.audio_duration)
    .with_deinterlace_filter(preflight.deinterlace_filter)
}

async fn observed_facts(path: &Path) -> TranscodeVideoExpectedFacts {
    let observed = voom_ffmpeg_worker::observe_file_facts(path).await.unwrap();
    TranscodeVideoExpectedFacts {
        size_bytes: observed.size_bytes,
        content_hash: observed.content_hash,
        modified_at: observed.modified_at,
        local_file_key: None,
    }
}

fn basic_request(
    input: &Path,
    output: &Path,
    staging: &Path,
    container: &str,
    codec: &str,
    profile: TranscodeVideoProfile,
) -> TranscodeVideoRequest {
    // Input facts will be computed after the file exists; provide placeholder
    // that matches the actual file via `observed_facts`.
    TranscodeVideoRequest {
        tag: None,
        input: TranscodeVideoInput {
            path: input.to_string_lossy().into_owned(),
            expected: TranscodeVideoExpectedFacts {
                size_bytes: 0,
                content_hash: String::new(),
                modified_at: None,
                local_file_key: None,
            },
            video_codec: None,
            video_pixel_format: None,
        },
        output: TranscodeVideoOutput {
            staging_root: staging.to_string_lossy().into_owned(),
            path: output.to_string_lossy().into_owned(),
            container: container.to_owned(),
            video_codec: codec.to_owned(),
            overwrite: false,
        },
        profile,
        hardware_assignment: None,
        copy_video: false,
        keep_every_frame: false,
    }
}

/// Fills in the input expected facts by observing the real file.
async fn with_real_expected(
    mut request: TranscodeVideoRequest,
    input: &Path,
) -> TranscodeVideoRequest {
    request.input.expected = observed_facts(input).await;
    request
}

// ---------------------------------------------------------------------------
// Conformance tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn libx265_hevc_mkv_transcode_succeeds_with_correct_codec_and_container() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.hevc.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile::default_hevc();
    let request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mkv", "hevc", profile),
        &input,
    )
    .await;

    let result = convert(&request, &config)
        .await
        .expect("libx265 hevc mkv transcode failed");

    assert_eq!(result.output_container, "mkv");
    assert_eq!(result.output_video_codec, "hevc");
    assert!(result.output_width > 0, "output width should be populated");
    assert!(
        result.output_height > 0,
        "output height should be populated"
    );
    assert!(
        !result.output_pixel_format.is_empty(),
        "pixel_format should be populated"
    );
    assert!(!result.copied_video);
}

/// Four seconds at 24 and then two seconds at 60 frames per second. `FFmpeg` takes 24 as the rate of
/// the whole file.
fn generate_changing_rate_fixture(ffmpeg: &Path, path: &Path) {
    let status = Command::new(ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=24:duration=4",
        ])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=60:duration=2",
        ])
        .args([
            "-filter_complex",
            "[0]settb=1/90000[a];[1]settb=1/90000[b];[a][b]concat[v]",
        ])
        .args([
            "-map",
            "[v]",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "1:90000",
        ])
        .args(["-video_track_timescale", "90000", "-c:v", "libx264"])
        .args(["-pix_fmt", "yuv420p"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "changing rate fixture failed: {status}");
}

fn frame_times(ffprobe: &Path, path: &Path) -> Vec<f64> {
    let output = Command::new(ffprobe)
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "frame=pts_time", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| line.trim_end_matches(',').parse().unwrap())
        .collect()
}

#[tokio::test]
async fn a_changing_frame_rate_keeps_every_frame_at_its_time() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let av1 = TranscodeVideoProfile {
        target_codec: "av1".to_owned(),
        encoder: "libsvtav1".to_owned(),
        preset: Some("10".to_owned()),
        ..TranscodeVideoProfile::default_hevc()
    };
    for (encoder, codec, profile) in [
        ("libx265", "hevc", TranscodeVideoProfile::default_hevc()),
        ("libsvtav1", "av1", av1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.mp4");
        generate_changing_rate_fixture(&preflight.ffmpeg_path, &input);
        let output = dir.path().join("out.mkv");
        let request = basic_request(&input, &output, dir.path(), "mkv", codec, profile);
        let request = with_real_expected(request, &input).await;
        handle_transcode_video(&request, &config).await.unwrap();

        let source = frame_times(&preflight.ffprobe_path, &input);
        let result = frame_times(&preflight.ffprobe_path, &output);
        assert_eq!(source.len(), 216, "{encoder}");
        assert_eq!(result.len(), source.len(), "{encoder}");
        for (expected, actual) in source.iter().zip(&result) {
            assert!(
                (expected - actual).abs() < 0.001,
                "{encoder}: {expected} became {actual}"
            );
        }
    }
}

#[tokio::test]
async fn libsvtav1_av1_mkv_transcode_succeeds() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.av1.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile {
        name: "default-av1".to_owned(),
        target_codec: "av1".to_owned(),
        encoder: "libsvtav1".to_owned(),
        crf: Some(35),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("10".to_owned()), // fast preset for tests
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
    let request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mkv", "av1", profile),
        &input,
    )
    .await;

    let result = convert(&request, &config)
        .await
        .expect("libsvtav1 av1 mkv transcode failed");

    assert_eq!(result.output_container, "mkv");
    assert_eq!(result.output_video_codec, "av1");
    assert!(!result.copied_video);
}

#[tokio::test]
#[expect(
    clippy::print_stderr,
    reason = "libaom-av1 is optional; emit a loud, logged skip (spec §10) when absent rather than a silent skip"
)]
async fn libaom_av1_mkv_transcode_succeeds() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    if !preflight.has_encoder("libaom-av1") {
        eprintln!(
            "SKIP libaom_av1_mkv_transcode_succeeds: libaom-av1 encoder unavailable in this ffmpeg build"
        );
        return;
    }
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.av1.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile {
        name: "av1-archive".to_owned(),
        target_codec: "av1".to_owned(),
        encoder: "libaom-av1".to_owned(),
        crf: Some(35),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("8".to_owned()), // cpu-used 8 = fastest, for test speed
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
    let request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mkv", "av1", profile),
        &input,
    )
    .await;

    let result = convert(&request, &config)
        .await
        .expect("libaom-av1 av1 mkv transcode failed");

    assert_eq!(result.output_container, "mkv");
    assert_eq!(result.output_video_codec, "av1");
    assert!(!result.copied_video);
}

#[tokio::test]
async fn hevc_mp4_output_uses_hvc1_tag() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.hevc.mp4");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile::default_hevc();
    let request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mp4", "hevc", profile),
        &input,
    )
    .await;

    let result = convert(&request, &config)
        .await
        .expect("hevc mp4 transcode failed");

    assert_eq!(result.output_container, "mp4");
    assert_eq!(result.output_video_codec, "hevc");
    // Verify the output file actually exists and has mp4 content
    let probe_output = Command::new(&preflight.ffprobe_path)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        probe_output.status.success(),
        "ffprobe failed on mp4 output"
    );
    let probe: serde_json::Value = serde_json::from_slice(&probe_output.stdout).unwrap();
    let format = probe["format"]["format_name"].as_str().unwrap_or_default();
    assert!(
        format.contains("mp4") || format.contains("mov"),
        "expected mp4 format, got: {format}"
    );
}

#[tokio::test]
async fn av1_mp4_output_uses_av01_tag() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.av1.mp4");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile {
        name: "av1-1080p".to_owned(),
        target_codec: "av1".to_owned(),
        encoder: "libsvtav1".to_owned(),
        crf: Some(35),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("10".to_owned()),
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
    let request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mp4", "av1", profile),
        &input,
    )
    .await;

    let result = convert(&request, &config)
        .await
        .expect("av1 mp4 transcode failed");

    assert_eq!(result.output_container, "mp4");
    assert_eq!(result.output_video_codec, "av1");
}

#[tokio::test]
async fn downscale_applied_when_source_exceeds_cap() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.hevc.mkv");
    // 160x90 source, cap at 80x45 → downscale must occur
    generate_h264_oversized(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile {
        name: "hevc-tiny".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "libx265".to_owned(),
        crf: Some(28),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("ultrafast".to_owned()),
        tune: None,
        codec_profile: None,
        codec_level: None,
        pixel_format: None,
        max_width: Some(80),
        max_height: Some(45),
        copy_compatible: false,
        decode: voom_core::VideoDecodeMode::default(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    };
    let request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mkv", "hevc", profile),
        &input,
    )
    .await;

    let result = convert(&request, &config)
        .await
        .expect("downscale transcode failed");

    assert!(
        result.output_width <= 80,
        "expected output width ≤ 80, got {}",
        result.output_width
    );
    assert!(
        result.output_height <= 45,
        "expected output height ≤ 45, got {}",
        result.output_height
    );
}

#[tokio::test]
async fn copy_video_path_uses_stream_copy() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.hevc.mkv");
    let output = dir.path().join("out.hevc.mkv");
    // Generate HEVC source so copy_video validation passes
    generate_hevc_fixture(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile {
        name: "default-hevc".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "libx265".to_owned(),
        crf: Some(23),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("medium".to_owned()),
        tune: None,
        codec_profile: None,
        codec_level: None,
        pixel_format: None,
        max_width: None,
        max_height: None,
        copy_compatible: true,
        decode: voom_core::VideoDecodeMode::default(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    };
    let mut request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mkv", "hevc", profile),
        &input,
    )
    .await;
    request.copy_video = true;

    let result = convert(&request, &config)
        .await
        .expect("copy_video transcode failed");

    assert!(
        result.copied_video,
        "result should report copied_video=true"
    );
    assert_eq!(result.output_video_codec, "hevc");
}

#[tokio::test]
async fn copy_video_with_h264_source_fails_loudly() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.h264.mkv");
    let output = dir.path().join("out.hevc.mkv");
    // H.264 source ≠ target hevc → copy_video must fail loudly
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile::default_hevc();
    let mut request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mkv", "hevc", profile),
        &input,
    )
    .await;
    request.copy_video = true;

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("copy_video with h264 source should fail");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::MalformedWorkerResult { .. }
                | voom_ffmpeg_worker::TranscodeVideoError::ConfigInvalid { .. }
        ),
        "expected MalformedWorkerResult or ConfigInvalid, got: {err}"
    );
}

#[tokio::test]
async fn missing_input_fails_with_artifact_unavailable() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("does_not_exist.mkv");
    let output = dir.path().join("out.mkv");

    let request = TranscodeVideoRequest {
        tag: None,
        input: TranscodeVideoInput {
            path: input.to_string_lossy().into_owned(),
            expected: TranscodeVideoExpectedFacts {
                size_bytes: 1,
                content_hash: "blake3:missing".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
            video_codec: None,
            video_pixel_format: None,
        },
        output: TranscodeVideoOutput {
            staging_root: dir.path().to_string_lossy().into_owned(),
            path: output.to_string_lossy().into_owned(),
            container: "mkv".to_owned(),
            video_codec: "hevc".to_owned(),
            overwrite: false,
        },
        profile: TranscodeVideoProfile::default_hevc(),
        hardware_assignment: None,
        copy_video: false,
        keep_every_frame: false,
    };

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("missing input should fail");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::ArtifactUnavailable { .. }
        ),
        "expected ArtifactUnavailable, got: {err}"
    );
}

#[tokio::test]
async fn wrong_expected_input_facts_is_checksum_mismatch() {
    // Wrong expected input facts are caught at pre-observation (before ffmpeg).
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    // Provide wrong expected size/hash — pre-observation rejects it.
    let request = TranscodeVideoRequest {
        tag: None,
        input: TranscodeVideoInput {
            path: input.to_string_lossy().into_owned(),
            expected: TranscodeVideoExpectedFacts {
                size_bytes: 999_999,
                content_hash: "blake3:wrong".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
            video_codec: None,
            video_pixel_format: None,
        },
        output: TranscodeVideoOutput {
            staging_root: dir.path().to_string_lossy().into_owned(),
            path: output.to_string_lossy().into_owned(),
            container: "mkv".to_owned(),
            video_codec: "hevc".to_owned(),
            overwrite: false,
        },
        profile: TranscodeVideoProfile::default_hevc(),
        hardware_assignment: None,
        copy_video: false,
        keep_every_frame: false,
    };

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("wrong expected hash should fail");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::ArtifactChecksumMismatch { .. }
        ),
        "expected ArtifactChecksumMismatch, got: {err}"
    );
}

#[tokio::test]
async fn existing_output_path_fails_before_ffmpeg() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);
    // Pre-create the output to trigger the "already exists" guard
    std::fs::write(&output, b"existing").unwrap();

    let request = with_real_expected(
        basic_request(
            &input,
            &output,
            dir.path(),
            "mkv",
            "hevc",
            TranscodeVideoProfile::default_hevc(),
        ),
        &input,
    )
    .await;

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("existing output should fail");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::ConfigInvalid { .. }
        ),
        "expected ConfigInvalid, got: {err}"
    );
}

#[tokio::test]
async fn bad_payload_container_is_config_invalid() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.avi");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    // avi is not a supported container
    let request = with_real_expected(
        basic_request(
            &input,
            &output,
            dir.path(),
            "avi",
            "hevc",
            TranscodeVideoProfile::default_hevc(),
        ),
        &input,
    )
    .await;

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("avi container should be rejected");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::ConfigInvalid { .. }
        ),
        "expected ConfigInvalid, got: {err}"
    );
}

#[tokio::test]
async fn path_escape_is_rejected_before_ffmpeg() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let mut request = with_real_expected(
        basic_request(
            &input,
            &dir.path().join("../escape.mkv"),
            dir.path(),
            "mkv",
            "hevc",
            TranscodeVideoProfile::default_hevc(),
        ),
        &input,
    )
    .await;
    request.output.path = dir
        .path()
        .join("../escape.mkv")
        .to_string_lossy()
        .into_owned();

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("path escape should be rejected");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::ConfigInvalid { .. }
        ),
        "expected ConfigInvalid, got: {err}"
    );
}

#[tokio::test]
async fn pixel_format_constraint_is_honored_in_output() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.hevc.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let profile = TranscodeVideoProfile {
        name: "hevc-10bit".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "libx265".to_owned(),
        crf: Some(23),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("ultrafast".to_owned()),
        tune: None,
        codec_profile: Some("main10".to_owned()),
        codec_level: None,
        pixel_format: Some("yuv420p10le".to_owned()),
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
    let request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mkv", "hevc", profile),
        &input,
    )
    .await;

    let result = convert(&request, &config)
        .await
        .expect("10-bit hevc transcode failed");

    assert_eq!(result.output_pixel_format, "yuv420p10le");
}

#[tokio::test]
async fn output_codec_mismatch_is_malformed_result() {
    // Request output.video_codec=av1 but use a libx265/hevc profile. The
    // contract validates codec and profile independently, so this passes the
    // pre-ffmpeg gate; ffmpeg then produces hevc, and probe_output rejects the
    // codec disagreement → MalformedWorkerResult.
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    // hevc-producing profile, but the request claims the output codec is av1.
    let profile = TranscodeVideoProfile {
        name: "default-hevc".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "libx265".to_owned(),
        crf: Some(28),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("ultrafast".to_owned()),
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
    let request = with_real_expected(
        basic_request(&input, &output, dir.path(), "mkv", "av1", profile),
        &input,
    )
    .await;

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("output codec mismatch should fail");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::MalformedWorkerResult { .. }
        ),
        "expected MalformedWorkerResult for output codec mismatch, got: {err}"
    );
}

#[tokio::test]
async fn provider_failure_on_corrupt_input_is_malformed_media() {
    // A truncated/garbage file that ffmpeg cannot decode → ffmpeg/ffprobe exits
    // non-zero with a structural-input-fault diagnostic → the permanent
    // MalformedMedia class (#248), not the retriable ExternalSystemUnavailable.
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("corrupt.mkv");
    let output = dir.path().join("out.mkv");
    // Not a valid media container — ffprobe/ffmpeg will reject it.
    std::fs::write(&input, b"this is not a valid media file, just bytes").unwrap();

    let request = with_real_expected(
        basic_request(
            &input,
            &output,
            dir.path(),
            "mkv",
            "hevc",
            TranscodeVideoProfile::default_hevc(),
        ),
        &input,
    )
    .await;

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("corrupt input should fail");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::MalformedMedia { .. }
        ),
        "expected MalformedMedia for corrupt input, got: {err}"
    );
    assert_eq!(err.failure_class(), voom_core::FailureClass::MalformedMedia);
}

#[tokio::test]
async fn tiny_process_timeout_yields_external_system_unavailable() {
    // A 1ms process timeout against a real encode trips the timeout path. The
    // worker probes the input first, so the timeout may fire on ffprobe or
    // ffmpeg — both map to ExternalSystemUnavailable, which is what we assert.
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    let config = FfmpegConfig::new(
        preflight.ffmpeg_path.clone(),
        preflight.ffprobe_path.clone(),
        preflight.ffmpeg_version.clone(),
        std::time::Duration::from_millis(1),
    );
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("out.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);

    let request = with_real_expected(
        basic_request(
            &input,
            &output,
            dir.path(),
            "mkv",
            "hevc",
            TranscodeVideoProfile::default_hevc(),
        ),
        &input,
    )
    .await;

    let err = handle_transcode_video(&request, &config)
        .await
        .expect_err("1ms timeout should fail");

    assert!(
        matches!(
            err,
            voom_ffmpeg_worker::TranscodeVideoError::ExternalSystemUnavailable { .. }
        ),
        "expected ExternalSystemUnavailable for timeout, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Audio conformance
// ---------------------------------------------------------------------------

/// Generates a 1-second, 5.1 FLAC or `TrueHD` source with language/title metadata,
/// using the same ffmpeg binary the worker uses. Both preserve the six-channel
/// source shape for the E-AC-3 transport and metadata checks.
fn generate_5_1_audio_fixture(ffmpeg: &Path, path: &Path, codec: &str) {
    let status = Command::new(ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=channel_layout=5.1:sample_rate=48000",
            "-t",
            "1",
            "-c:a",
            codec,
            "-strict",
            "-2",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:0",
            "title=English TrueHD 5.1 / α Main",
            path.to_str().unwrap(),
        ])
        .status()
        .expect("ffmpeg 5.1 audio fixture generation failed to start");
    assert!(
        status.success(),
        "ffmpeg 5.1 audio fixture generation failed: {status}"
    );
}

async fn audio_expected(path: &Path) -> AudioExpectedFacts {
    let observed = voom_ffmpeg_worker::observe_file_facts(path).await.unwrap();
    AudioExpectedFacts {
        size_bytes: observed.size_bytes,
        content_hash: observed.content_hash,
        modified_at: observed.modified_at,
        local_file_key: None,
    }
}

#[tokio::test]
async fn eac3_transcode_preserves_5_1_channels() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure libx265 and libsvtav1 are available");
    for codec in ["flac", "truehd"] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.mkv");
        let output = dir.path().join("out.eac3.mkv");
        generate_5_1_audio_fixture(&preflight.ffmpeg_path, &input, codec);
        let source_identity = audio_expected(&input).await;

        let request = TranscodeAudioRequest {
            tag: None,
            input: TranscodeAudioInput {
                path: input.to_string_lossy().into_owned(),
                expected: audio_expected(&input).await,
            },
            output: TranscodeAudioOutput {
                staging_root: dir.path().to_string_lossy().into_owned(),
                path: output.to_string_lossy().into_owned(),
                container: "mkv".to_owned(),
                overwrite: false,
            },
            selection: TranscodeAudioSelection {
                selected_streams: vec![AudioStreamRef {
                    snapshot_stream_id: "audio-0".to_owned(),
                    provider_stream_index: 0,
                }],
            },
            audio: TranscodeAudioSettings {
                lossless: None,
                compatibility: None,
                target_codec: "eac3".to_owned(),
                profile: AUDIO_PROFILE_DEFAULT.to_owned(),
                add_track: false,
                target_channels: None,
            },
        };

        let result = synthesize_through_worker(&request).await;
        assert_eq!(
            audio_expected(&input).await,
            source_identity,
            "source must remain immutable"
        );

        assert_eq!(result.output_audio_codecs, vec!["eac3".to_owned()]);
        let stream = result
            .selected_output_streams
            .first()
            .expect("one selected output stream");
        assert_eq!(stream.codec, "eac3");
        assert_eq!(stream.title.as_deref(), Some("English TrueHD 5.1 / α Main"));
        assert_eq!(stream.language.as_deref(), Some("eng"));
        assert_eq!(
            stream.channels,
            Some(6),
            "eac3 output must preserve the 5.1 (6-channel) layout"
        );
        let independent = Command::new(&preflight.ffprobe_path)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_streams",
                "-of",
                "json",
            ])
            .arg(&output)
            .output()
            .expect("independent output probe must start");
        assert!(independent.status.success());
        let raw: serde_json::Value = serde_json::from_slice(&independent.stdout).unwrap();
        let actual = &raw["streams"][0];
        assert_eq!(actual["channels"], 6);
        assert_eq!(actual["tags"]["title"], "English TrueHD 5.1 / α Main");
        assert_eq!(actual["tags"]["language"], "eng");
        assert_eq!(
            stream.sample_rate,
            Some(actual["sample_rate"].as_str().unwrap().parse().unwrap())
        );
        assert_eq!(
            stream.sample_format.as_deref(),
            actual["sample_fmt"].as_str()
        );
        assert_eq!(
            stream.bits_per_sample, None,
            "lossy float output carries no integer precision claim"
        );
    }
}

#[tokio::test]
async fn extracted_audio_replaces_the_tag_of_its_source() {
    let preflight = preflight_from_process_env().expect("ffmpeg must be available");
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.mkv");
    let input = dir.path().join("converted.mkv");
    generate_5_1_audio_fixture(&preflight.ffmpeg_path, &plain, "flac");
    let tagged = Command::new(&preflight.ffmpeg_path)
        .args(["-v", "error", "-i"])
        .arg(&plain)
        .args(["-map", "0", "-c", "copy"])
        .args(["-metadata", "VOOM_ENCODER=libx265 crf=20"])
        .args(["-metadata", "VOOM_RECORD=7"])
        .arg(&input)
        .status()
        .unwrap();
    assert!(tagged.success());
    let output = dir.path().join("out.ogg");
    let request = ExtractAudioRequest {
        tag: Some(ConversionTag {
            policy: Some("p v1".to_owned()),
            record: 9,
            source_encoder: Some("libx265 crf=20".to_owned()),
        }),
        input: ExtractAudioInput {
            path: input.to_string_lossy().into_owned(),
            expected: audio_expected(&input).await,
        },
        output: ExtractAudioOutput {
            staging_root: dir.path().to_string_lossy().into_owned(),
            path: output.to_string_lossy().into_owned(),
            container: "ogg".to_owned(),
            audio_codec: "opus".to_owned(),
            overwrite: false,
        },
        selection: AudioStreamRef {
            snapshot_stream_id: "audio-0".to_owned(),
            provider_stream_index: 0,
        },
        outputs: None,
    };

    handle_extract_audio(&request, &ffmpeg_config(&preflight))
        .await
        .unwrap();

    let probed = Command::new(&preflight.ffprobe_path)
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(&output)
        .output()
        .unwrap();
    let probed: serde_json::Value = serde_json::from_slice(&probed.stdout).unwrap();
    let tags = &probed["streams"][0]["tags"];
    assert_eq!(tags["VOOM_RECORD"], "9");
    assert_eq!(tags["VOOM_POLICY"], "p v1");
    assert_eq!(tags["VOOM_ENCODER"], serde_json::Value::Null, "{tags}");
}

#[tokio::test]
async fn add_track_synthesis_places_stereo_companion_after_surround() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure ffmpeg and ffprobe are available");
    for source_default in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.mkv");
        let output = dir.path().join("synthesized.mkv");
        let subtitles = dir.path().join("source.srt");
        std::fs::write(&subtitles, "1\n00:00:00,000 --> 00:00:00,200\ntext\n").unwrap();
        let generated = Command::new(&preflight.ffmpeg_path)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=channel_layout=5.1:sample_rate=48000",
                "-i",
            ])
            .arg(&subtitles)
            .arg("-attach")
            .arg(&subtitles)
            .args([
                "-metadata:s:t:0",
                "mimetype=text/plain",
                "-map",
                "0:a",
                "-map",
                "1:s",
                // 12032 samples plus the 256-sample E-AC-3 encoder delay fill exactly
                // eight 1536-sample frames. A partial final frame (FFmpeg 9.1+ flushes
                // one with discard padding and a short BlockDuration) is not
                // copy-preservable by stock FFmpeg, so the worker would rightly refuse it.
                "-af",
                "atrim=end_sample=12032",
                "-c:a",
                "eac3",
                "-metadata:s:a:0",
                "language=eng",
                "-metadata:s:a:0",
                "title=Main",
                "-disposition:a:0",
                if source_default {
                    "default+forced+comment"
                } else {
                    "forced+comment"
                },
            ])
            .arg(&input)
            .status()
            .unwrap();
        assert!(generated.success());
        let companion_id = "synth_companion_stable".to_owned();
        let request = TranscodeAudioRequest {
            tag: None,
            input: TranscodeAudioInput {
                path: input.to_string_lossy().into_owned(),
                expected: audio_expected(&input).await,
            },
            output: TranscodeAudioOutput {
                staging_root: dir.path().to_string_lossy().into_owned(),
                path: output.to_string_lossy().into_owned(),
                container: "mkv".to_owned(),
                overwrite: false,
            },
            selection: TranscodeAudioSelection {
                selected_streams: vec![AudioStreamRef {
                    snapshot_stream_id: companion_id.clone(),
                    provider_stream_index: 0,
                }],
            },
            audio: TranscodeAudioSettings {
                lossless: None,
                compatibility: None,
                target_codec: "aac".to_owned(),
                profile: AUDIO_PROFILE_DEFAULT.to_owned(),
                add_track: true,
                target_channels: Some(2),
            },
        };

        // Exercise the actual worker HTTP/progress boundary with generated media.
        let result = synthesize_through_worker(&request).await;

        assert_eq!(result.selected_snapshot_stream_ids, vec![companion_id]);
        assert_eq!(result.selected_output_streams[0].channels, Some(2));
        assert_eq!(
            result.selected_output_streams[0].output_provider_stream_index,
            1
        );
        assert_synthesized_audio_file(&preflight.ffprobe_path, &output, source_default, &result);
    }
}

/// MP4 stores an unlabelled audio language as `und`; `FFmpeg` drops that tag
/// when it writes Matroska (#1226). The chapters of MP4 are also a data stream, which Matroska
/// cannot hold (#1356).
#[tokio::test]
async fn mp4_audio_with_chapters_and_no_language_converts_and_gains_a_companion() {
    let preflight = preflight_from_process_env()
        .expect("preflight failed — ensure ffmpeg and ffprobe are available");
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mp4");
    let chapters = dir.path().join("chapters.txt");
    std::fs::write(
        &chapters,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=100\ntitle=One\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=100\nEND=250\ntitle=Two\n",
    )
    .unwrap();
    let generated = Command::new(&preflight.ffmpeg_path)
        .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
        .arg("anullsrc=channel_layout=5.1:sample_rate=48000")
        .arg("-i")
        .arg(&chapters)
        // Eight whole 32 ms frames that start at zero: stock FFmpeg copies them exactly.
        .args(["-af", "atrim=end_sample=12032", "-c:a", "eac3"])
        .args(["-use_editlist", "0"])
        .arg(&input)
        .status()
        .unwrap();
    assert!(generated.success());
    let compatibility = AudioCompatibilitySettings {
        retained_streams: vec![CompatibilityStreamIdentity {
            snapshot_stream_id: "source".to_owned(),
            provider_stream_index: 0,
        }],
        source_snapshot_stream_id: "source".to_owned(),
        source_channels: 6,
        source_channel_layout: "5.1(side)".to_owned(),
        target_channel_layout: "5.1(side)".to_owned(),
    };
    for (name, target_codec, target_channels, compatibility) in [
        ("convert", "aac", None, None),
        ("companion", "aac", Some(2), None),
        ("compatibility", "eac3", Some(6), Some(compatibility)),
    ] {
        let output = dir.path().join(format!("{name}.mkv"));
        let request = TranscodeAudioRequest {
            tag: None,
            input: TranscodeAudioInput {
                path: input.to_string_lossy().into_owned(),
                expected: audio_expected(&input).await,
            },
            output: TranscodeAudioOutput {
                staging_root: dir.path().to_string_lossy().into_owned(),
                path: output.to_string_lossy().into_owned(),
                container: "mkv".to_owned(),
                overwrite: false,
            },
            selection: TranscodeAudioSelection {
                selected_streams: vec![AudioStreamRef {
                    snapshot_stream_id: "audio".to_owned(),
                    provider_stream_index: 0,
                }],
            },
            audio: TranscodeAudioSettings {
                lossless: None,
                compatibility,
                target_codec: target_codec.to_owned(),
                profile: AUDIO_PROFILE_DEFAULT.to_owned(),
                add_track: target_channels.is_some(),
                target_channels,
            },
        };
        let result = synthesize_through_worker(&request).await;
        assert_eq!(
            result.selected_output_streams[0].channels,
            Some(target_channels.map_or(6, u64::from)),
            "{name}"
        );
        let probe = Command::new(&preflight.ffprobe_path)
            .args(["-v", "error", "-show_chapters", "-of", "json"])
            .args(["-show_entries", "stream=codec_type"])
            .arg(&output)
            .output()
            .unwrap();
        let probe: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        for (chapter, title) in ["One", "Two"].into_iter().enumerate() {
            assert_eq!(probe["chapters"][chapter]["tags"]["title"], title, "{name}");
        }
        let streams = probe["streams"].as_array().unwrap();
        assert!(streams.iter().all(|stream| stream["codec_type"] == "audio"));
    }
}

#[expect(
    clippy::panic,
    reason = "unexpected worker terminal frames must fail this integration test"
)]
async fn synthesize_through_worker(request: &TranscodeAudioRequest) -> TranscodeAudioResult {
    let mut worker = tokio::process::Command::new(env!("CARGO_BIN_EXE_voom-ffmpeg-worker"))
        .env("VOOM_WORKER_ID", "737")
        .env("VOOM_WORKER_EPOCH", "1")
        .env("VOOM_WORKER_SECRET", "generated-fixture-test-secret")
        .env("VOOM_WORKER_BIND", "127.0.0.1:0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(worker.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(
        voom_test_support::launcher::WORKER_PREFLIGHT_TIMEOUT,
        lines.next_line(),
    )
    .await
    .expect("worker readiness exceeded WORKER_PREFLIGHT_TIMEOUT")
    .unwrap()
    .unwrap();
    let bound = voom_worker_protocol::LocalWorkerBound::parse(&ready)
        .expect("worker readiness")
        .addr;
    let credentials = WorkerCredentials {
        worker_id: voom_core::WorkerId(737),
        worker_epoch: 1,
        secret: "generated-fixture-test-secret".to_owned().into(),
    };
    let mut dispatch = HttpClient::new(bound)
        .dispatch(
            &credentials,
            "synthesis-737",
            OperationRequest {
                operation: OperationKind::TranscodeAudio,
                lease_id: voom_core::LeaseId(737),
                payload: serde_json::to_value(request).unwrap(),
                heartbeat_deadline_ms: 1000,
                progress_idle_deadline_ms: 30000,
            },
        )
        .await
        .unwrap();
    let result = tokio::time::timeout(
        voom_test_support::launcher::AUDIO_OPERATION_TIMEOUT,
        async {
            loop {
                match dispatch.frames.next_frame().await.unwrap() {
                    NdjsonOutcome::Frame(_) => {}
                    NdjsonOutcome::Terminated(ProgressFrame::Result { payload, .. }) => {
                        break serde_json::from_value(payload).unwrap();
                    }
                    other => panic!("synthesis failed: {other:?}"),
                }
            }
        },
    )
    .await
    .expect("worker operation exceeded AUDIO_OPERATION_TIMEOUT");
    drop(worker.stdin.take());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), worker.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    result
}

#[expect(
    clippy::print_stderr,
    reason = "retain physical probe and returned facts for generated-media proof"
)]
fn assert_synthesized_audio_file(
    ffprobe: &Path,
    output: &Path,
    source_default: bool,
    result: &TranscodeAudioResult,
) {
    let probe = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=index,codec_type,codec_name,channels:stream_disposition:stream_tags",
            "-of",
            "json",
        ])
        .arg(output)
        .output()
        .expect("ffprobe synthesized media failed to start");
    assert!(probe.status.success());
    let payload: serde_json::Value =
        serde_json::from_slice(&probe.stdout).expect("ffprobe emitted invalid JSON");
    eprintln!("generated synthesis physical ffprobe facts: {payload}");
    eprintln!(
        "worker synthesis returned facts: {:?}",
        result.selected_output_streams
    );
    let streams = payload["streams"].as_array().unwrap();
    let kinds = streams
        .iter()
        .map(|stream| stream["codec_type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["audio", "audio", "subtitle", "attachment"]);
    assert_eq!(streams[0]["codec_name"], "eac3");
    assert_eq!(streams[0]["channels"], 6);
    assert_eq!(streams[1]["codec_name"], "aac");
    assert_eq!(streams[1]["channels"], 2);
    assert_eq!(
        streams[0]["disposition"]["default"],
        u8::from(source_default),
        "EAC3 default selection stays unchanged"
    );
    assert_eq!(
        streams[1]["disposition"]["default"], 0,
        "AAC companion must not compete with EAC3"
    );
    for stream in &streams[..2] {
        assert_eq!(stream["disposition"]["forced"], 1);
        assert_eq!(stream["disposition"]["comment"], 1);
    }
    assert_eq!(streams[1]["tags"]["language"], "eng");
    assert_eq!(streams[1]["tags"]["title"], "Main");
    assert_eq!(
        result.selected_output_streams[0].default,
        Some(false),
        "returned facts must match the physical file"
    );
}

#[tokio::test]
async fn dolby_real_worker_preserves_channels_and_synthesizes_surround() {
    let preflight = preflight_from_process_env().unwrap();
    run_concurrently(
        [
            ("ac3", "mono", 1, false, 1, "96000"),
            ("ac3", "stereo", 2, false, 2, "192000"),
            ("ac3", "5.1", 6, false, 6, "576000"),
            ("ac3", "7.1", 8, true, 6, "576000"),
            ("eac3", "mono", 1, false, 1, "96000"),
            ("eac3", "stereo", 2, false, 2, "192000"),
            ("eac3", "3.0", 3, false, 3, "288000"),
            ("eac3", "4.0", 4, false, 4, "384000"),
            ("eac3", "5.0", 5, false, 5, "480000"),
            ("eac3", "5.1", 6, false, 6, "576000"),
            ("eac3", "7.1", 8, true, 6, "576000"),
        ],
        |case| {
            let preflight = preflight.clone();
            async move { verify_dolby_case(&preflight, case).await }
        },
    )
    .await;
}

/// (codec, source layout, source channels, synthesis, expected channels, bitrate)
type DolbyCase = (&'static str, &'static str, u64, bool, u64, &'static str);

#[expect(
    clippy::too_many_lines,
    reason = "one generated-media case keeps source and output preservation assertions together"
)]
async fn verify_dolby_case(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    (codec, layout, channels, synthesis, expected_channels, bitrate): DolbyCase,
) {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("ac3.mkv");
    let generated = tokio::process::Command::new(&preflight.ffmpeg_path)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=size=16x16:rate=10",
            "-f",
            "lavfi",
            "-i",
            &format!("anullsrc=r=48000:cl={layout}"),
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "0.2",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-c:v",
            "ffv1",
            "-c:a",
            "flac",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:0",
            "title=Main",
            "-disposition:a:0",
            "default+forced+comment",
            "-metadata",
            "title=AC-3 source",
            "-metadata:s:a:1",
            "language=jpn",
            "-disposition:a:1",
            "0",
        ])
        .arg(&input)
        .output()
        .await
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let expected = audio_expected(&input).await;
    let request = TranscodeAudioRequest {
        tag: None,
        input: TranscodeAudioInput {
            path: input.to_string_lossy().into_owned(),
            expected: expected.clone(),
        },
        output: TranscodeAudioOutput {
            staging_root: dir.path().to_string_lossy().into_owned(),
            path: output.to_string_lossy().into_owned(),
            container: "mkv".to_owned(),
            overwrite: false,
        },
        selection: TranscodeAudioSelection {
            selected_streams: vec![AudioStreamRef {
                snapshot_stream_id: "ac3-selected".to_owned(),
                provider_stream_index: 1,
            }],
        },
        audio: TranscodeAudioSettings {
            lossless: None,
            compatibility: None,
            target_codec: codec.to_owned(),
            profile: AUDIO_PROFILE_DEFAULT.to_owned(),
            add_track: synthesis,
            target_channels: synthesis.then_some(expected_channels),
        },
    };
    if synthesis {
        let mut ordinary = request.clone();
        ordinary.audio.add_track = false;
        ordinary.audio.target_channels = None;
        ordinary.output.path = dir
            .path()
            .join("rejected.mkv")
            .to_string_lossy()
            .into_owned();
        let error = handle_transcode_audio(&ordinary, &ffmpeg_config(preflight))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("AC-3"), "{error}");
        assert!(!Path::new(&ordinary.output.path).exists());
    }
    let result = synthesize_through_worker(&request).await;
    assert_eq!(
        audio_expected(&input).await,
        expected,
        "source must remain immutable"
    );
    assert_eq!(result.selected_snapshot_stream_ids, ["ac3-selected"]);
    assert_eq!(
        result.selected_output_streams[0].channels,
        Some(expected_channels)
    );
    let mut physical: Vec<serde_json::Value> = Vec::new();
    for path in [&input, &output] {
        let probe = tokio::process::Command::new(&preflight.ffprobe_path)
            .args([
                "-v",
                "error",
                "-show_entries",
                concat!(
                    "stream=index,codec_name,channels,channel_layout,bit_rate",
                    ":stream_disposition:stream_tags:format_tags",
                    ":packet=stream_index,data_hash",
                ),
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        physical.push(serde_json::from_slice(&probe.stdout).unwrap());
    }
    let streams = physical[1]["streams"].as_array().unwrap();
    let selected_index = if synthesis { 3 } else { 1 };
    let selected = &streams[selected_index];
    assert_eq!(
        result.selected_output_streams[0].output_provider_stream_index,
        u32::try_from(selected_index).unwrap()
    );
    assert_eq!(physical[1]["format"]["tags"]["title"], "AC-3 source");
    assert_eq!(selected["codec_name"], codec);
    assert_eq!(selected["channels"], expected_channels);
    assert_eq!(selected["bit_rate"], bitrate);
    assert_eq!(
        selected["channel_layout"],
        match expected_channels {
            1 => "mono",
            2 => "stereo",
            3 => "3.0",
            4 => "4.0",
            5 => "5.0(side)",
            _ => "5.1(side)",
        }
    );
    assert_eq!(selected["tags"]["language"], "eng");
    assert_eq!(selected["tags"]["title"], "Main");
    assert_eq!(selected["disposition"]["forced"], 1);
    assert_eq!(selected["disposition"]["comment"], 1);
    assert_eq!(selected["disposition"]["default"], u8::from(!synthesis));
    assert_eq!(streams.len(), if synthesis { 4 } else { 3 });
    assert_eq!(streams[0]["codec_name"], "ffv1");
    assert_eq!(streams[2]["codec_name"], "flac");
    assert_eq!(streams[2]["tags"]["language"], "jpn");
    assert_eq!(streams[2]["disposition"]["default"], 0);
    if synthesis {
        assert_eq!(streams[1]["codec_name"], "flac");
        assert_eq!(streams[1]["channels"], channels);
        assert_eq!(streams[1]["disposition"]["default"], 1);
        assert_eq!(streams[1]["disposition"]["forced"], 1);
        assert_eq!(streams[1]["disposition"]["comment"], 1);
        assert_eq!(streams[1]["tags"]["language"], "eng");
        assert_eq!(streams[1]["tags"]["title"], "Main");
    }
    for index in if synthesis { vec![0, 1, 2] } else { vec![0, 2] } {
        let hashes: Vec<Vec<&serde_json::Value>> = physical
            .iter()
            .map(|probe| {
                probe["packets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|packet| packet["stream_index"] == index)
                    .map(|packet| &packet["data_hash"])
                    .collect()
            })
            .collect();
        assert!(!hashes[0].is_empty());
        assert_eq!(
            hashes[0], hashes[1],
            "copied stream {index} payloads must survive"
        );
    }
}

async fn flac_command(command: &mut tokio::process::Command) -> std::process::Output {
    command.env("VOOM_MEDIA_CALLER_PID", std::process::id().to_string());
    let output = tokio::time::timeout(
        voom_test_support::launcher::LAUNCHER_COMMAND_TIMEOUT,
        command.kill_on_drop(true).output(),
    )
    .await
    .expect("generated FLAC command exceeded LAUNCHER_COMMAND_TIMEOUT")
    .expect("required media tool missing");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

async fn generate_flac_source(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    path: &Path,
    layout: &str,
    bits: u8,
    rate: u32,
) {
    let channels = match layout {
        "mono" => 1,
        "stereo" => 2,
        "7.1" => 8,
        _ => 6,
    };
    let expression = (0..channels)
        .map(|n| format!("0.05*sin(2*PI*{}*t)", 200 + n * 100))
        .collect::<Vec<_>>()
        .join("|");
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=16x16:rate=10",
                "-f",
                "lavfi",
                "-i",
                &format!("aevalsrc={expression}:s={rate}:c={layout}"),
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "0.1",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-c:v",
                "ffv1",
                "-c:a",
                "flac",
                // Whole 10 ms frames keep this positive fixture safe on native muxers.
                "-frame_size:a:0",
                &(rate / 100).to_string(),
                "-frame_size:a:1",
                "480",
                "-sample_fmt:a:0",
                if bits == 16 { "s16" } else { "s32" },
                "-bits_per_raw_sample:a:0",
                &bits.to_string(),
                "-metadata:s:a:0",
                "language=eng",
                "-metadata:s:a:0",
                "title=Main",
                "-metadata:s:a:0",
                "fixture_user_note=preserve custom metadata",
                "-disposition:a:0",
                "default+forced+comment+hearing_impaired+visual_impaired",
                "-metadata:s:a:1",
                "language=jpn",
                "-metadata:s:a:1",
                "fixture_user_note=preserve copied metadata",
                "-disposition:a:1",
                "0",
                "-metadata",
                "title=FLAC source",
            ])
            .arg(path),
    )
    .await;
}

async fn lossless_request(
    codec: &str,
    input: &Path,
    output: &Path,
    synthesis: Option<u64>,
) -> TranscodeAudioRequest {
    TranscodeAudioRequest {
        tag: None,
        input: TranscodeAudioInput {
            path: input.to_string_lossy().into_owned(),
            expected: audio_expected(input).await,
        },
        output: TranscodeAudioOutput {
            staging_root: output.parent().unwrap().to_string_lossy().into_owned(),
            path: output.to_string_lossy().into_owned(),
            container: "mkv".to_owned(),
            overwrite: false,
        },
        selection: TranscodeAudioSelection {
            selected_streams: vec![AudioStreamRef {
                snapshot_stream_id: "flac-selected".to_owned(),
                provider_stream_index: 1,
            }],
        },
        audio: TranscodeAudioSettings {
            lossless: None,
            compatibility: None,
            target_codec: codec.to_owned(),
            profile: AUDIO_PROFILE_DEFAULT.to_owned(),
            add_track: synthesis.is_some(),
            target_channels: synthesis,
        },
    }
}

async fn offset_pcm_fixture(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    input: &Path,
    codec: &str,
    offset: &str,
) -> PathBuf {
    if !codec.starts_with("pcm_") {
        return input.to_owned();
    }
    let shifted = input.with_file_name("shifted.mkv");
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error", "-copyts", "-i"])
            .arg(input)
            .args([
                "-map",
                "0",
                "-c",
                "copy",
                "-pcm_wavex",
                "1",
                "-output_ts_offset",
                offset,
                "-avoid_negative_ts",
                "disabled",
            ])
            .arg(&shifted),
    )
    .await;
    let probe = flac_physical_probe(&preflight.ffprobe_path, &shifted).await;
    let pts = probe["packets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|packet| packet["stream_index"] == 2)
        .unwrap()["pts"]
        .as_i64()
        .unwrap();
    assert!(if offset.starts_with('-') {
        pts < 0
    } else {
        pts > 0
    });
    shifted
}

async fn flac_physical_probe(ffprobe: &Path, path: &Path) -> serde_json::Value {
    let output = flac_command(
        tokio::process::Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_format",
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-of",
                "json",
            ])
            .arg(path),
    )
    .await;
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_lossless_preservation(
    codec: &str,
    before: &serde_json::Value,
    after: &serde_json::Value,
    synthesis: bool,
) {
    let streams = after["streams"].as_array().unwrap();
    let target = &streams[if synthesis { 3 } else { 1 }];
    assert_eq!(after["format"]["tags"]["title"], "FLAC source");
    assert_eq!(target["codec_name"], codec);
    assert_eq!(target["tags"]["language"], "eng");
    assert_eq!(target["tags"]["title"], "Main");
    assert_eq!(
        target["tags"]["FIXTURE_USER_NOTE"],
        "preserve custom metadata"
    );
    assert_eq!(target["disposition"]["default"], u8::from(!synthesis));
    assert_eq!(target["disposition"]["forced"], 1);
    assert_eq!(target["disposition"]["comment"], 1);
    let mut expected_disposition = before["streams"][1]["disposition"].clone();
    assert_eq!(expected_disposition["hearing_impaired"], 1);
    assert_eq!(expected_disposition["visual_impaired"], 1);
    expected_disposition["default"] = serde_json::json!(u8::from(!synthesis));
    assert_eq!(target["disposition"], expected_disposition);
    assert_eq!(streams.len(), if synthesis { 4 } else { 3 });
    for index in if synthesis { vec![0, 1, 2] } else { vec![0, 2] } {
        for field in ["codec_name", "tags", "disposition"] {
            let mut expected = before["streams"][index][field].clone();
            let mut actual = streams[index][field].clone();
            if field == "tags" && codec.starts_with("pcm_") {
                // #763's explicit operator decision permits only regenerated mux DURATION.
                expected.as_object_mut().unwrap().remove("DURATION");
                actual.as_object_mut().unwrap().remove("DURATION");
            }
            assert_eq!(expected, actual, "copied stream {index} {field}");
        }
        // Native codecs retain their existing payload check; #763 adds exact PCM timing.
        let fields = if codec.starts_with("pcm_") {
            &["data_hash", "pts", "dts", "duration"][..]
        } else {
            &["data_hash"][..]
        };
        let hashes: Vec<Vec<_>> = [before, after]
            .into_iter()
            .map(|probe| {
                probe["packets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|packet| packet["stream_index"] == index)
                    .map(|packet| {
                        fields
                            .iter()
                            .map(|field| &packet[*field])
                            .collect::<Vec<_>>()
                    })
                    .collect()
            })
            .collect();
        assert!(!hashes[0].is_empty());
        assert_eq!(hashes[0], hashes[1], "copied packet payloads {index}");
    }
}

/// Run independent generated-media cases concurrently. Every case owns its
/// temp dir and worker process. The bound caps this call's concurrent media
/// pipelines at `available_parallelism`, so the per-command launcher timeouts
/// stay reachable on small CI runners; it is per call, not shared across the
/// binary's concurrently running tests. `run` builds each case's future only
/// when it is spawned, and a panicking case is resumed with its original
/// message.
async fn run_concurrently<C, F>(cases: impl IntoIterator<Item = C>, run: impl Fn(C) -> F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(
        std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
    ));
    let mut running = tokio::task::JoinSet::new();
    for case in cases {
        let permits = std::sync::Arc::clone(&permits);
        let case = run(case);
        running.spawn(async move {
            let _permit = permits.acquire_owned().await.unwrap();
            case.await;
        });
    }
    while let Some(result) = running.join_next().await {
        if let Err(error) = result {
            std::panic::resume_unwind(error.into_panic());
        }
    }
}

#[tokio::test]
async fn lossless_real_worker_preserves_integer_samples_and_streams() {
    for codec in ["flac", "alac"] {
        verify_lossless_integer_samples(codec).await;
    }
}

async fn verify_lossless_integer_samples(codec: &'static str) {
    let preflight = preflight_from_process_env().unwrap();
    let layouts = if codec == "alac" {
        &["mono", "stereo", "5.1"][..]
    } else {
        &["mono", "stereo", "5.1", "5.1(side)", "7.1"][..]
    };
    let mut cases = Vec::new();
    for layout in layouts.iter().copied() {
        for bits in [16, 24] {
            if (codec == "pcm_s16le" && bits != 16) || (codec == "pcm_s24le" && bits != 24) {
                continue;
            }
            for rate in [44_100, 96_000] {
                cases.push((layout, bits, rate));
            }
        }
    }
    run_concurrently(cases, |(layout, bits, rate)| {
        let preflight = preflight.clone();
        async move { verify_lossless_integer_case(&preflight, codec, layout, bits, rate).await }
    })
    .await;
}

async fn verify_lossless_integer_case(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    codec: &str,
    layout: &str,
    bits: u8,
    rate: u32,
) {
    use voom_test_support::audio_samples::canonical_decoded_audio;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("encoded.mkv");
    generate_flac_source(preflight, &input, layout, bits, rate).await;
    let input = if rate == 44_100 && matches!(layout, "mono" | "stereo") {
        let offset = if layout == "mono" { "5" } else { "-0.05" };
        offset_pcm_fixture(preflight, &input, codec, offset).await
    } else {
        input
    };
    let request = lossless_request(codec, &input, &output, None).await;
    let result = synthesize_through_worker(&request).await;
    assert_eq!(
        audio_expected(&input).await,
        request.input.expected,
        "source bytes immutable"
    );
    assert_eq!(result.selected_snapshot_stream_ids, ["flac-selected"]);
    let reported = &result.selected_output_streams[0];
    assert_eq!(reported.sample_rate, Some(rate));
    assert_eq!(reported.bits_per_sample, Some(bits));
    assert_eq!(reported.channel_layout.as_deref(), Some(layout));
    assert_eq!(reported.output_provider_stream_index, 1);
    let source =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &input, 1)
            .await
            .unwrap();
    let actual =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &output, 1)
            .await
            .unwrap();
    source.compare_samples(&actual).unwrap();
    assert_eq!(source.facts, actual.facts);
    assert!(
        source.samples.iter().any(|byte| *byte != 0),
        "fixture cannot be silence"
    );
    let before = flac_physical_probe(&preflight.ffprobe_path, &input).await;
    let after = flac_physical_probe(&preflight.ffprobe_path, &output).await;
    assert_lossless_preservation(codec, &before, &after, false);
}

#[tokio::test]
async fn lossless_real_worker_downmix_preserves_originals() {
    for codec in ["flac", "alac"] {
        verify_lossless_downmix(codec).await;
    }
}

async fn verify_lossless_downmix(codec: &'static str) {
    let preflight = preflight_from_process_env().unwrap();
    run_concurrently(
        [("7.1", 24, 6), ("5.1(side)", 16, 2), ("stereo", 24, 1)],
        |(layout, bits, target)| {
            verify_lossless_downmix_case(preflight.clone(), codec, layout, bits, target)
        },
    )
    .await;
}

async fn verify_lossless_downmix_case(
    preflight: voom_ffmpeg_worker::FfmpegPreflight,
    codec: &'static str,
    layout: &'static str,
    bits: u8,
    target: u64,
) {
    use voom_test_support::audio_samples::canonical_decoded_audio;
    let bits = match codec {
        "pcm_s16le" => 16,
        "pcm_s24le" => 24,
        _ => bits,
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("downmix.mkv");
    let reference = dir.path().join("reference.mkv");
    generate_flac_source(&preflight, &input, layout, bits, 48_000).await;
    let offset = if layout == "7.1" { "5" } else { "-0.05" };
    let input = offset_pcm_fixture(&preflight, &input, codec, offset).await;
    let request = lossless_request(codec, &input, &output, Some(target)).await;
    let result = synthesize_through_worker(&request).await;
    assert_eq!(audio_expected(&input).await, request.input.expected);
    assert_eq!(result.selected_snapshot_stream_ids, ["flac-selected"]);
    assert_eq!(
        result.selected_output_streams[0].output_provider_stream_index,
        3
    );
    assert_eq!(result.selected_output_streams[0].default, Some(false));
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error", "-i"])
            .arg(&input)
            .args([
                "-map",
                "0:1",
                "-ac",
                &target.to_string(),
                "-c:a",
                codec,
                "-sample_fmt",
                match (codec, bits) {
                    ("alac", 16) => "s16p",
                    ("alac", _) => "s32p",
                    (_, 16) => "s16",
                    _ => "s32",
                },
                "-bits_per_raw_sample",
                &bits.to_string(),
            ])
            .args(if codec.starts_with("pcm_") {
                &["-pcm_wavex", "1"][..]
            } else {
                &[]
            })
            .arg(&reference),
    )
    .await;
    let expected = canonical_decoded_audio(
        &preflight.ffmpeg_path,
        &preflight.ffprobe_path,
        &reference,
        0,
    )
    .await
    .unwrap();
    let actual =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &output, 3)
            .await
            .unwrap();
    expected.compare_samples(&actual).unwrap();
    assert_eq!(actual.facts.channels, u32::try_from(target).unwrap());
    assert_eq!(actual.facts.bits_per_sample, bits);
    let source =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &input, 1)
            .await
            .unwrap();
    let retained =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &output, 1)
            .await
            .unwrap();
    source.compare_samples(&retained).unwrap();
    assert!(
        source.compare_samples(&actual).is_err(),
        "downmix is a transform, not archival equality"
    );
    let before = flac_physical_probe(&preflight.ffprobe_path, &input).await;
    let after = flac_physical_probe(&preflight.ffprobe_path, &output).await;
    assert_lossless_preservation(codec, &before, &after, true);
    let config = ffmpeg_config(&preflight);
    for target in [0, 3, 8] {
        let mut invalid = lossless_request(
            codec,
            &input,
            &dir.path().join("rejected.mkv"),
            Some(target),
        )
        .await;
        invalid.audio.target_channels = Some(target);
        assert!(handle_transcode_audio(&invalid, &config).await.is_err());
        assert!(!Path::new(&invalid.output.path).exists());
    }
}

#[tokio::test]
async fn lossless_integer_wave_converts_to_mkv() {
    for codec in ["flac", "alac"] {
        verify_lossless_wave(codec).await;
    }
}

async fn verify_lossless_wave(codec: &str) {
    use voom_test_support::audio_samples::canonical_decoded_audio;
    let preflight = preflight_from_process_env().unwrap();
    let dir = tempfile::tempdir().unwrap();
    for bits in [16_u16, 24] {
        if codec == "pcm_s16le" && bits == 24 {
            continue;
        }
        let input = dir.path().join(format!("source-{bits}.wav"));
        let output = dir.path().join(format!("flac-{bits}.mkv"));
        let limit = 1_i32 << (bits - 1);
        let samples: Vec<_> = [-limit, limit - 1, -1, 1, 0, 123, -123, 3]
            .into_iter()
            .cycle()
            .take(256)
            .collect();
        let data: Vec<_> = samples
            .iter()
            .flat_map(|value| value.to_le_bytes()[..usize::from(bits / 8)].to_vec())
            .collect();
        let mut fmt = Vec::new();
        for value in [0xfffe_u16, 2] {
            fmt.extend(value.to_le_bytes());
        }
        fmt.extend(48_000_u32.to_le_bytes());
        fmt.extend((48_000_u32 * 2 * u32::from(bits / 8)).to_le_bytes());
        for value in [2 * (bits / 8), bits, 22, bits] {
            fmt.extend(value.to_le_bytes());
        }
        fmt.extend(3_u32.to_le_bytes());
        fmt.extend([1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
        let mut body = b"WAVEfmt ".to_vec();
        body.extend(40_u32.to_le_bytes());
        body.extend(fmt);
        body.extend(b"data");
        body.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
        body.extend(data);
        let mut wave = b"RIFF".to_vec();
        wave.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
        wave.extend(body);
        tokio::fs::write(&input, wave).await.unwrap();
        let mut request = lossless_request(codec, &input, &output, None).await;
        request.selection.selected_streams[0].provider_stream_index = 0;
        let result = synthesize_through_worker(&request).await;
        assert_eq!(result.selected_output_streams[0].codec, codec);
        assert_eq!(audio_expected(&input).await, request.input.expected);
        let original =
            canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &input, 0)
                .await
                .unwrap();
        let actual =
            canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &output, 0)
                .await
                .unwrap();
        let expected: Vec<_> = samples
            .iter()
            .flat_map(|v| (v << (32 - bits)).to_le_bytes())
            .collect();
        assert_eq!(
            actual.samples, expected,
            "integer extremes and low bits must survive encoding"
        );
        original.compare_samples(&actual).unwrap();
        let floating = dir.path().join(format!("float-{bits}.wav"));
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(&input)
                .args(["-c:a", "pcm_f32le"])
                .arg(&floating),
        )
        .await;
        let mut invalid =
            lossless_request(codec, &floating, &dir.path().join("rejected.mkv"), None).await;
        invalid.selection.selected_streams[0].provider_stream_index = 0;
        let error = handle_transcode_audio(&invalid, &ffmpeg_config(&preflight))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("audio sample facts"), "{error}");
        assert!(!Path::new(&invalid.output.path).exists());
    }
}

#[tokio::test]
async fn lossless_real_worker_resolves_each_selected_stream() {
    for codec in ["flac", "alac"] {
        verify_lossless_selected_streams(codec).await;
    }
}

async fn verify_lossless_selected_streams(codec: &str) {
    use voom_test_support::audio_samples::canonical_decoded_audio;
    let preflight = preflight_from_process_env().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("flac.mkv");
    generate_flac_source(
        &preflight,
        &input,
        if codec == "alac" { "5.1" } else { "7.1" },
        if codec == "pcm_s16le" { 16 } else { 24 },
        96_000,
    )
    .await;
    let mut request = lossless_request(codec, &input, &output, None).await;
    request.selection.selected_streams.push(AudioStreamRef {
        snapshot_stream_id: "flac-second".to_owned(),
        provider_stream_index: 2,
    });
    let result = synthesize_through_worker(&request).await;
    assert_eq!(
        result.selected_snapshot_stream_ids,
        ["flac-selected", "flac-second"]
    );
    assert_eq!(result.selected_output_streams[0].sample_rate, Some(96_000));
    assert_eq!(
        result.selected_output_streams[0].bits_per_sample,
        Some(if codec == "pcm_s16le" { 16 } else { 24 })
    );
    assert_eq!(result.selected_output_streams[1].sample_rate, Some(48_000));
    assert_eq!(
        result.selected_output_streams[1].bits_per_sample,
        Some(if codec == "pcm_s24le" { 24 } else { 16 })
    );
    for index in [1, 2] {
        let source = canonical_decoded_audio(
            &preflight.ffmpeg_path,
            &preflight.ffprobe_path,
            &input,
            index,
        )
        .await
        .unwrap();
        let actual = canonical_decoded_audio(
            &preflight.ffmpeg_path,
            &preflight.ffprobe_path,
            &output,
            index,
        )
        .await
        .unwrap();
        source.compare_samples(&actual).unwrap();
        let mut expected_facts = source.facts;
        if codec == "pcm_s24le" {
            expected_facts.bits_per_sample = 24;
        }
        assert_eq!(expected_facts, actual.facts);
    }
    assert_eq!(audio_expected(&input).await, request.input.expected);
}

#[tokio::test]
async fn lossless_real_worker_explicit_precision_widening_preserves_samples() {
    for codec in ["flac", "alac"] {
        verify_lossless_widening(codec).await;
    }
}

async fn verify_lossless_widening(codec: &str) {
    use voom_test_support::audio_samples::canonical_decoded_audio;
    let preflight = preflight_from_process_env().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("wide.mkv");
    generate_flac_source(&preflight, &input, "stereo", 16, 48_000).await;
    let mut request = lossless_request(codec, &input, &output, None).await;
    request.audio.lossless = Some(voom_worker_protocol::LosslessAudioSettings {
        bits_per_sample: Some(24),
    });
    let result = synthesize_through_worker(&request).await;
    assert_eq!(result.selected_output_streams[0].bits_per_sample, Some(24));
    let source =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &input, 1)
            .await
            .unwrap();
    let actual =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &output, 1)
            .await
            .unwrap();
    assert_eq!(source.facts.bits_per_sample, 16);
    assert_eq!(actual.facts.bits_per_sample, 24);
    source.compare_samples(&actual).unwrap();
    assert_eq!(audio_expected(&input).await, request.input.expected);
}

#[tokio::test]
async fn lossless_preserves_accessibility_flags_without_default_forced_or_comment() {
    for codec in ["flac", "alac"] {
        verify_lossless_accessibility(codec).await;
    }
}

async fn verify_lossless_accessibility(codec: &str) {
    use voom_test_support::audio_samples::canonical_decoded_audio;
    let preflight = preflight_from_process_env().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let generated = dir.path().join("generated.mkv");
    let input = dir.path().join("source.mkv");
    let output = dir.path().join("flac.mkv");
    generate_flac_source(&preflight, &generated, "stereo", 16, 48_000).await;
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(&generated)
            .args([
                "-map",
                "0",
                "-c",
                "copy",
                "-c:a:0",
                "wavpack",
                "-sample_fmt:a:0",
                "s16p",
                "-disposition:a:0",
                "hearing_impaired+visual_impaired",
            ])
            .arg(&input),
    )
    .await;
    let request = lossless_request(codec, &input, &output, None).await;
    synthesize_through_worker(&request).await;
    let before = flac_physical_probe(&preflight.ffprobe_path, &input).await;
    let after = flac_physical_probe(&preflight.ffprobe_path, &output).await;
    assert_eq!(before["streams"][1]["codec_name"], "wavpack");
    assert_eq!(after["streams"][1]["codec_name"], codec);
    let expected = &before["streams"][1]["disposition"];
    for flag in ["default", "forced", "comment"] {
        assert_eq!(expected[flag], 0);
    }
    for flag in ["hearing_impaired", "visual_impaired"] {
        assert_eq!(expected[flag], 1);
    }
    assert_eq!(&after["streams"][1]["disposition"], expected);
    let source =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &input, 1)
            .await
            .unwrap();
    let actual =
        canonical_decoded_audio(&preflight.ffmpeg_path, &preflight.ffprobe_path, &output, 1)
            .await
            .unwrap();
    source.compare_samples(&actual).unwrap();
    assert_eq!(audio_expected(&input).await, request.input.expected);
}

#[tokio::test]
async fn alac_rejects_unsupported_archival_layouts_before_output() {
    let preflight = preflight_from_process_env().unwrap();
    for layout in ["5.1(side)", "7.1"] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.mkv");
        let output = dir.path().join("rejected.mkv");
        generate_flac_source(&preflight, &input, layout, 24, 48_000).await;
        let request = lossless_request("alac", &input, &output, None).await;
        let error = handle_transcode_audio(&request, &ffmpeg_config(&preflight))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ALAC requires"), "{error}");
        assert!(!output.exists());
        assert_eq!(audio_expected(&input).await, request.input.expected);
    }
}

#[tokio::test]
#[ignore = "requires project PCM container; explicitly run by just container-worker-check"]
async fn pcm_container_real_worker_archival_matrix() {
    assert!(preflight_from_process_env().unwrap().pcm_wavex);
    for codec in ["pcm_s16le", "pcm_s24le"] {
        verify_lossless_integer_samples(codec).await;
        verify_lossless_wave(codec).await;
        verify_lossless_selected_streams(codec).await;
        verify_lossless_accessibility(codec).await;
    }
    verify_lossless_widening("pcm_s24le").await;
}

#[tokio::test]
#[ignore = "requires project PCM container; explicitly run by just container-worker-check"]
async fn pcm_container_real_worker_explicit_downmix() {
    assert!(preflight_from_process_env().unwrap().pcm_wavex);
    for codec in ["pcm_s16le", "pcm_s24le"] {
        verify_lossless_downmix(codec).await;
    }
}

#[tokio::test]
#[ignore = "requires project PCM container; explicitly run by just container-worker-check"]
async fn pcm_container_rejects_reduction_and_conflicting_precision_before_output() {
    let preflight = preflight_from_process_env().unwrap();
    assert!(preflight.pcm_wavex);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    generate_flac_source(&preflight, &input, "5.1(side)", 24, 48_000).await;
    for (codec, precision) in [
        ("pcm_s16le", None),
        ("pcm_s16le", Some(24)),
        ("pcm_s24le", Some(16)),
    ] {
        let output = dir.path().join("rejected.mkv");
        let mut request = lossless_request(codec, &input, &output, None).await;
        request.audio.lossless = Some(voom_worker_protocol::LosslessAudioSettings {
            bits_per_sample: precision,
        });
        let error = handle_transcode_audio(&request, &ffmpeg_config(&preflight))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("precision"), "{error}");
        assert!(!output.exists());
        assert_eq!(audio_expected(&input).await, request.input.expected);
    }
}

#[tokio::test]
#[ignore = "requires project PCM container; explicitly run by just container-worker-check"]
async fn pcm_container_preserves_untouched_unknown_layout_stream() {
    let preflight = preflight_from_process_env().unwrap();
    assert!(preflight.pcm_wavex);
    let dir = tempfile::tempdir().unwrap();
    let generated = dir.path().join("generated.mkv");
    let input = dir.path().join("mixed.mkv");
    let output = dir.path().join("encoded.mkv");
    generate_flac_source(&preflight, &generated, "stereo", 24, 48_000).await;
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error", "-i"])
            .arg(&generated)
            .args(["-map", "0", "-c", "copy", "-c:a:1", "pcm_s16le"])
            .arg(&input),
    )
    .await;
    let before = flac_physical_probe(&preflight.ffprobe_path, &input).await;
    assert!(before["streams"][2]["channel_layout"].is_null());
    let request = lossless_request("pcm_s24le", &input, &output, None).await;
    synthesize_through_worker(&request).await;
    let after = flac_physical_probe(&preflight.ffprobe_path, &output).await;
    assert!(
        after["streams"][2]["channel_layout"].is_null(),
        "untouched unknown layout cannot become a guessed fact"
    );
    assert_lossless_preservation("pcm_s24le", &before, &after, false);
    assert_eq!(audio_expected(&input).await, request.input.expected);
}

#[tokio::test]
async fn pcm_without_a_stated_layout_becomes_dolby_audio() {
    let preflight = preflight_from_process_env().unwrap();
    for (channels, layout) in [(1, "mono"), (2, "stereo")] {
        let dir = tempfile::tempdir().unwrap();
        let generated = dir.path().join("generated.mkv");
        let input = dir.path().join("pcm.mkv");
        generate_flac_source(&preflight, &generated, layout, 24, 48_000).await;
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-v", "error", "-i"])
                .arg(&generated)
                .args(["-map", "0", "-c", "copy", "-c:a:0", "pcm_s16le"])
                .arg(&input),
        )
        .await;
        let source = flac_physical_probe(&preflight.ffprobe_path, &input).await;
        assert!(source["streams"][1]["channel_layout"].is_null());
        for codec in ["eac3", "ac3"] {
            let output = dir.path().join(format!("{codec}.mkv"));
            let request = lossless_request(codec, &input, &output, None).await;
            handle_transcode_audio(&request, &ffmpeg_config(&preflight))
                .await
                .unwrap();
            let after = flac_physical_probe(&preflight.ffprobe_path, &output).await;
            assert_eq!(after["streams"][1]["codec_name"], codec);
            assert_eq!(after["streams"][1]["channels"], channels);
            assert_eq!(after["streams"][1]["channel_layout"], layout);
        }
    }
}

/// Converts a silent WAV file whose original track is kept as a copy. Matroska rounds the packet
/// times to milliseconds, also on probes that hide its `BlockDuration`.
async fn convert_with_copied_wav(
    rate: u32,
    samples: u32,
) -> (
    Vec<serde_json::Value>,
    Result<TranscodeAudioResult, voom_ffmpeg_worker::handler::TranscodeAudioError>,
) {
    let preflight = voom_ffmpeg_worker::preflight_with_paths(
        &native_audio_tool("ffmpeg"),
        &native_audio_tool("ffprobe"),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.wav");
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg(format!("anullsrc=r={rate}:cl=stereo"))
            .args(["-af", &format!("atrim=end_sample={samples}")])
            .args(["-c:a", "pcm_s24le"])
            .arg(&input),
    )
    .await;
    let source = flac_physical_probe(&preflight.ffprobe_path, &input).await;
    let mut request =
        lossless_request("alac", &input, &dir.path().join("encoded.mkv"), Some(1)).await;
    request.selection.selected_streams[0].provider_stream_index = 0;
    let config = FfmpegConfig::new(
        preflight.ffmpeg_path,
        preflight.ffprobe_path,
        preflight.ffmpeg_version,
        DEFAULT_PROCESS_TIMEOUT,
    );
    let result = handle_transcode_audio(&request, &config).await;
    (source["packets"].as_array().unwrap().clone(), result)
}

#[tokio::test]
async fn copied_audio_timing_native_rejects_unsafe_output() {
    let (packets, result) = convert_with_copied_wav(44_100, 44_100).await;
    assert!(packets.len() > 1, "one packet alone is the last one");
    assert!(
        matches!(&result, Err(voom_ffmpeg_worker::handler::TranscodeAudioError::MalformedWorkerResult {
            message, ..
        }) if message.contains("copied audio preservation")),
        "changed copied packets must fail before a publishable worker result: {result:?}"
    );
}

#[tokio::test]
async fn copied_audio_may_end_with_another_packet_length() {
    // 700 samples last 14.58 ms, and the copy states 14 ms.
    let (packets, result) = convert_with_copied_wav(48_000, 700).await;
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0]["duration"], 700);
    result.unwrap();
}

#[tokio::test]
async fn copied_audio_probe_errors_reject_truncated_source() {
    let preflight = voom_ffmpeg_worker::preflight_with_paths(
        &native_audio_tool("ffmpeg"),
        &native_audio_tool("ffprobe"),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let generated = copied_audio_short_fixture(&preflight, dir.path()).await;
    let input = dir.path().join("truncated.mkv");
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error", "-i"])
            .arg(generated)
            .args(["-map", "0", "-c", "copy"])
            .arg(&input),
    )
    .await;
    let mut bytes = tokio::fs::read(&input).await.unwrap();
    bytes.truncate(bytes.len() - 20);
    // Mark the Segment size unknown, as in a live recording. A declared size
    // would be refused as incomplete before any packet is read.
    let segment_id = [0x18, 0x53, 0x80, 0x67];
    let id_at = bytes.windows(4).position(|id| id == segment_id).unwrap();
    let size = &mut bytes[id_at + 4..id_at + 12];
    assert_eq!(size[0], 0x01, "FFmpeg writes an 8-byte Segment size");
    size[1..].fill(0xff);
    tokio::fs::write(&input, bytes).await.unwrap();
    let probe = Command::new(&preflight.ffprobe_path)
        .args(["-v", "error", "-show_packets", "-of", "json"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "the error must have a zero exit status"
    );
    assert!(
        !probe.stderr.is_empty(),
        "the fixture must report a demux error"
    );
    let request = lossless_request("alac", &input, &dir.path().join("rejected.mkv"), None).await;
    let result = handle_transcode_audio(&request, &ffmpeg_config(&preflight)).await;
    assert!(
        matches!(&result, Err(voom_ffmpeg_worker::handler::TranscodeAudioError::MalformedWorkerResult {
            message, ..
        }) if message.contains("packet probe reported errors")),
        "errored packet observations must not authorize success: {result:?}"
    );
}

async fn copied_audio_short_fixture(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    directory: &Path,
) -> PathBuf {
    for (name, layout) in [("main", "stereo"), ("copied", "mono")] {
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("anullsrc=r=48000:cl={layout}"),
                    "-af",
                    "atrim=end_sample=700",
                    "-c:a",
                    "flac",
                    // Keep a short final frame rather than advertising it as the default.
                    "-frame_size",
                    "4608",
                ])
                .arg(directory.join(format!("{name}.flac"))),
        )
        .await;
    }
    let video = directory.join("video.mkv");
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=16x16:rate=10",
                "-frames:v",
                "1",
                "-c:v",
                "ffv1",
            ])
            .arg(&video),
    )
    .await;
    let input = directory.join("source.mkv");
    flac_command(
        tokio::process::Command::new("mkvmerge")
            .arg("-o")
            .arg(&input)
            .arg(video)
            .arg(directory.join("main.flac"))
            .arg(directory.join("copied.flac")),
    )
    .await;
    input
}

fn native_audio_tool(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("media tests require PATH"))
        .map(|directory| directory.join(name))
        .find(|path| path.is_file())
        .expect("required native FFmpeg/FFprobe missing from PATH")
}

#[tokio::test]
#[ignore = "requires project duration container; explicitly run by just container-worker-check"]
async fn pcm_container_copied_audio_timing() {
    let preflight = preflight_from_process_env().unwrap();
    assert!(
        preflight.audio_duration,
        "required duration-only Matroska capability missing"
    );
    let dir = tempfile::tempdir().unwrap();
    let input = copied_audio_short_fixture(&preflight, dir.path()).await;
    let before = flac_physical_probe(&preflight.ffprobe_path, &input).await;
    assert_eq!(
        before["packets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|packet| packet["stream_index"] == 2)
            .unwrap()["duration"],
        15,
        "project probe must observe the rounded short-packet sentinel"
    );
    let source_facts = audio_expected(&input).await;
    for codec in ["aac", "opus", "eac3", "ac3", "flac", "alac"] {
        for synthesis in [None, Some(1)] {
            let output = dir
                .path()
                .join(format!("{codec}-{}.mkv", synthesis.is_some()));
            let request = lossless_request(codec, &input, &output, synthesis).await;
            handle_transcode_audio(&request, &ffmpeg_config(&preflight))
                .await
                .unwrap();
            let after = flac_physical_probe(&preflight.ffprobe_path, &output).await;
            for index in if synthesis.is_some() {
                vec![1, 2]
            } else {
                vec![2]
            } {
                assert_eq!(
                    before["streams"][index]["time_base"],
                    after["streams"][index]["time_base"]
                );
                let tuples: Vec<Vec<_>> = [&before, &after]
                    .into_iter()
                    .map(|probe| {
                        probe["packets"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|packet| packet["stream_index"] == index)
                            .map(|packet| {
                                ["data_hash", "pts", "dts", "duration"]
                                    .map(|field| packet[field].clone())
                            })
                            .collect()
                    })
                    .collect();
                assert!(!tuples[0].is_empty());
                assert_eq!(
                    tuples[0], tuples[1],
                    "{codec} synthesis={synthesis:?} original={index}"
                );
            }
            assert_eq!(source_facts, audio_expected(&input).await);
        }
    }
}

async fn cover_art_fixture(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    dir: &Path,
    codecs: &[&str],
    generic_attachment: bool,
    container: &str,
) -> (PathBuf, Vec<Vec<u8>>) {
    let base = dir.join("base.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &base);
    cover_art_fixture_from(preflight, dir, &base, codecs, generic_attachment, container).await
}

async fn cover_art_fixture_from(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    dir: &Path,
    base: &Path,
    codecs: &[&str],
    generic_attachment: bool,
    container: &str,
) -> (PathBuf, Vec<Vec<u8>>) {
    let mut images = Vec::new();
    let mut originals = Vec::new();
    for (ordinal, codec) in codecs.iter().enumerate() {
        let (extension, mime) = match *codec {
            "mjpeg" => ("jpg", "image/jpeg"),
            "png" => ("png", "image/png"),
            "gif" => ("gif", "image/gif"),
            "tiff" => ("tiff", "image/tiff"),
            _ => unreachable!(),
        };
        let image = dir.join(format!("cover-{ordinal}.{extension}"));
        let mut command = tokio::process::Command::new(&preflight.ffmpeg_path);
        command.args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=16x16:rate=2",
        ]);
        command.args(if *codec == "gif" {
            ["-t", "1"]
        } else {
            ["-frames:v", "1"]
        });
        flac_command(command.args(["-c:v", codec, "-threads", "1"]).arg(&image)).await;
        originals.push(std::fs::read(&image).unwrap());
        images.push((image, mime));
    }
    let source = dir.join("source.mkv");
    let mut command = tokio::process::Command::new(&preflight.ffmpeg_path);
    command
        .args(["-v", "error", "-i"])
        .arg(base)
        .args(["-map", "0", "-c", "copy"]);
    if generic_attachment {
        let font = dir.join("font.ttf");
        std::fs::write(&font, b"opaque attachment fixture").unwrap();
        command.arg("-attach").arg(font).args([
            "-metadata:s:t:0",
            "filename=font.ttf",
            "-metadata:s:t:0",
            "mimetype=application/x-truetype-font",
        ]);
    }
    for (ordinal, (image, mime)) in images.iter().enumerate() {
        let attachment = ordinal + usize::from(generic_attachment);
        command
            .arg("-attach")
            .arg(image)
            .arg(format!("-metadata:s:t:{attachment}"))
            .arg(format!(
                "filename={}",
                image.file_name().unwrap().to_str().unwrap()
            ))
            .arg(format!("-metadata:s:t:{attachment}"))
            .arg(format!("mimetype={mime}"))
            .arg(format!("-metadata:s:t:{attachment}"))
            .arg(format!("title=Cover {ordinal}"))
            .arg(format!("-metadata:s:t:{attachment}"))
            .arg("language=ger");
    }
    flac_command(command.arg(&source)).await;
    if container == "mkv" {
        return (source, originals);
    }
    let mp4 = dir.join("source.mp4");
    let mut command = tokio::process::Command::new(&preflight.ffmpeg_path);
    command
        .args(["-v", "error", "-i"])
        .arg(source)
        .args(["-map", "0:V:0", "-c", "copy"]);
    for ordinal in 0..codecs.len() {
        command
            .args(["-map", &format!("0:{}", ordinal + 1)])
            .arg(format!("-disposition:v:{}", ordinal + 1))
            .arg("attached_pic");
    }
    flac_command(command.arg(&mp4)).await;
    (mp4, originals)
}

#[tokio::test]
async fn cover_art_transcode_preserves_generated_images() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    run_concurrently(
        [
            ("mkv", "mkv", vec!["mjpeg", "png", "gif", "tiff"], true),
            ("mkv", "mp4", vec!["mjpeg", "png"], false),
            ("mp4", "mkv", vec!["mjpeg", "png"], false),
            ("mp4", "mp4", vec!["mjpeg", "png"], false),
        ],
        |(source_container, target, codecs, generic)| {
            let preflight = preflight.clone();
            let config = config.clone();
            async move {
                let dir = tempfile::tempdir().unwrap();
                let (input, originals) =
                    cover_art_fixture(&preflight, dir.path(), &codecs, generic, source_container)
                        .await;
                let output = dir.path().join(format!("output.{target}"));
                let mut profile = TranscodeVideoProfile::default_hevc();
                profile.preset = Some("ultrafast".to_owned());
                profile.pixel_format = Some("yuv420p".to_owned());
                profile.max_width = Some(32);
                let request = with_real_expected(
                    basic_request(&input, &output, dir.path(), target, "hevc", profile),
                    &input,
                )
                .await;
                let result = convert(&request, &config).await.unwrap();
                assert_eq!(result.output_video_codec, "hevc");
                assert_eq!((result.output_width, result.output_height), (32, 32));
                assert_eq!(
                    result.input_pre.content_hash,
                    result.input_post.content_hash
                );
                let probe =
                    assert_cover_art_output(&preflight, &output, &originals, &codecs, generic)
                        .await;
                if target == "mkv" {
                    let covers: Vec<_> = probe["streams"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|stream| stream["disposition"]["attached_pic"] == 1)
                        .collect();
                    for (ordinal, (cover, (extension, mime))) in covers
                        .iter()
                        .zip([
                            ("jpg", "image/jpeg"),
                            ("png", "image/png"),
                            ("gif", "image/gif"),
                            ("tiff", "image/tiff"),
                        ])
                        .enumerate()
                    {
                        let index = ordinal + usize::from(source_container == "mp4");
                        assert_eq!(
                            cover["tags"]["filename"],
                            format!("cover-{index}.{extension}")
                        );
                        assert_eq!(cover["tags"]["mimetype"], mime);
                        if source_container == "mkv" {
                            assert_eq!(cover["tags"]["title"], format!("Cover {ordinal}"));
                        }
                    }
                }
                let copied = dir.path().join(format!("copied.{target}"));
                let mut request = with_real_expected(
                    basic_request(
                        &output,
                        &copied,
                        dir.path(),
                        target,
                        "hevc",
                        TranscodeVideoProfile::default_hevc(),
                    ),
                    &output,
                )
                .await;
                request.copy_video = true;
                assert!(convert(&request, &config).await.unwrap().copied_video);
                assert_cover_art_output(&preflight, &copied, &originals, &codecs, generic).await;
            }
        },
    )
    .await;
}

async fn cover_audio_request(
    case: &str,
    input: &Path,
    output: &Path,
    streams: usize,
) -> TranscodeAudioRequest {
    let channels = match case {
        "convert" => None,
        "companion" => Some(1),
        _ => Some(2),
    };
    let mut request = lossless_request("aac", input, output, channels).await;
    if case == "compatibility" {
        request.audio.compatibility = Some(AudioCompatibilitySettings {
            retained_streams: (0..u32::try_from(streams).unwrap())
                .map(|index| CompatibilityStreamIdentity {
                    snapshot_stream_id: format!("stream-{index}"),
                    provider_stream_index: index,
                })
                .collect(),
            source_snapshot_stream_id: "stream-1".to_owned(),
            source_channels: 2,
            source_channel_layout: "stereo".to_owned(),
            target_channel_layout: "stereo".to_owned(),
        });
    }
    request
}

/// Issue #1335: an audio step wrote covers as ordinary video tracks, or failed beside a font.
#[tokio::test]
async fn audio_steps_keep_covers_and_fonts() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let codecs = ["mjpeg", "png", "gif", "tiff"];
    for generic in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("with-audio.mkv");
        generate_flac_source(&preflight, &base, "stereo", 16, 48_000).await;
        let (input, originals) =
            cover_art_fixture_from(&preflight, dir.path(), &base, &codecs, generic, "mkv").await;
        let before = flac_physical_probe(&preflight.ffprobe_path, &input).await;
        let source = before["streams"].as_array().unwrap();
        for case in ["convert", "companion", "compatibility"] {
            let output = dir.path().join(format!("{case}.mkv"));
            let request = cover_audio_request(case, &input, &output, source.len()).await;
            handle_transcode_audio(&request, &config).await.unwrap();
            let after =
                assert_cover_art_output(&preflight, &output, &originals, &codecs, generic).await;
            let streams = after["streams"].as_array().unwrap();
            assert_eq!(streams.len(), source.len() + usize::from(case != "convert"));
            let attached = |streams: &[serde_json::Value]| -> Vec<_> {
                streams
                    .iter()
                    .filter(|stream| !stream["tags"]["filename"].is_null())
                    .map(|stream| {
                        ["filename", "mimetype", "title", "LANGUAGE"]
                            .map(|tag| stream["tags"][tag].clone())
                    })
                    .collect()
            };
            assert_eq!(attached(streams), attached(source), "{case}");
            assert_eq!(attached(source).len(), codecs.len() + usize::from(generic));
            assert_eq!(attached(source)[usize::from(generic)][3], "ger");
        }
        assert!(
            !std::fs::read_dir(dir.path()).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("voom-")),
            "temporary cover files must be removed"
        );
    }
}

/// An MP4 file with a video, a stereo track and covers, which have no file name or type there.
async fn mp4_audio_cover_fixture(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    dir: &Path,
    images: &[&str],
) -> (PathBuf, Vec<Vec<u8>>) {
    let input = dir.join("source.mp4");
    let mut command = tokio::process::Command::new(&preflight.ffmpeg_path);
    command
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=64x64:rate=10:duration=1")
        // Whole 32 ms frames that start at zero: stock FFmpeg copies them exactly.
        .args(["-f", "lavfi", "-i"])
        .arg("anullsrc=cl=stereo:r=48000,atrim=end_sample=48896");
    let mut originals = Vec::new();
    for image in images {
        let path = dir.join(image);
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .args(["testsrc=size=16x16:rate=2", "-frames:v", "1"])
                .arg(&path),
        )
        .await;
        originals.push(std::fs::read(&path).unwrap());
        command.arg("-i").arg(path);
    }
    for index in 0..images.len() + 2 {
        command.args(["-map", &index.to_string()]);
    }
    command.args(["-c:v", "copy", "-c:v:0", "libx264", "-bf", "0"]);
    command.args(["-c:a", "eac3", "-use_editlist", "0"]);
    for ordinal in 1..=images.len() {
        command.args([&format!("-disposition:v:{ordinal}"), "attached_pic"]);
    }
    flac_command(command.arg(&input)).await;
    (input, originals)
}

#[tokio::test]
async fn audio_steps_keep_mp4_covers_and_refuse_a_format_matroska_lacks() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let (input, originals) =
        mp4_audio_cover_fixture(&preflight, dir.path(), &["a.png", "b.jpg"]).await;
    let refused = tempfile::tempdir().unwrap();
    let (bitmap, _) = mp4_audio_cover_fixture(&preflight, refused.path(), &["a.bmp"]).await;
    for case in ["convert", "companion", "compatibility"] {
        let output = dir.path().join(format!("{case}.mkv"));
        let request = cover_audio_request(case, &input, &output, 4).await;
        handle_transcode_audio(&request, &config).await.unwrap();
        assert_cover_art_output(&preflight, &output, &originals, &["png", "mjpeg"], false).await;

        let output = refused.path().join(format!("{case}.mkv"));
        let request = cover_audio_request(case, &bitmap, &output, 3).await;
        let error = handle_transcode_audio(&request, &config).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("mkv cannot preserve cover art codec `bmp`"),
            "{error}"
        );
        assert!(!output.exists());
    }
}

#[tokio::test]
async fn cover_art_rejects_unsupported_before_output() {
    let preflight = preflight_from_process_env().unwrap();
    for (codecs, generic) in [(vec!["gif"], false), (vec!["mjpeg"], true)] {
        let dir = tempfile::tempdir().unwrap();
        let (input, _) = cover_art_fixture(&preflight, dir.path(), &codecs, generic, "mkv").await;
        let output = dir.path().join("output.mp4");
        let request = with_real_expected(
            basic_request(
                &input,
                &output,
                dir.path(),
                "mp4",
                "hevc",
                TranscodeVideoProfile::default_hevc(),
            ),
            &input,
        )
        .await;
        let error = handle_transcode_video(&request, &ffmpeg_config(&preflight))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("cover art") || error.to_string().contains("attachments"),
            "{error}"
        );
        assert!(!output.exists());
    }
}

#[tokio::test]
async fn cover_art_rejects_genuine_multi_video() {
    let preflight = preflight_from_process_env().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (input, _) = cover_art_fixture(&preflight, dir.path(), &["mjpeg"], false, "mkv").await;
    let multiple = dir.path().join("multiple.mkv");
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error", "-i"])
            .arg(input)
            .args(["-map", "0:V", "-map", "0:V", "-c", "copy", "-attach"])
            .arg(dir.path().join("cover-0.jpg"))
            .args([
                "-metadata:s:t",
                "filename=cover.jpg",
                "-metadata:s:t",
                "mimetype=image/jpeg",
            ])
            .arg(&multiple),
    )
    .await;
    let output = dir.path().join("output.mkv");
    let request = with_real_expected(
        basic_request(
            &multiple,
            &output,
            dir.path(),
            "mkv",
            "hevc",
            TranscodeVideoProfile::default_hevc(),
        ),
        &multiple,
    )
    .await;
    let error = handle_transcode_video(&request, &ffmpeg_config(&preflight))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("exactly one"), "{error}");
    assert!(!output.exists());
}

async fn assert_cover_art_output(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    output: &Path,
    originals: &[Vec<u8>],
    codecs: &[&str],
    generic: bool,
) -> serde_json::Value {
    let probe = flac_physical_probe(&preflight.ffprobe_path, output).await;
    let streams = probe["streams"].as_array().unwrap();
    let covers: Vec<_> = streams
        .iter()
        .filter(|stream| stream["disposition"]["attached_pic"] == 1)
        .collect();
    assert_eq!(covers.len(), originals.len());
    assert_eq!(
        streams
            .iter()
            .filter(|stream| stream["codec_type"] == "attachment")
            .count(),
        usize::from(generic)
    );
    for (ordinal, (cover, original)) in covers.iter().zip(originals).enumerate() {
        assert_eq!(cover["codec_name"], codecs[ordinal]);
        assert_eq!(cover["width"], 16);
        let extracted = output.with_file_name(format!(
            "{}.cover-{ordinal}.bin",
            output.file_name().unwrap().to_str().unwrap()
        ));
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-v", "error", "-i"])
                .arg(output)
                .args([
                    "-map",
                    &format!("0:{}", cover["index"]),
                    "-c",
                    "copy",
                    "-frames:v",
                    "1",
                    "-f",
                    "data",
                ])
                .arg(&extracted),
        )
        .await;
        assert_eq!(
            &std::fs::read(extracted).unwrap(),
            original,
            "cover codec {}",
            codecs[ordinal]
        );
    }
    probe
}

#[tokio::test]
async fn eac3_real_worker_blocks_unsupported_layouts() {
    let preflight = preflight_from_process_env().unwrap();
    for (layout, channels) in [("7.1", 8), ("6.0", 6)] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.mkv");
        let output = dir.path().join("rejected.mkv");
        let generated = Command::new(&preflight.ffmpeg_path)
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=16x16:rate=10",
                "-f",
                "lavfi",
                "-i",
                &format!("anullsrc=r=48000:cl={layout}"),
                "-t",
                "0.2",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c:v",
                "ffv1",
                "-c:a",
                "flac",
            ])
            .arg(&input)
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let physical = Command::new(&preflight.ffprobe_path)
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&input)
            .output()
            .unwrap();
        assert!(physical.status.success());
        let raw: serde_json::Value = serde_json::from_slice(&physical.stdout).unwrap();
        assert_eq!(raw["streams"][1]["channels"], channels);
        assert_eq!(raw["streams"][1]["channel_layout"], layout);
        let request = lossless_request("eac3", &input, &output, None).await;
        let error = handle_transcode_audio(&request, &ffmpeg_config(&preflight))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("E-AC-3"), "{layout}: {error}");
        assert!(
            !output.exists(),
            "unsupported {layout} must fail before encoding"
        );
        assert_eq!(audio_expected(&input).await, request.input.expected);
    }
}

/// Matroska with a `WebVTT` track between two SRT tracks, and a start time other than zero. `FFmpeg`
/// 8.0 prints an error for its Opus track, which is sound (#1358).
/// The sound is long enough that `FFprobe` reads the end only when it reads all packets.
/// The last SRT track holds the same cues, so it shows the timing `FFmpeg` gives a copied track.
async fn webvtt_fixture(preflight: &voom_ffmpeg_worker::FfmpegPreflight, dir: &Path) -> PathBuf {
    let video = dir.join("video.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &video);
    std::fs::write(
        dir.join("cues.vtt"),
        "WEBVTT\n\nSTYLE\n::cue { color: red }\n\nfirst\n\
         00:00:00.900 --> 00:00:01.400 line:0 position:20%\nCaf\u{e9} &amp; tea\n{second} \\Nine\n\n\
         00:00:01.500 --> 00:00:01.500\nnever shown\n\n\
         00:00:01.600 --> 00:00:01.900\n<v Ann>42\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("cues.srt"),
        "1\n00:00:00,900 --> 00:00:01,400\nCaf\u{e9} & tea\n{second} \\Nine\n\n\
         2\n00:00:01,600 --> 00:00:01,900\n42\n",
    )
    .unwrap();
    let audio = dir.join("audio.mkv");
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=duration=8"])
            .args(["-c:a", "libopus"])
            .arg(&audio),
    )
    .await;
    let input = dir.join("webvtt.mkv");
    flac_command(
        tokio::process::Command::new("mkvmerge")
            .arg("-q")
            .arg("-o")
            .arg(&input)
            .args(["--sync", "0:300"])
            .arg(&video)
            .args(["--sync", "0:300"])
            .arg(&audio)
            .args(["--default-track-flag", "0:0", "--language", "0:de"])
            .arg(dir.join("cues.srt"))
            .args([
                "--default-track-flag",
                "0:1",
                "--forced-display-flag",
                "0:1",
            ])
            .args(["--hearing-impaired-flag", "0:1"])
            .args(["--language", "0:fr", "--track-name", "0:Signs = Songs"])
            .arg(dir.join("cues.vtt"))
            .args(["--default-track-flag", "0:0", "--language", "0:en"])
            .arg(dir.join("cues.srt")),
    )
    .await;
    input
}

/// Issue #1438: `FFmpeg` marks the first track of a type as default when none is marked.
#[tokio::test]
async fn a_video_conversion_leaves_the_default_marks_alone() {
    let preflight = preflight_from_process_env().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cues = dir.path().join("cues.srt");
    std::fs::write(&cues, "1\n00:00:00,100 --> 00:00:00,400\nText\n").unwrap();
    // Video, two sound tracks and two subtitle tracks.
    for marks in [["0"; 5], ["default", "0", "0", "0", "default"]] {
        let name = marks.concat();
        let input = dir.path().join(format!("{name}.mkv"));
        let output = dir.path().join(format!("{name}-output.mkv"));
        let mut command = tokio::process::Command::new(&preflight.ffmpeg_path);
        command
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x64:rate=10:duration=0.5")
            .args(["-f", "lavfi", "-i", "anullsrc=cl=mono:r=48000:d=0.5", "-i"])
            .arg(&cues)
            .args([
                "-map", "0", "-map", "1", "-map", "1", "-map", "2", "-map", "2",
            ])
            .args(["-c:v", "libx264", "-c:a", "flac", "-c:s", "srt"]);
        for (index, mark) in marks.iter().enumerate() {
            command.args([&format!("-disposition:{index}"), *mark]);
        }
        flac_command(command.arg(&input)).await;
        let profile = TranscodeVideoProfile::default_hevc();
        let request = with_real_expected(
            basic_request(&input, &output, dir.path(), "mkv", "hevc", profile),
            &input,
        )
        .await;

        handle_transcode_video(&request, &ffmpeg_config(&preflight))
            .await
            .unwrap();

        let expected = marks.map(|mark| i64::from(mark == "default"));
        for path in [&input, &output] {
            let probe = flac_physical_probe(&preflight.ffprobe_path, path).await;
            let found: Vec<_> = probe["streams"]
                .as_array()
                .unwrap()
                .iter()
                .map(|stream| stream["disposition"]["default"].as_i64().unwrap())
                .collect();
            assert_eq!(found, expected, "{}", path.display());
        }
    }
}

/// Issue #1225: `FFmpeg` can neither copy nor decode a Matroska `WebVTT` track.
#[tokio::test]
async fn webvtt_subtitles_become_srt_with_their_cues_and_flags() {
    let preflight = preflight_from_process_env().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let input = webvtt_fixture(&preflight, dir.path()).await;
    let output = dir.path().join("output.mkv");
    let request = with_real_expected(
        basic_request(
            &input,
            &output,
            dir.path(),
            "mkv",
            "hevc",
            TranscodeVideoProfile::default_hevc(),
        ),
        &input,
    )
    .await;

    handle_transcode_video(&request, &ffmpeg_config(&preflight))
        .await
        .unwrap();

    let before = flac_physical_probe(&preflight.ffprobe_path, &input).await;
    assert_ne!(before["format"]["start_time"], "0.000000");
    let after = flac_physical_probe(&preflight.ffprobe_path, &output).await;
    let subtitles = |probe: &serde_json::Value| -> Vec<serde_json::Value> {
        probe["streams"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|stream| stream["codec_type"] == "subtitle")
            .cloned()
            .collect()
    };
    let (sources, results) = (subtitles(&before), subtitles(&after));
    assert_eq!(results.len(), 3);
    for (source, result) in sources.iter().zip(&results) {
        assert_eq!(result["codec_name"], "subrip");
        assert_eq!(result["disposition"], source["disposition"]);
        for tag in ["language", "title"] {
            assert_eq!(result["tags"][tag], source["tags"][tag]);
        }
    }
    assert_eq!(results[1]["disposition"]["default"], 1);
    assert_eq!(results[1]["disposition"]["forced"], 1);
    assert_eq!(results[1]["disposition"]["hearing_impaired"], 1);
    assert_eq!(results[1]["tags"]["title"], "Signs = Songs");

    let mut texts = Vec::new();
    for ordinal in [1, 2] {
        let srt = dir.path().join(format!("{ordinal}.srt"));
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args(["-map", &format!("0:s:{ordinal}"), "-c", "copy"])
                .arg(&srt),
        )
        .await;
        texts.push(std::fs::read_to_string(srt).unwrap().replace('\r', ""));
    }
    assert!(
        texts[0].contains("Caf\u{e9} & tea\n{second} \\Nine\n"),
        "{}",
        texts[0]
    );
    assert!(texts[0].contains("\n42\n"), "{}", texts[0]);
    assert_eq!(
        texts[0], texts[1],
        "timing or text differs from a copied track"
    );
    assert!(
        !std::fs::read_dir(dir.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("voom-")),
        "temporary subtitle files must be removed"
    );
}

/// An MP4 file with a video, an audio track and two text subtitle tracks.
async fn mp4_text_fixture(preflight: &voom_ffmpeg_worker::FfmpegPreflight, dir: &Path) -> PathBuf {
    let cues = dir.join("cues.srt");
    std::fs::write(
        &cues,
        "1\n00:00:00,200 --> 00:00:00,700\nCaf\u{e9} & <i>tea</i>\n",
    )
    .unwrap();
    let input = dir.join("source.mp4");
    flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x64:rate=10:duration=1",
            ])
            // Whole 32 ms frames that start at zero: stock FFmpeg copies them exactly.
            .args([
                "-f",
                "lavfi",
                "-i",
                "anullsrc=cl=stereo:r=48000,atrim=end_sample=48896",
            ])
            .arg("-i")
            .arg(&cues)
            .args(["-map", "0", "-map", "1", "-map", "2", "-map", "2"])
            .args(["-c:v", "libx264", "-bf", "0"])
            .args(["-c:a", "eac3", "-c:s", "mov_text"])
            .args(["-use_editlist", "0"])
            .args(["-metadata:s:v:0", "title=Main picture"])
            .args(["-metadata:s:a:0", "title=Commentary"])
            .args(["-metadata:s:s:0", "language=ger"])
            .args(["-metadata:s:s:1", "language=eng"])
            .args(["-metadata:s:s:1", "title=Signs & songs"])
            .args(["-disposition:s:0", "0"])
            .args(["-disposition:s:1", "default+forced"])
            .arg(&input),
    )
    .await;
    input
}

/// Checks both subtitle tracks and returns their text with its times, and their name.
async fn text_subtitles(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    path: &Path,
    codec: &str,
) -> Vec<(String, Option<String>)> {
    let probe = flac_physical_probe(&preflight.ffprobe_path, path).await;
    let subtitles: Vec<_> = probe["streams"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|stream| stream["codec_type"] == "subtitle")
        .collect();
    assert_eq!(subtitles.len(), 2);
    let mut texts = Vec::new();
    for (ordinal, (language, marked)) in [("ger", 0), ("eng", 1)].into_iter().enumerate() {
        assert_eq!(subtitles[ordinal]["codec_name"], codec);
        assert_eq!(subtitles[ordinal]["tags"]["language"], language);
        let title = if codec == "mov_text" { "name" } else { "title" };
        let name = subtitles[ordinal]["tags"][title].as_str();
        assert_eq!(subtitles[ordinal]["disposition"]["forced"], marked);
        assert_eq!(subtitles[ordinal]["disposition"]["default"], marked);
        let text = flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-v", "error", "-copyts", "-i"])
                .arg(path)
                .args(["-map", &format!("0:s:{ordinal}"), "-f", "srt", "-"]),
        )
        .await
        .stdout;
        let text = String::from_utf8(text).unwrap().replace('\r', "");
        texts.push((text, name.map(str::to_owned)));
    }
    texts
}

/// The names of the video track and of every audio track.
async fn av_names(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    path: &Path,
    tag: &str,
) -> Vec<Option<String>> {
    let probe = flac_physical_probe(&preflight.ffprobe_path, path).await;
    let streams = probe["streams"].as_array().unwrap();
    streams
        .iter()
        .filter(|stream| stream["codec_type"] != "subtitle")
        .map(|stream| stream["tags"][tag].as_str().map(str::to_owned))
        .collect()
}

/// Issue #1334: Matroska cannot hold `mov_text`. Issue #1357: the names of all tracks are kept.
#[tokio::test]
async fn mp4_text_subtitles_become_srt_in_matroska() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = mp4_text_fixture(&preflight, dir.path()).await;
    let texts = text_subtitles(&preflight, &input, "mov_text").await;
    assert!(
        texts[0].0.contains("\nCaf\u{e9} & <i>tea</i>\n"),
        "{texts:?}"
    );
    assert_eq!(texts[0].1, None);
    // FFmpeg 8.0 and older write the name of an MP4 track, but do not read it.
    if let Some(name) = &texts[1].1 {
        assert_eq!(name, "Signs & songs");
    }
    let names = av_names(&preflight, &input, "name").await;
    let known = |name: &str| texts[1].1.as_ref().map(|_| name.to_owned());
    assert_eq!(names, [known("Main picture"), known("Commentary")]);
    for (container, codec) in [("mkv", "subrip"), ("mp4", "mov_text")] {
        let output = dir.path().join(format!("video.{container}"));
        let profile = TranscodeVideoProfile::default_hevc();
        let request = with_real_expected(
            basic_request(&input, &output, dir.path(), container, "hevc", profile),
            &input,
        )
        .await;
        handle_transcode_video(&request, &config).await.unwrap();
        assert_eq!(text_subtitles(&preflight, &output, codec).await, texts);
        let tag = if container == "mkv" { "title" } else { "name" };
        assert_eq!(av_names(&preflight, &output, tag).await, names);
    }
    let compatibility = AudioCompatibilitySettings {
        retained_streams: (0..4)
            .map(|index| CompatibilityStreamIdentity {
                snapshot_stream_id: format!("stream-{index}"),
                provider_stream_index: index,
            })
            .collect(),
        source_snapshot_stream_id: "stream-1".to_owned(),
        source_channels: 2,
        source_channel_layout: "stereo".to_owned(),
        target_channel_layout: "stereo".to_owned(),
    };
    for (codec, synthesis, compatibility) in [
        ("opus", None, None),
        ("opus", Some(1), None),
        ("eac3", Some(1), None),
        ("aac", Some(2), Some(compatibility)),
    ] {
        let output = dir.path().join(format!("audio-{codec}-{synthesis:?}.mkv"));
        let mut request = lossless_request(codec, &input, &output, synthesis).await;
        request.audio.compatibility = compatibility;
        handle_transcode_audio(&request, &config).await.unwrap();
        assert_eq!(text_subtitles(&preflight, &output, "subrip").await, texts);
        let mut expected = names.clone();
        if synthesis.is_some() {
            expected.push(names[1].clone());
        }
        assert_eq!(av_names(&preflight, &output, "title").await, expected);
    }
}

/// The first track of `kind`: its codec, its speaker layout and a hash of what it decodes to.
async fn decoded(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    path: &Path,
    kind: &str,
) -> (String, String, String) {
    let probe = flac_physical_probe(&preflight.ffprobe_path, path).await;
    let streams = probe["streams"].as_array().unwrap();
    let stream = streams
        .iter()
        .find(|stream| stream["codec_type"] == kind)
        .unwrap();
    let hash = flac_command(
        tokio::process::Command::new(&preflight.ffmpeg_path)
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", &format!("0:{}", &kind[..1])])
            .args(["-fps_mode", "passthrough", "-c:a", "pcm_s32le"])
            .args(["-f", "md5", "-"]),
    )
    .await
    .stdout;
    (
        stream["codec_name"].as_str().unwrap().to_owned(),
        stream["channel_layout"].to_string(),
        String::from_utf8(hash).unwrap(),
    )
}

/// Issue #1413: Matroska cannot hold the uncompressed sound of discs, so it becomes FLAC.
#[tokio::test]
async fn disc_sound_becomes_flac_in_matroska() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    for (codec, file, layout, format) in [
        ("pcm_bluray", "disc.m2ts", "5.1(side)", "s32"),
        ("pcm_dvd", "disc.mpg", "stereo", "s16"),
    ] {
        let input = dir.path().join(file);
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("testsrc2=size=128x72:rate=25:duration=2")
                .args(["-f", "lavfi", "-i"])
                .arg(format!(
                    "anoisesrc=d=2:r=48000:seed=7,aformat=channel_layouts={layout}:sample_fmts={format}"
                ))
                .args(["-c:v", "mpeg2video", "-c:a", codec])
                .arg(&input),
        )
        .await;
        let source = decoded(&preflight, &input, "audio").await;
        assert_eq!(source.0, codec);
        let output = dir.path().join(format!("{codec}.mkv"));
        let profile = TranscodeVideoProfile::default_hevc();
        let request = with_real_expected(
            basic_request(&input, &output, dir.path(), "mkv", "hevc", profile),
            &input,
        )
        .await;
        handle_transcode_video(&request, &config).await.unwrap();
        let result = decoded(&preflight, &output, "audio").await;
        assert_eq!(result, ("flac".to_owned(), source.1, source.2));
    }
}

/// Issue #1413: the copied pictures of these files would get wrong times.
#[tokio::test]
async fn audio_steps_refuse_files_with_unsteady_times() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    for file in ["old.avi", "disc.mpg", "recording.ts", "disc.m2ts"] {
        let input = dir.path().join(file);
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("testsrc2=size=128x72:rate=25:duration=2")
                .args(["-f", "lavfi", "-i", "sine=d=2:r=48000"])
                .args(["-c:v", "mpeg2video", "-c:a", "ac3", "-ac", "2"])
                .arg(&input),
        )
        .await;
        for synthesis in [None, Some(1)] {
            let output = dir.path().join(format!("{file}-{synthesis:?}.mkv"));
            let request = lossless_request("opus", &input, &output, synthesis).await;
            let refusal = handle_transcode_audio(&request, &config)
                .await
                .unwrap_err()
                .to_string();
            assert!(refusal.contains("`container mkv`"), "{file}: {refusal}");
            assert!(!output.exists(), "{file}");
        }
    }
}

/// Issue #1413: `mkvmerge` keeps this video without the times of some pictures.
#[tokio::test]
async fn repacked_avi_video_with_b_frames_is_copied() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    for codec in ["mpeg4", "mpeg2video", "mpeg1video"] {
        let avi = dir.path().join(format!("{codec}.avi"));
        let input = dir.path().join(format!("{codec}.mkv"));
        flac_command(
            tokio::process::Command::new(&preflight.ffmpeg_path)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("testsrc2=size=128x72:rate=25:duration=2")
                .args(["-f", "lavfi", "-i", "sine=d=2:r=48000"])
                .args(["-c:v", codec, "-bf", "2", "-c:a", "ac3", "-ac", "2"])
                .arg(&avi),
        )
        .await;
        flac_command(
            tokio::process::Command::new("mkvmerge")
                .args(["-q", "-o"])
                .args([&input, &avi]),
        )
        .await;
        let pictures = decoded(&preflight, &avi, "video").await;
        for synthesis in [None, Some(1)] {
            let output = dir.path().join(format!("{codec}-{synthesis:?}.mkv"));
            let request = lossless_request("opus", &input, &output, synthesis).await;
            handle_transcode_audio(&request, &config).await.unwrap();
            assert_eq!(decoded(&preflight, &output, "video").await, pictures);
            let shown = flac_command(
                tokio::process::Command::new(&preflight.ffprobe_path)
                    .args(["-v", "error", "-select_streams", "v"])
                    .args(["-show_entries", "frame=pts_time", "-of", "csv=p=0"])
                    .arg(&output),
            )
            .await;
            // In the order in which they are shown.
            let times: Vec<f64> = String::from_utf8(shown.stdout)
                .unwrap()
                .lines()
                .map(|line| line.trim_end_matches(',').parse().unwrap())
                .collect();
            assert_eq!(times.len(), 50);
            // mkvmerge gives the first MPEG-1 picture the time of its decoding, one frame early.
            let even = times[1..]
                .windows(2)
                .all(|pair| (pair[1] - pair[0] - 0.04).abs() < 0.0015);
            assert!(even, "{codec}: {times:?}");
        }
    }
}

/// Frames of `path` whose picture looks interlaced, and all frames, whatever the file's mark says.
fn interlaced_frames(ffmpeg: &Path, path: &Path) -> (u32, u32) {
    let output = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(path)
        .args(["-vf", "idet", "-an", "-f", "null", "-"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = String::from_utf8(output.stderr).unwrap();
    let line = log
        .lines()
        .rfind(|line| line.contains("Multi frame detection"))
        .unwrap();
    let count = |label: &str| -> u32 {
        let rest = line.split_once(label).unwrap().1;
        rest.split_whitespace().next().unwrap().parse().unwrap()
    };
    let interlaced = count("TFF:") + count("BFF:");
    (
        interlaced,
        interlaced + count("Progressive:") + count("Undetermined:"),
    )
}

/// Two moments of a moving picture woven into each frame, as an interlaced camera records them.
fn generate_interlaced_fixture(
    ffmpeg: &Path,
    path: &Path,
    encoder: &str,
    marks: &[&str],
    pixel_format: &str,
) {
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("testsrc2=size=720x576:rate=50")
        .args(["-t", "2", "-vf", "tinterlace=interleave_top,setfield=tff"])
        .args(["-c:v", encoder, "-preset", "ultrafast"])
        .args(marks)
        .args(["-pix_fmt", pixel_format])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "interlaced fixture generation failed");
}

#[tokio::test]
async fn deinterlacing_changes_the_picture_and_keeps_every_frame() {
    let preflight = preflight_from_process_env().unwrap();
    assert!(preflight.deinterlace_filter, "this FFmpeg has no bwdif");
    let config = ffmpeg_config(&preflight);
    let ffmpeg = &preflight.ffmpeg_path;
    let dir = tempfile::tempdir().unwrap();
    let marks: &[&str] = &["-flags", "+ilme+ildct"];
    // The HEVC file says that it is interlaced, but its frames do not.
    for (encoder, marks, pixel_format) in [
        ("libx264", marks, "yuv420p"),
        ("libx264", marks, "yuv420p10le"),
        ("libx265", &[], "yuv420p"),
    ] {
        let source = format!("{encoder}.{pixel_format}");
        let input = dir.path().join(format!("{source}.mkv"));
        generate_interlaced_fixture(ffmpeg, &input, encoder, marks, pixel_format);
        let (interlaced, frames) = interlaced_frames(ffmpeg, &input);
        assert_eq!(
            (interlaced, frames),
            (50, 50),
            "the fixture must be interlaced"
        );

        for (name, mode, max_width) in [
            ("off", voom_core::DeinterlaceMode::Off, None),
            ("auto", voom_core::DeinterlaceMode::Auto, None),
            ("scaled", voom_core::DeinterlaceMode::Auto, Some(480)),
        ] {
            let output = dir.path().join(format!("{source}.{name}.mkv"));
            let mut profile = TranscodeVideoProfile::default_hevc();
            profile.preset = Some("ultrafast".to_owned());
            profile.deinterlace = mode;
            profile.max_width = max_width;
            let request = with_real_expected(
                basic_request(&input, &output, dir.path(), "mkv", "hevc", profile),
                &input,
            )
            .await;
            handle_transcode_video(&request, &config).await.unwrap();

            let (interlaced, frames) = interlaced_frames(ffmpeg, &output);
            assert_eq!(frames, 50, "{source} {name}");
            if mode.is_off() {
                // Without the filter the same measure still sees interlaced frames.
                assert!(interlaced >= 45, "{source} {name}: {interlaced}");
            } else {
                assert!(interlaced <= 10, "{source} {name}: {interlaced}");
            }
        }
    }
}

/// The presentation of the video packets, and which of them start with a keyframe.
fn video_packets(
    preflight: &voom_ffmpeg_worker::FfmpegPreflight,
    path: &Path,
) -> (String, Vec<usize>) {
    let hash = Command::new(&preflight.ffmpeg_path)
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-c", "copy", "-f", "md5", "-"])
        .output()
        .unwrap();
    assert!(hash.status.success(), "{hash:?}");
    let flags = Command::new(&preflight.ffprobe_path)
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "packet=flags", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    let keyframes = String::from_utf8(flags.stdout)
        .unwrap()
        .lines()
        .enumerate()
        .filter_map(|(index, flags)| flags.starts_with('K').then_some(index))
        .collect();
    (String::from_utf8(hash.stdout).unwrap(), keyframes)
}

/// An encoder can accept an option and ignore it, so each setting must change the encoded video.
#[tokio::test]
#[expect(
    clippy::print_stderr,
    reason = "libaom-av1 is optional; its absence is logged, not hidden"
)]
async fn every_offered_software_tuning_changes_the_encoded_video() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let status = Command::new(&preflight.ffmpeg_path)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=320x180:rate=24000/1001,noise=alls=12:allf=t")
        .args(["-t", "4", "-pix_fmt", "yuv420p", "-c:v", "ffv1"])
        .arg(&input)
        .status()
        .unwrap();
    assert!(status.success(), "fixture generation failed");

    let settings: [(&str, &[(&str, &str)]); 8] = [
        ("lookahead", &[("lookahead_frames", "48")]),
        ("b-frames", &[("b_frames", "1")]),
        ("keyframes", &[("keyframe_seconds", "1")]),
        (
            "maxrate",
            &[("maxrate_kbps", "200"), ("bufsize_kbps", "200")],
        ),
        (
            "bufsize",
            &[("maxrate_kbps", "200"), ("bufsize_kbps", "2000")],
        ),
        ("maxrate-only", &[("maxrate_kbps", "200")]),
        ("aq-off", &[("adaptive_quantization", "off")]),
        (
            "aq-strength",
            &[
                ("adaptive_quantization", "spatial"),
                ("adaptive_quantization_strength", "15"),
            ],
        ),
    ];
    for (encoder, codec, crf, preset) in [
        // Faster presets turn adaptive quantization off, so `off` would change nothing.
        ("libx265", "hevc", 24, "veryfast"),
        ("libsvtav1", "av1", 35, "10"),
        ("libaom-av1", "av1", 35, "8"),
    ] {
        if !preflight.has_encoder(encoder) {
            eprintln!("SKIP {encoder}: not available in this FFmpeg");
            continue;
        }
        let mut profile = TranscodeVideoProfile::default_hevc();
        profile.encoder = encoder.to_owned();
        profile.target_codec = codec.to_owned();
        profile.crf = Some(crf);
        profile.preset = Some(preset.to_owned());
        let mut seen = Vec::new();
        for (name, settings) in [("plain", &[][..])].into_iter().chain(settings) {
            let settings: std::collections::BTreeMap<_, _> = settings.iter().copied().collect();
            profile.tuning = voom_core::EncoderTuning::from_text(|key| {
                settings.get(key).map(|value| (*value).to_owned())
            })
            .unwrap();
            let descriptor = voom_core::encoder_descriptor(encoder).unwrap();
            if profile
                .tuning
                .validate(descriptor, Some(preset), None, None)
                .is_err()
            {
                continue;
            }
            let output = dir.path().join(format!("{encoder}.{name}.mkv"));
            let request = basic_request(&input, &output, dir.path(), "mkv", codec, profile.clone());
            let request = with_real_expected(request, &input).await;
            handle_transcode_video(&request, &config).await.unwrap();

            let (hash, keyframes) = video_packets(&preflight, &output);
            if name == "keyframes" {
                assert!(keyframes.len() >= 4, "{encoder}: {keyframes:?}");
                for pair in keyframes.windows(2) {
                    assert!(pair[1] - pair[0] <= 24, "{encoder}: {keyframes:?}");
                }
            }
            assert!(!seen.contains(&hash), "{encoder} ignores {name}");
            seen.push(hash);
        }
    }
}

/// Every option of the list in `voom-core`, in one encode: a newer encoder that no longer knows an
/// option, or drops it, fails this test. ADR 0171 records how each option was tested alone.
#[tokio::test]
#[expect(
    clippy::print_stderr,
    reason = "libaom-av1 is optional; its absence is logged, not hidden"
)]
async fn software_encoders_use_every_offered_option() {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    generate_h264_fixture(&preflight.ffmpeg_path, &input);
    for (encoder, codec, crf, preset, options) in [
        (
            "libx265",
            "hevc",
            24,
            "medium",
            "amp=1 b-adapt=1 cbqpoffs=-2 crqpoffs=2 ctu=32 \
             cutree=1 deblock=-1,-1 early-skip=0 limit-modes=1 \
             max-merge=4 me=umh merange=40 nr-inter=10 nr-intra=10 psy-rd=1.5 \
             psy-rdoq=1.0 qcomp=0.7 rd=4 rdoq-level=2 rect=1 ref=4 rskip=1 \
             sao=0 scenecut=30 ssim-rd=0 strong-intra-smoothing=0 subme=3 tskip=1 \
             tu-inter-depth=2 tu-intra-depth=2 weightp=1",
        ),
        (
            "libsvtav1",
            "av1",
            35,
            "8",
            "enable-dlf=1 enable-qm=1 \
             enable-tf=1 enable-variance-boost=1 film-grain=4 film-grain-denoise=1 \
             hierarchical-levels=4 luminance-qp-bias=10 qm-max=12 qm-min=2 scm=0 sharpness=1 \
             tile-columns=1 tile-rows=1 variance-boost-strength=2 \
             variance-octile=5",
        ),
        (
            "libaom-av1",
            "av1",
            35,
            "8",
            "aq-mode=1 arnr-maxframes=5 denoise-noise-level=5 \
             enable-cdef=1 enable-chroma-deltaq=1 enable-keyframe-filtering=1 enable-qm=1 \
             qm-max=12 qm-min=2 quant-b-adapt=1 sharpness=1 tile-columns=1 tile-rows=1",
        ),
    ] {
        if !preflight.has_encoder(encoder) {
            eprintln!("SKIP {encoder}: not available in this FFmpeg");
            continue;
        }
        let mut profile = TranscodeVideoProfile::default_hevc();
        profile.encoder = encoder.to_owned();
        profile.target_codec = codec.to_owned();
        profile.crf = Some(crf);
        profile.preset = Some(preset.to_owned());
        let mut seen = Vec::new();
        for (name, options) in [("plain", ""), ("options", options)] {
            let mut pairs: Vec<_> = options
                .split_whitespace()
                .filter_map(|pair| pair.split_once('='))
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            let output = dir.path().join(format!("{encoder}.{name}.mkv"));
            loop {
                profile.encoder_options =
                    voom_core::EncoderOptions::from_pairs(pairs.clone()).unwrap();
                voom_core::validate_profile_against_descriptor(&profile).unwrap();
                let request =
                    basic_request(&input, &output, dir.path(), "mkv", codec, profile.clone());
                let request = with_real_expected(request, &input).await;
                let Err(error) = handle_transcode_video(&request, &config).await else {
                    break;
                };
                // An older encoder does not have every option, and VOOM must say so.
                let error = error.to_string();
                let missing = pairs
                    .iter()
                    .position(|(name, _)| error.contains(&format!("parsing option {name}:")));
                let (name, _) = pairs.remove(missing.unwrap_or_else(|| unreachable!("{error}")));
                eprintln!("{encoder} does not have {name}");
            }
            seen.push(video_packets(&preflight, &output).0);
        }
        assert_ne!(seen[0], seen[1], "{encoder}");
    }
}

/// A warning about a setting that VOOM offers must not make a good file fail (ADR 0171).
#[tokio::test]
async fn an_option_works_with_every_other_setting_of_libx265() {
    encode_with_every_setting("libx265", "ultrafast", ("sao", "1")).await;
}

#[tokio::test]
async fn an_option_works_with_every_other_setting_of_libsvtav1() {
    let tunes = encode_with_every_setting("libsvtav1", "10", ("enable-qm", "1")).await;
    assert_ne!(tunes["vq"], tunes["psnr"]);
}

#[tokio::test]
async fn an_option_works_with_every_other_setting_of_libaom() {
    encode_with_every_setting("libaom-av1", "8", ("aq-mode", "2")).await;
}

/// Encodes with each tune, level and pixel format on offer, without and with the option. Returns the
/// packets of the encodes without it by tune.
#[expect(
    clippy::print_stderr,
    reason = "libaom-av1 is optional, so its absence is a logged skip"
)]
async fn encode_with_every_setting(
    encoder: &str,
    preset: &str,
    option: (&str, &str),
) -> std::collections::BTreeMap<String, String> {
    let preflight = preflight_from_process_env().unwrap();
    let config = ffmpeg_config(&preflight);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mkv");
    let mut tunes = std::collections::BTreeMap::new();
    if !preflight.has_encoder(encoder) {
        eprintln!("SKIP {encoder}: not available in this FFmpeg");
        return tunes;
    }
    generate_h264_fixture(&preflight.ffmpeg_path, &input);
    let caps = voom_core::encoder_descriptor(encoder).unwrap();
    let mut base = TranscodeVideoProfile::default_hevc();
    base.encoder = encoder.to_owned();
    base.target_codec = caps.target_codec.to_owned();
    base.crf = Some(30);
    base.preset = Some(preset.to_owned());
    let mut profiles = vec![base.clone()];
    for tune in caps.tunes {
        let mut profile = base.clone();
        profile.tune = Some((*tune).to_owned());
        profiles.push(profile);
    }
    for level in caps.codec_levels {
        let mut profile = base.clone();
        profile.codec_level = Some((*level).to_owned());
        profiles.push(profile);
    }
    for format in caps.pixel_formats {
        let mut profile = base.clone();
        profile.pixel_format = Some((*format).to_owned());
        profiles.push(profile);
    }
    let (name, value) = option;
    let option = voom_core::EncoderOptions::from_pairs([(name.into(), value.into())]).unwrap();
    for (index, plain) in profiles.into_iter().enumerate() {
        let mut with_option = plain.clone();
        with_option.encoder_options = option.clone();
        for (label, profile) in [("plain", plain), ("option", with_option)] {
            voom_core::validate_profile_against_descriptor(&profile).unwrap();
            let output = dir.path().join(format!("{index}.{label}.mkv"));
            let codec = caps.target_codec;
            let request = basic_request(&input, &output, dir.path(), "mkv", codec, profile.clone());
            let request = with_real_expected(request, &input).await;
            let result = convert(&request, &config).await;
            assert!(result.is_ok(), "{profile:?}: {result:?}");
            if let ("plain", Some(tune)) = (label, profile.tune) {
                tunes.insert(tune, video_packets(&preflight, &output).0);
            }
        }
    }
    tunes
}
