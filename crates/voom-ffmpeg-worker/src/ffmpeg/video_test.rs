use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use voom_worker_protocol::{
    NvidiaVideoAcceleratorDescriptor, ToolRunPurpose, TranscodeVideoExpectedFacts,
    TranscodeVideoInput, TranscodeVideoOutput, TranscodeVideoProfile, TranscodeVideoRequest,
    VaapiVideoAcceleratorDescriptor, VideoHardwareAssignment, VideoToolboxDecodeCapability,
    VideoToolboxVideoAcceleratorDescriptor,
};

use super::*;
use crate::ffmpeg::ffmpeg_test_support::{
    arg_capture_ffmpeg, profile_1080p, profile_libaom, profile_nvenc, profile_svtav1,
    profile_vaapi, profile_x265_main10, stub_bin, video_source,
};
use crate::ffmpeg::probe::probe_json;
use crate::ffmpeg::process::run_ffmpeg_command;
use crate::ffmpeg::{
    DEFAULT_PROCESS_TIMEOUT, FfmpegConfig, FfmpegError, VaapiDeviceBinding, VideoTranscodeInput,
};

/// Builds a hevc mkv probe stub returning yuv420p pixel format.
fn hevc_mkv_ffprobe(dir: &Path) -> PathBuf {
    stub_bin(
        dir,
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"matroska,webm\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\",\"level\":153}]}\nJSON\n",
    )
}

/// Builds a hevc mkv probe stub returning yuv420p10le pixel format.
fn hevc_mkv_ffprobe_10bit(dir: &Path) -> PathBuf {
    stub_bin(
        dir,
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"matroska,webm\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p10le\"}]}\nJSON\n",
    )
}

/// Builds an av1 mp4 probe stub at `dir/ffprobe`.
fn av1_mp4_ffprobe(dir: &Path) -> PathBuf {
    stub_bin(
        dir,
        "ffprobe",
        "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\ncat <<'JSON'\n{\"format\":{\"format_name\":\"mp4\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"av1\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    )
}

fn basic_request(
    dir: &Path,
    container: &str,
    codec: &str,
    profile: TranscodeVideoProfile,
) -> TranscodeVideoRequest {
    let input = dir.join("input.mkv");
    TranscodeVideoRequest {
        tag: None,
        input: TranscodeVideoInput {
            path: input.to_string_lossy().into_owned(),
            expected: TranscodeVideoExpectedFacts {
                size_bytes: 5,
                content_hash: "blake3:input".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
            video_codec: None,
            video_pixel_format: None,
        },
        output: TranscodeVideoOutput {
            staging_root: dir.to_string_lossy().into_owned(),
            path: dir.join("out.mkv").to_string_lossy().into_owned(),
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

fn profile_x265() -> TranscodeVideoProfile {
    TranscodeVideoProfile::default_hevc()
}

fn nvidia_descriptor() -> NvidiaVideoAcceleratorDescriptor {
    NvidiaVideoAcceleratorDescriptor {
        hardware_token: "nvidia:GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
        device_uuid: "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
        device_name: "Test NVIDIA GPU".to_owned(),
        driver_version: "595.80".to_owned(),
        encoders: vec!["hevc_nvenc".to_owned()],
        decoders: vec![
            "h264_cuvid".to_owned(),
            "hevc_cuvid".to_owned(),
            "av1_cuvid".to_owned(),
        ],
        max_sessions: 2,
        encode_pixel_formats: vec!["yuv420p".to_owned()],
    }
}

fn nvidia_request(dir: &Path, decode: voom_core::VideoDecodeMode) -> TranscodeVideoRequest {
    let descriptor = nvidia_descriptor();
    let mut request = basic_request(dir, "mkv", "hevc", profile_nvenc(decode));
    request.hardware_assignment = Some(VideoHardwareAssignment::nvidia(
        descriptor.hardware_token,
        descriptor.device_uuid,
    ));
    request
}

fn videotoolbox_descriptor() -> VideoToolboxVideoAcceleratorDescriptor {
    VideoToolboxVideoAcceleratorDescriptor {
        hardware_token: "videotoolbox:0123456789abcdef".to_owned(),
        resource_id: "0123456789abcdef".to_owned(),
        model_identifier: "Mac17,6".to_owned(),
        chip_name: "Apple M5 Max".to_owned(),
        macos_version: "26.5.2".to_owned(),
        macos_build: "25F90".to_owned(),
        encoders: vec![
            "h264_videotoolbox".to_owned(),
            "hevc_videotoolbox".to_owned(),
        ],
        decoders: vec![
            VideoToolboxDecodeCapability {
                codec: "h264".to_owned(),
                pixel_formats: vec!["yuv420p".to_owned()],
            },
            VideoToolboxDecodeCapability {
                codec: "hevc".to_owned(),
                pixel_formats: vec!["yuv420p".to_owned(), "yuv420p10le".to_owned()],
            },
        ],
        max_sessions: 4,
    }
}

fn profile_videotoolbox(
    encoder: &str,
    target_codec: &str,
    codec_profile: &str,
    codec_level: Option<&str>,
    pixel_format: &str,
    decode: voom_core::VideoDecodeMode,
) -> TranscodeVideoProfile {
    TranscodeVideoProfile {
        name: format!("{target_codec}-videotoolbox"),
        target_codec: target_codec.to_owned(),
        encoder: encoder.to_owned(),
        crf: None,
        cq: None,
        qp: None,
        bitrate_kbps: Some(8_000),
        preset: Some("default".to_owned()),
        tune: None,
        codec_profile: Some(codec_profile.to_owned()),
        codec_level: codec_level.map(str::to_owned),
        pixel_format: Some(pixel_format.to_owned()),
        max_width: None,
        max_height: None,
        copy_compatible: false,
        decode,
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    }
}

fn videotoolbox_request(dir: &Path, profile: TranscodeVideoProfile) -> TranscodeVideoRequest {
    let target_codec = profile.target_codec.clone();
    let mut request = basic_request(dir, "mkv", &target_codec, profile);
    let descriptor = videotoolbox_descriptor();
    request.hardware_assignment = Some(VideoHardwareAssignment::video_toolbox(
        descriptor.hardware_token,
        descriptor.resource_id,
    ));
    request
}

fn output_mkv() -> (&'static str, &'static str) {
    ("mkv", "hevc")
}

fn output_mp4() -> (&'static str, &'static str) {
    ("mp4", "hevc")
}

fn output_mp4_av1() -> (&'static str, &'static str) {
    ("mp4", "av1")
}

/// A bound VAAPI device whose render node is deliberately **not**
/// `/dev/dri/renderD128`: the argv must name the node preflight resolved for the
/// configured PCI address, so an implementation that hardcoded the common default
/// fails these tests instead of passing by coincidence.
fn vaapi_binding(dir: &Path) -> VaapiDeviceBinding {
    VaapiDeviceBinding {
        render_node: dir.join("renderD129"),
        descriptor: VaapiVideoAcceleratorDescriptor {
            pci_address: "0000:f4:00.0".to_owned(),
            device_name: "radeonsi".to_owned(),
            driver_version: "Mesa Gallium 26.1.5 (radeonsi, strix_halo)".to_owned(),
            encoders: vec!["hevc_vaapi".to_owned()],
            decoders: vec!["h264".to_owned(), "hevc".to_owned(), "av1".to_owned()],
            max_sessions: 1,
            encode_pixel_formats: vec!["nv12".to_owned()],
        },
    }
}

fn vaapi_request(dir: &Path, profile: TranscodeVideoProfile) -> TranscodeVideoRequest {
    let mut request = basic_request(dir, "mkv", "hevc", profile);
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:f4:00.0",
        "0000:f4:00.0",
    ));
    request
}

/// The captured argv with the tempdir prefix elided, so a snapshot can pin the
/// **whole** command line. Pinning all of it is what makes the spec's negative
/// rules — no `-level`, no `-vf` on the hardware-decode path, no software encoder
/// anywhere — falsifiable, which a handful of substring assertions cannot do.
fn captured_argv(args_path: &Path, dir: &Path) -> String {
    std::fs::read_to_string(args_path)
        .unwrap()
        .replace(&format!("{}/", dir.display()), "<DIR>/")
}

#[tokio::test]
async fn libx265_command_uses_named_preset_and_optional_flags() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    // profile_x265_main10 has pixel_format = yuv420p10le, so ffprobe must match
    let ffprobe = hevc_mkv_ffprobe_10bit(dir.path());
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let (container, codec) = output_mkv();
    let request = basic_request(dir.path(), container, codec, profile_x265_main10());
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-c:v\nlibx265\n"), "missing -c:v libx265");
    assert!(args.contains("-crf\n18\n"), "missing -crf 18");
    assert!(args.contains("-preset\nslow\n"), "missing -preset slow");
    assert!(
        args.contains("-profile:v\nmain10\n"),
        "missing -profile:v main10"
    );
    assert!(
        args.contains("-pix_fmt\nyuv420p10le\n"),
        "missing -pix_fmt yuv420p10le"
    );
    assert!(args.contains("-f\nmatroska\n"), "missing -f matroska");
}

#[test]
fn a_very_fine_time_unit_is_limited() {
    for (time_base, expected) in [
        ((1, 1000), "1:1000"),
        ((1001, 30_000), "1001:30000"),
        ((1, 10_000_000), "1:10000000"),
        ((1, 1_000_000_000), "1:10000000"),
    ] {
        assert_eq!(
            frame_time_args(Some(time_base)),
            ["-enc_time_base:v:0", expected]
        );
    }
}

#[tokio::test]
async fn only_an_encode_with_a_known_time_unit_states_it() {
    for (copy_video, time_base, stated) in [
        (false, Some((1, 90_000)), true),
        (false, None, false),
        (true, Some((1, 90_000)), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
        let ffprobe = hevc_mkv_ffprobe(dir.path());
        tokio::fs::write(dir.path().join("input.mkv"), b"input")
            .await
            .unwrap();
        let mut request = basic_request(dir.path(), "mkv", "hevc", profile_x265());
        request.copy_video = copy_video;
        let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);
        let source = VideoTranscodeInput {
            time_base,
            ..video_source(1920, 1080, &[])
        };

        run_ffmpeg_transcode(&config, &request, source)
            .await
            .unwrap();

        let args = std::fs::read_to_string(args_path).unwrap();
        assert_eq!(
            args.contains("-enc_time_base:v:0\n1:90000\n"),
            stated,
            "{args}"
        );
        assert_eq!(args.contains("-enc_time_base"), stated, "{args}");
    }
}

#[tokio::test]
async fn nvenc_software_decode_hands_system_frames_to_the_bound_device() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let request = nvidia_request(dir.path(), voom_core::VideoDecodeMode::default());
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_accelerator(nvidia_descriptor());

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-vf\nformat=nv12\n-gpu\n0\n"), "{args}");
    assert!(args.contains("-c:v\nhevc_nvenc\n"), "{args}");
    assert!(args.contains("-rc\nvbr\n-cq\n22\n-b:v\n0\n"), "{args}");
}

#[tokio::test]
async fn nvenc_cuda_decode_pins_decoder_and_returns_system_frames() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let request = nvidia_request(dir.path(), voom_core::VideoDecodeMode::nvidia());
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_accelerator(nvidia_descriptor());
    let source = VideoTranscodeInput {
        width: 1920,
        height: 1080,
        codec: "h264",
        pixel_format: "yuv420p",
        forced_subtitle_ordinals: &[],
        has_unnamed_subtitles: false,
        restated_tracks: &[],
        cover_art: &[],
        attachment_count: 0,
        statistics_tags: &[],
        unstated_colour: &[],
        unmarked_field_order: None,
        frame_rate: None,
        encoder_frame_rate: None,
        time_base: None,
        tags: &SourceTags::NONE,
    };

    run_ffmpeg_transcode(&config, &request, source)
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(
        args.contains("-hwaccel:V:0\ncuda\n-hwaccel_device:V:0\n0\n-c:V:0\nh264_cuvid\n-i\n"),
        "{args}"
    );
    assert!(args.contains("-vf\nformat=nv12\n-gpu\n0\n"), "{args}");
    assert!(args.contains("-c:v\nhevc_nvenc\n"), "{args}");
}

#[test]
fn nvenc_scales_in_system_memory_for_either_decoder() {
    let dir = tempfile::tempdir().unwrap();
    for decode in [
        voom_core::VideoDecodeMode::default(),
        voom_core::VideoDecodeMode::nvidia(),
    ] {
        let mut profile = nvidia_request(dir.path(), decode).profile;
        profile.max_width = Some(1280);
        profile.max_height = Some(720);
        profile.pixel_format = Some("yuv420p10le".to_owned());

        let args = video_filter_args(&profile, video_source(1920, 1080, &[]), false).unwrap();

        assert_eq!(
            args,
            [
                "-vf",
                "scale='min(1280,iw)':'min(720,ih)':force_original_aspect_ratio=decrease,\
                 scale=trunc(iw/2)*2:trunc(ih/2)*2,format=p010le",
                "-gpu",
                "0",
            ]
        );
    }
}

#[tokio::test]
async fn videotoolbox_software_decode_uses_explicit_format_and_hardware_only_encode() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let profile = profile_videotoolbox(
        "hevc_videotoolbox",
        "hevc",
        "main",
        None,
        "yuv420p",
        voom_core::VideoDecodeMode::default(),
    );
    let request = videotoolbox_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_videotoolbox_device(videotoolbox_descriptor());

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-vf\nformat=nv12\n"), "{args}");
    assert!(
        args.contains("-c:v\nhevc_videotoolbox\n-allow_sw\n0\n-b:v\n8000k\n"),
        "{args}"
    );
    assert!(
        !args.lines().any(|arg| arg.starts_with("-hwaccel")),
        "{args}"
    );
    assert!(!args.contains("allow_sw\n1"), "{args}");
}

#[tokio::test]
async fn videotoolbox_decode_without_scaling_keeps_hardware_frames() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe_10bit(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let profile = profile_videotoolbox(
        "hevc_videotoolbox",
        "hevc",
        "main10",
        None,
        "yuv420p10le",
        voom_core::VideoDecodeMode::video_toolbox(),
    );
    let request = videotoolbox_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_videotoolbox_device(videotoolbox_descriptor());

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(
        args.contains(
            "-hwaccel:V:0\nvideotoolbox\n-hwaccel_output_format:V:0\nvideotoolbox_vld\n-i\n"
        ),
        "{args}"
    );
    assert!(!args.contains("-vf\n"), "{args}");
    for forbidden in ["hwdownload", "hwupload", "format=", "scale="] {
        assert!(!args.contains(forbidden), "{args}");
    }
}

#[tokio::test]
async fn videotoolbox_decode_downscale_uses_scale_vt_only() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let mut profile = profile_videotoolbox(
        "hevc_videotoolbox",
        "hevc",
        "main",
        None,
        "yuv420p",
        voom_core::VideoDecodeMode::video_toolbox(),
    );
    profile.max_width = Some(1920);
    profile.max_height = Some(1080);
    let request = videotoolbox_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_videotoolbox_device(videotoolbox_descriptor());

    run_ffmpeg_transcode(&config, &request, video_source(3840, 2160, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-vf\nscale_vt=w=1920:h=1080\n"), "{args}");
    for forbidden in ["hwdownload", "hwupload", "format=", "scale="] {
        assert!(!args.contains(forbidden), "{args}");
    }
}

#[tokio::test]
async fn libsvtav1_command_uses_numeric_preset() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = av1_mp4_ffprobe(dir.path());
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let (container, codec) = output_mp4_av1();
    let request = basic_request(dir.path(), container, codec, profile_svtav1());
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-c:v\nlibsvtav1\n"), "missing -c:v libsvtav1");
    assert!(args.contains("-crf\n32\n"), "missing -crf 32");
    assert!(args.contains("-preset\n8\n"), "missing -preset 8");
    assert!(args.contains("-f\nmp4\n"), "missing -f mp4");
    assert!(args.contains("-tag:v\nav01\n"), "missing -tag:v av01");
}

#[tokio::test]
async fn libaom_command_sets_cpu_used_and_bitrate_zero() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = stub_bin(
        dir.path(),
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"matroska,webm\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"av1\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    );
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = basic_request(dir.path(), "mkv", "av1", profile_libaom());
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(
        args.contains("-c:v\nlibaom-av1\n"),
        "missing -c:v libaom-av1"
    );
    assert!(args.contains("-crf\n20\n"), "missing -crf 20");
    assert!(args.contains("-b:v\n0\n"), "missing -b:v 0");
    assert!(args.contains("-cpu-used\n4\n"), "missing -cpu-used 4");
}

#[tokio::test]
async fn mp4_hevc_tags_hvc1() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = stub_bin(
        dir.path(),
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"mp4\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p10le\"}]}\nJSON\n",
    );
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let (container, codec) = output_mp4();
    let request = basic_request(dir.path(), container, codec, profile_x265_main10());
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-tag:v\nhvc1\n"), "missing -tag:v hvc1");
    assert!(args.contains("-f\nmp4\n"), "missing -f mp4");
}

#[tokio::test]
async fn downscale_applies_only_when_source_exceeds_cap() {
    // source 3840x2160, cap 1920x1080 -> scale filter present
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = stub_bin(
        dir.path(),
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"mp4\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    );
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = basic_request(dir.path(), "mp4", "hevc", profile_1080p());
    let config = FfmpegConfig::new(
        ffmpeg.clone(),
        ffprobe.clone(),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );

    // 3840x2160 exceeds 1920x1080 cap → scale filter applied
    run_ffmpeg_transcode(&config, &request, video_source(3840, 2160, &[]))
        .await
        .unwrap();
    let args = std::fs::read_to_string(&args_path).unwrap();
    assert!(
        args.contains("-vf\n"),
        "expected -vf when source exceeds cap"
    );
    assert!(
        args.lines()
            .any(|a| a.contains("scale=") && a.contains("min(")),
        "expected scale filter with min()"
    );

    // 1280x720 within cap → no scale filter
    let dir2 = tempfile::tempdir().unwrap();
    let (ffmpeg2, args_path2) = arg_capture_ffmpeg(dir2.path());
    let ffprobe2 = stub_bin(
        dir2.path(),
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"mp4\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1280,\"height\":720,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    );
    let input2 = dir2.path().join("input.mkv");
    tokio::fs::write(&input2, b"input").await.unwrap();
    let request2 = basic_request(dir2.path(), "mp4", "hevc", profile_1080p());
    let config2 = FfmpegConfig::new(
        ffmpeg2,
        ffprobe2,
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );

    run_ffmpeg_transcode(&config2, &request2, video_source(1280, 720, &[]))
        .await
        .unwrap();
    let args2 = std::fs::read_to_string(args_path2).unwrap();
    assert!(
        !args2.contains("-vf\n"),
        "unexpected -vf when source within cap"
    );
}

#[tokio::test]
async fn copy_video_emits_stream_copy() {
    let dir = tempfile::tempdir().unwrap();
    // Write the arg-capture ffmpeg stub
    let (_, args_path) = arg_capture_ffmpeg(dir.path());
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request = basic_request(dir.path(), "mp4", "hevc", profile_x265());
    request.copy_video = true;
    // Use an ffprobe that returns mp4/hevc to satisfy output validation
    let ffprobe = stub_bin(
        dir.path(),
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"mp4\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    );
    let config = FfmpegConfig::new(
        dir.path().join("ffmpeg"),
        ffprobe,
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-c:v\ncopy\n"), "expected -c:v copy");
    assert!(
        !args.contains("-c:v\nlibx265\n"),
        "unexpected -c:v libx265 when copy_video"
    );
}

#[tokio::test]
async fn video_transcode_restores_forced_subtitle_dispositions() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = basic_request(dir.path(), "mkv", "hevc", profile_x265());
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[1]))
        .await
        .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-disposition:s:1\n+forced\n"), "{args}");
}

#[tokio::test]
async fn ffmpeg_non_zero_exit_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let ffmpeg = stub_bin(dir.path(), "ffmpeg", "#!/bin/sh\necho fail >&2\nexit 7\n");
    let ffprobe = stub_bin(dir.path(), "ffprobe", "#!/bin/sh\nexit 0\n");
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = TranscodeVideoRequest {
        tag: None,
        input: TranscodeVideoInput {
            path: input.to_string_lossy().into_owned(),
            expected: TranscodeVideoExpectedFacts {
                size_bytes: 5,
                content_hash: "blake3:input".to_owned(),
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

    let err = run_ffmpeg_transcode(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &request,
        video_source(1920, 1080, &[]),
    )
    .await
    .unwrap_err();

    assert!(matches!(err, FfmpegError::FfmpegFailed(_)));
}

#[tokio::test]
async fn ffmpeg_success_requires_hevc_matroska_probe() {
    let dir = tempfile::tempdir().unwrap();
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
    );
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = TranscodeVideoRequest {
        tag: None,
        input: TranscodeVideoInput {
            path: input.to_string_lossy().into_owned(),
            expected: TranscodeVideoExpectedFacts {
                size_bytes: 5,
                content_hash: "blake3:input".to_owned(),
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

    let probe = run_ffmpeg_transcode(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &request,
        video_source(1920, 1080, &[]),
    )
    .await
    .unwrap();

    assert_eq!(probe.container, "mkv");
    assert_eq!(probe.video_codec, "hevc");
}

/// Spec §7 row 1, 8-bit. `-vaapi_device` names the bound node at open time, which
/// is where VAAPI binding strength comes from (ADR 0052 §1), and the software
/// frames are uploaded explicitly — no implicit transfer, and `-rc_mode CQP` is
/// stated rather than left to the encoder's `auto` default.
#[tokio::test]
async fn vaapi_software_decode_uploads_nv12_to_the_bound_render_node() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let profile = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("nv12"), None);
    let request = vaapi_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_vaapi_device(vaapi_binding(dir.path()));

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    insta::assert_snapshot!(captured_argv(&args_path, dir.path()), @r"
    -hide_banner
    -nostdin
    -n
    -vaapi_device
    <DIR>/renderD129
    -i
    <DIR>/input.mkv
    -map
    0:V:0
    -map
    0:a?
    -map
    0:s?
    -map
    0:t?
    -c:v
    hevc_vaapi
    -rc_mode
    CQP
    -qp
    24
    -vf
    format=nv12,hwupload
    -c:a
    copy
    -c:s
    copy
    -c:t
    copy
    -map_metadata
    0
    -disposition:0
    +0
    -f
    matroska
    <DIR>/out.mkv
    ");
}

/// Spec §7 row 3 over row 1: Main10 differs from Main only in the uploaded surface
/// format and the named profile. `-profile:v main10` is passed **by name** because
/// `hevc_vaapi`'s `-profile` carries named constants (spec §2.2), so there is no
/// name-to-integer mapping layer to get wrong.
#[tokio::test]
async fn vaapi_software_decode_uploads_p010_and_names_main10_profile() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe_10bit(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let profile = profile_vaapi(
        voom_core::VideoDecodeMode::default(),
        Some("p010"),
        Some("main10"),
    );
    let request = vaapi_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_vaapi_device(vaapi_binding(dir.path()));

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    insta::assert_snapshot!(captured_argv(&args_path, dir.path()), @r"
    -hide_banner
    -nostdin
    -n
    -vaapi_device
    <DIR>/renderD129
    -i
    <DIR>/input.mkv
    -map
    0:V:0
    -map
    0:a?
    -map
    0:s?
    -map
    0:t?
    -c:v
    hevc_vaapi
    -rc_mode
    CQP
    -qp
    24
    -profile:v
    main10
    -vf
    format=p010,hwupload
    -c:a
    copy
    -c:s
    copy
    -c:t
    copy
    -map_metadata
    0
    -disposition:0
    +0
    -f
    matroska
    <DIR>/out.mkv
    ");
}

/// Spec §7 row 2, 8-bit. A VAAPI-decoded source is already in hardware frames, so
/// **no** filter is inserted: a `format=...,hwupload` here would download and
/// re-upload every frame. `-hwaccel_output_format vaapi` is what makes a silent
/// software-decode fallback impossible — `FFmpeg` errors instead (spec §2.2).
#[tokio::test]
async fn vaapi_hardware_decode_stays_in_hardware_frames_with_no_filter() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let profile = profile_vaapi(voom_core::VideoDecodeMode::vaapi(), Some("nv12"), None);
    let request = vaapi_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_vaapi_device(vaapi_binding(dir.path()));

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    insta::assert_snapshot!(captured_argv(&args_path, dir.path()), @r"
    -hide_banner
    -nostdin
    -n
    -hwaccel:V:0
    vaapi
    -hwaccel_device:V:0
    <DIR>/renderD129
    -hwaccel_output_format:V:0
    vaapi
    -i
    <DIR>/input.mkv
    -map
    0:V:0
    -map
    0:a?
    -map
    0:s?
    -map
    0:t?
    -c:v
    hevc_vaapi
    -rc_mode
    CQP
    -qp
    24
    -c:a
    copy
    -c:s
    copy
    -c:t
    copy
    -map_metadata
    0
    -disposition:0
    +0
    -f
    matroska
    <DIR>/out.mkv
    ");
}

/// Spec §7 row 3 over row 2. The decoder already produced 10-bit surfaces, so
/// Main10 hardware-decode adds only `-profile:v main10` and still inserts no
/// filter: the surface format is not ours to restate here.
#[tokio::test]
async fn vaapi_hardware_decode_main10_names_profile_without_a_filter() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe_10bit(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let profile = profile_vaapi(
        voom_core::VideoDecodeMode::vaapi(),
        Some("p010"),
        Some("main10"),
    );
    let request = vaapi_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_vaapi_device(vaapi_binding(dir.path()));

    run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap();

    insta::assert_snapshot!(captured_argv(&args_path, dir.path()), @r"
    -hide_banner
    -nostdin
    -n
    -hwaccel:V:0
    vaapi
    -hwaccel_device:V:0
    <DIR>/renderD129
    -hwaccel_output_format:V:0
    vaapi
    -i
    <DIR>/input.mkv
    -map
    0:V:0
    -map
    0:a?
    -map
    0:s?
    -map
    0:t?
    -c:v
    hevc_vaapi
    -rc_mode
    CQP
    -qp
    24
    -profile:v
    main10
    -c:a
    copy
    -c:s
    copy
    -c:t
    copy
    -map_metadata
    0
    -disposition:0
    +0
    -f
    matroska
    <DIR>/out.mkv
    ");
}

/// A `hevc_vaapi` request that reached a worker with no bound device must fail
/// before ffmpeg runs. The alternative — opening whatever VAAPI device happens to
/// be default — would encode on a device the scheduler never leased.
#[tokio::test]
async fn vaapi_request_on_an_unbound_worker_fails_before_ffmpeg_runs() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let profile = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("nv12"), None);
    let request = vaapi_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);

    let err = run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
        .await
        .unwrap_err();

    assert!(err.to_string().contains("hevc_vaapi"), "{err}");
    assert!(!args_path.exists(), "ffmpeg must not have been invoked");
}

/// VAAPI decode covers `h264`/`hevc`/`av1` only. An unsupported source codec is
/// reported against the codec, not silently decoded in software into the hardware
/// encoder — that would be the implicit fallback #409 forbids.
#[tokio::test]
async fn vaapi_hardware_decode_rejects_an_unsupported_source_codec() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
    let ffprobe = hevc_mkv_ffprobe(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let profile = profile_vaapi(voom_core::VideoDecodeMode::vaapi(), Some("nv12"), None);
    let request = vaapi_request(dir.path(), profile);
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT)
        .with_vaapi_device(vaapi_binding(dir.path()));
    let source = VideoTranscodeInput {
        width: 1920,
        height: 1080,
        codec: "vp9",
        pixel_format: "yuv420p",
        forced_subtitle_ordinals: &[],
        has_unnamed_subtitles: false,
        restated_tracks: &[],
        cover_art: &[],
        attachment_count: 0,
        statistics_tags: &[],
        unstated_colour: &[],
        unmarked_field_order: None,
        frame_rate: None,
        encoder_frame_rate: None,
        time_base: None,
        tags: &SourceTags::NONE,
    };

    let err = run_ffmpeg_transcode(&config, &request, source)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("vp9"), "{err}");
    assert!(!args_path.exists(), "ffmpeg must not have been invoked");
}

/// An unknown surface format must not reach ffmpeg. `nv12` and `p010` are the two
/// the descriptor allows and the two spec §2.2 verified; a software format name
/// like `yuv420p` here would silently produce a filter VAAPI cannot upload.
#[test]
fn vaapi_rejects_a_pixel_format_outside_the_surface_vocabulary() {
    let profile = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("yuv420p"), None);

    let err = video_filter_args(&profile, video_source(1920, 1080, &[]), false).unwrap_err();

    assert!(err.to_string().contains("yuv420p"), "{err}");
}

/// This slice generates no VAAPI scale filter (spec §7 records none), so a profile
/// whose dimension cap the source exceeds is refused up front. Ignoring the cap
/// would emit an over-cap output, and picking a filter shape the spec never
/// verified on hardware would be inventing one.
#[test]
fn vaapi_refuses_a_downscale_it_has_no_verified_filter_for() {
    let mut profile = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("nv12"), None);
    profile.max_width = Some(1280);
    profile.max_height = Some(720);

    let within = video_filter_args(&profile, video_source(1280, 720, &[]), false).unwrap();
    let err = video_filter_args(&profile, video_source(1920, 1080, &[]), false).unwrap_err();

    assert_eq!(
        within,
        vec![
            OsString::from("-vf"),
            OsString::from("format=nv12,hwupload")
        ]
    );
    assert!(err.to_string().contains("1920x1080"), "{err}");
    assert!(err.to_string().contains("hevc_vaapi"), "{err}");
}

/// A VAAPI profile names a hardware surface format, but the file ffmpeg writes
/// carries the software format that surface decodes to — spec §2.2 measured
/// `nv12` → `yuv420p` and `p010` → `yuv420p10le`. Comparing the surface name to
/// the file's format would reject every conforming VAAPI encode.
#[tokio::test]
async fn vaapi_output_verification_expects_the_file_format_not_the_surface_format() {
    let dir = tempfile::tempdir().unwrap();
    let (ffmpeg, _args_path) = arg_capture_ffmpeg(dir.path());
    tokio::fs::write(dir.path().join("input.mkv"), b"input")
        .await
        .unwrap();
    let eight_bit = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("nv12"), None);
    let ten_bit = profile_vaapi(
        voom_core::VideoDecodeMode::default(),
        Some("p010"),
        Some("main10"),
    );
    let binding = vaapi_binding(dir.path());

    let eight = FfmpegConfig::new(
        ffmpeg.clone(),
        hevc_mkv_ffprobe(dir.path()),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
    .with_vaapi_device(binding.clone());
    let probe = run_ffmpeg_transcode(
        &eight,
        &vaapi_request(dir.path(), eight_bit.clone()),
        video_source(1920, 1080, &[]),
    )
    .await
    .unwrap();
    assert_eq!(probe.pixel_format, "yuv420p");

    tokio::fs::remove_file(dir.path().join("out.mkv"))
        .await
        .unwrap();
    let ten = FfmpegConfig::new(
        ffmpeg.clone(),
        hevc_mkv_ffprobe_10bit(dir.path()),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
    .with_vaapi_device(binding.clone());
    let probe = run_ffmpeg_transcode(
        &ten,
        &vaapi_request(dir.path(), ten_bit),
        video_source(1920, 1080, &[]),
    )
    .await
    .unwrap();
    assert_eq!(probe.pixel_format, "yuv420p10le");

    // A 10-bit file under an 8-bit surface format is still a mismatch to report.
    tokio::fs::remove_file(dir.path().join("out.mkv"))
        .await
        .unwrap();
    let mismatched = FfmpegConfig::new(
        ffmpeg,
        hevc_mkv_ffprobe_10bit(dir.path()),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
    .with_vaapi_device(binding);
    let err = run_ffmpeg_transcode(
        &mismatched,
        &vaapi_request(dir.path(), eight_bit),
        video_source(1920, 1080, &[]),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("yuv420p"), "{err}");
}

#[test]
fn cover_art_hardware_input_options_select_primary() {
    let dir = tempfile::tempdir().unwrap();
    let base = FfmpegConfig::new(
        PathBuf::from("ffmpeg"),
        PathBuf::from("ffprobe"),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    for (config, profile) in [
        (
            base.clone().with_accelerator(nvidia_descriptor()),
            profile_nvenc(voom_core::VideoDecodeMode::nvidia()),
        ),
        (
            base.clone().with_vaapi_device(vaapi_binding(dir.path())),
            profile_vaapi(voom_core::VideoDecodeMode::vaapi(), Some("nv12"), None),
        ),
        (
            base.with_videotoolbox_device(videotoolbox_descriptor()),
            profile_videotoolbox(
                "hevc_videotoolbox",
                "hevc",
                "main",
                None,
                "yuv420p",
                voom_core::VideoDecodeMode::video_toolbox(),
            ),
        ),
    ] {
        let mut command = Command::new("ffmpeg");
        append_hardware_input_args(&mut command, &config, &profile, "h264", false).unwrap();
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|arg| arg == "-hwaccel:V:0"), "{args:?}");
        assert_eq!(
            args.iter().any(|arg| arg == "-hwaccel_output_format:V:0"),
            !profile.decode.is_nvidia(),
            "{args:?}"
        );
        assert!(
            !args.iter().any(|arg| matches!(
                arg.as_str(),
                "-hwaccel" | "-hwaccel_device" | "-hwaccel_output_format" | "-c:v"
            )),
            "{args:?}"
        );
        if profile.decode.is_nvidia() {
            assert!(args.windows(2).any(|args| args == ["-c:V:0", "h264_cuvid"]));
        }
    }
}

#[tokio::test]
async fn cover_art_forced_decoder_preserves_discovery() {
    let encode = ToolRunPurpose::Encode;
    let dir = tempfile::tempdir().unwrap();
    let config = FfmpegConfig::new(
        PathBuf::from("ffmpeg"),
        PathBuf::from("ffprobe"),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    let image = dir.path().join("cover.jpg");
    let source = dir.path().join("source.mkv");
    let output = dir.path().join("output.mp4");
    let mut command = Command::new(&config.ffmpeg_path);
    command
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=red:size=16x16",
            "-frames:v",
            "1",
        ])
        .arg(&image);
    run_ffmpeg_command(&config, command, encode).await.unwrap();
    let mut command = Command::new(&config.ffmpeg_path);
    command
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=blue:size=64x64:rate=1",
            "-frames:v",
            "1",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-attach",
        ])
        .arg(&image)
        .args([
            "-metadata:s:t",
            "filename=cover.jpg",
            "-metadata:s:t",
            "mimetype=image/jpeg",
        ])
        .arg(&source);
    run_ffmpeg_command(&config, command, encode).await.unwrap();
    let mut planned = Command::new(&config.ffmpeg_path);
    append_hardware_input_args(
        &mut planned,
        &config.clone().with_accelerator(nvidia_descriptor()),
        &profile_nvenc(voom_core::VideoDecodeMode::nvidia()),
        "h264",
        false,
    )
    .unwrap();
    let args: Vec<_> = planned
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut command = Command::new(&config.ffmpeg_path);
    command.args(["-v", "error"]);
    // Retain production stream selectors while substituting CPU-only option values.
    for pair in args.chunks_exact(2) {
        let value = match pair[0].as_str() {
            "-c:v" | "-c:V:0" => "h264",
            "-hwaccel" | "-hwaccel:V:0" => "none",
            "-hwaccel_device" | "-hwaccel_device:V:0" => "unused",
            "-hwaccel_output_format" | "-hwaccel_output_format:V:0" => "yuv420p",
            other => panic!("unexpected hardware input option {other}"),
        };
        command.arg(&pair[0]).arg(value);
    }
    command
        .arg("-i")
        .arg(&source)
        .args([
            "-map",
            "0:V:0",
            "-map",
            "0:1",
            "-c",
            "copy",
            "-disposition:v:1",
            "attached_pic",
        ])
        .arg(&output);
    run_ffmpeg_command(&config, command, encode).await.unwrap();
    let probe = probe_json(&config, &output).await.unwrap();
    let streams = probe["streams"].as_array().unwrap();
    assert_eq!(streams[0]["codec_name"], "h264");
    assert_eq!(streams[1]["codec_name"], "mjpeg");
    assert_eq!(streams[1]["width"], 16);
    assert_eq!(streams[1]["disposition"]["attached_pic"], 1);
}

/// Matroska statistics tags describe the source's data. A new encode must not inherit them;
/// a copied stream keeps them because they still describe it.
#[tokio::test]
async fn only_a_new_encode_drops_the_source_statistics_tags() {
    for (copy_video, expected) in [(false, 1), (true, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
        let ffprobe = hevc_mkv_ffprobe(dir.path());
        tokio::fs::write(dir.path().join("input.mkv"), b"input")
            .await
            .unwrap();
        let mut request = basic_request(dir.path(), "mkv", "hevc", profile_x265());
        request.copy_video = copy_video;
        let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);
        let tags = ["BPS-eng".to_owned()];
        let mut source = video_source(1920, 1080, &[]);
        source.statistics_tags = &tags;

        run_ffmpeg_transcode(&config, &request, source)
            .await
            .unwrap();

        let args = std::fs::read_to_string(args_path).unwrap();
        let cleared = args.matches("-metadata:s:v:0\nBPS-eng=\n").count();
        assert_eq!(cleared, expected, "{args}");
    }
}

#[test]
fn nvidia_decode_marks_unstated_colour_as_unknown_before_any_other_filter() {
    let mut source = video_source(1920, 1080, &[]);
    source.unstated_colour = &["colorspace", "color_trc"];

    let nvidia = profile_nvenc(voom_core::VideoDecodeMode::nvidia());
    let args = video_filter_args(&nvidia, source, false).unwrap();
    assert_eq!(
        args[1],
        "setparams=colorspace=unknown:color_trc=unknown,format=nv12"
    );

    // Software decoding reports missing colour information correctly by itself.
    let software = profile_nvenc(voom_core::VideoDecodeMode::default());
    let args = video_filter_args(&software, source, false).unwrap();
    assert_eq!(args[1], "format=nv12");
}

/// The worker never picks a bit depth itself: a job without one predates ADR 0165.
#[test]
fn hardware_encoders_refuse_a_job_without_a_pixel_format() {
    let mut nvenc = profile_nvenc(voom_core::VideoDecodeMode::default());
    nvenc.pixel_format = None;
    let mut vaapi = profile_vaapi(voom_core::VideoDecodeMode::default(), None, None);
    vaapi.pixel_format = None;
    for profile in [nvenc, vaapi] {
        let error = video_filter_args(&profile, video_source(1920, 1080, &[]), false).unwrap_err();
        assert!(error.to_string().contains("plan the file again"), "{error}");
    }
}

const BWDIF: &str = "bwdif=mode=send_frame:parity=auto:deint=interlaced";

/// The scaler would mix the two fields of an interlaced frame, and a GPU upload would hide the
/// frame from the filter.
#[test]
fn every_encoder_deinterlaces_before_scaling_and_upload() {
    let software = voom_core::VideoDecodeMode::default();
    let scale = "scale='min(1280,iw)':'min(720,ih)':force_original_aspect_ratio=decrease,\
                 scale=trunc(iw/2)*2:trunc(ih/2)*2";
    let capped = |mut profile: TranscodeVideoProfile| {
        profile.max_width = Some(1280);
        profile.max_height = Some(720);
        profile
    };
    for (mut profile, expected) in [
        (profile_x265(), BWDIF.to_owned()),
        (capped(profile_x265()), format!("{BWDIF},{scale}")),
        (
            capped(profile_nvenc(voom_core::VideoDecodeMode::nvidia())),
            format!("setparams=colorspace=unknown,{BWDIF},{scale},format=nv12"),
        ),
        (
            profile_vaapi(software, Some("nv12"), None),
            format!("{BWDIF},format=nv12,hwupload"),
        ),
        (
            profile_videotoolbox(
                "hevc_videotoolbox",
                "hevc",
                "main",
                None,
                "yuv420p",
                software,
            ),
            format!("{BWDIF},format=nv12"),
        ),
    ] {
        profile.deinterlace = voom_core::DeinterlaceMode::Auto;
        let mut source = video_source(1920, 1080, &[]);
        source.unstated_colour = &["colorspace"];
        let args = video_filter_args(&profile, source, false).unwrap();
        assert_eq!(args[1], OsString::from(&expected), "{}", profile.name);

        source.unmarked_field_order = Some("bff");
        let args = video_filter_args(&profile, source, false).unwrap();
        let expected = expected.replace(BWDIF, &format!("setfield=bff,{BWDIF}"));
        assert_eq!(args[1], OsString::from(expected), "{}", profile.name);

        profile.deinterlace = voom_core::DeinterlaceMode::Off;
        let args = video_filter_args(&profile, source, false).unwrap();
        let filters = args.get(1).map(|arg| arg.to_string_lossy().into_owned());
        assert!(!filters.unwrap_or_default().contains("setfield"));
    }
}

/// Writes the arguments of each run to `runs`, one run per line, and then does what `script` says.
/// `$check` is `yes` in the test encode.
fn logging_ffmpeg(dir: &Path, script: &str) -> PathBuf {
    stub_bin(
        dir,
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s \\n' \"$*\" >>\"${{0%/*}}/runs\" || exit 1\n\
             check=no\n\
             case \"$*\" in *testsrc2*) check=yes ;; esac\n{script}\n\
             for last; do :; done\n[ \"$last\" = - ] || : >\"$last\"\n"
        ),
    )
}

fn runs(dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(dir.join("runs")).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

fn options(options: &[(&str, &str)]) -> voom_core::EncoderOptions {
    voom_core::EncoderOptions::from_pairs(
        options
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    )
    .unwrap()
}

#[tokio::test]
async fn encoder_options_are_tried_once_before_the_first_encode_that_needs_them() {
    let dir = tempfile::Builder::new()
        .prefix("encoder options ")
        .tempdir()
        .unwrap();
    let config = FfmpegConfig::new(
        logging_ffmpeg(dir.path(), ""),
        hevc_mkv_ffprobe(dir.path()),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    let mut request = basic_request(dir.path(), "mkv", "hevc", profile_x265());
    request.profile.max_width = Some(1920);
    let source = video_source(3840, 2160, &[]);

    run_ffmpeg_transcode(&config, &request, source)
        .await
        .unwrap();
    assert_eq!(runs(dir.path()).len(), 1, "no options, no test");

    request.profile.encoder_options = options(&[("sao", "0"), ("deblock", "-1,-1")]);
    run_ffmpeg_transcode(&config, &request, source)
        .await
        .unwrap();
    // Another file, in a copy of the configuration.
    run_ffmpeg_transcode(&config.clone(), &request, source)
        .await
        .unwrap();
    request.profile.encoder_options = options(&[("sao", "1")]);
    run_ffmpeg_transcode(&config, &request, source)
        .await
        .unwrap();
    request.copy_video = true;
    run_ffmpeg_transcode(&config, &request, source)
        .await
        .unwrap();

    let runs = runs(dir.path());
    let checks: Vec<bool> = runs.iter().map(|run| run.contains("testsrc2")).collect();
    assert_eq!(checks, [false, true, false, false, true, false, false]);
    assert_eq!(
        runs[1],
        "-hide_banner -nostdin -f lavfi -i testsrc2=size=640x360:rate=25 -c:v libx265 -crf 23 \
         -preset medium -x265-params deblock=-1,-1:sao=0 -frames:v 10 -f null - "
    );
    assert!(
        runs[2].contains("-x265-params deblock=-1,-1:sao=0"),
        "{}",
        runs[2]
    );
}

#[tokio::test]
async fn an_option_the_encoder_ignores_never_gives_a_result() {
    let ignored = "echo 'x265 [warning]: --tskip disabled, requires --rdlevel 3 or higher' >&2";
    for (script, encodes) in [
        (format!("[ $check = no ] || {ignored}"), 0),
        (format!("[ $check = yes ] || {ignored}"), 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = FfmpegConfig::new(
            logging_ffmpeg(dir.path(), &script),
            hevc_mkv_ffprobe(dir.path()),
            "test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        );
        let mut request = basic_request(dir.path(), "mkv", "hevc", profile_x265());
        request.profile.encoder_options = options(&[("tskip", "1")]);

        let error = run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
            .await
            .unwrap_err();

        assert!(
            matches!(&error, FfmpegError::RequestRejected(text) if text.contains("--tskip disabled")),
            "{error}"
        );
        assert_eq!(runs(dir.path()).len(), 1 + encodes, "{script}");
    }
}

#[tokio::test]
async fn a_failed_test_encode_is_permanent_only_when_the_encoder_refused_the_options() {
    for (message, end, permanent) in [
        (
            "[libsvtav1 @ 0x1] Error setting encoder parameters: bad parameter (0x80001005)",
            "exit 1",
            true,
        ),
        (
            "x265 [error]: max cu size must be 16, 32, or 64",
            "exit 1",
            true,
        ),
        (
            "[libaom-av1 @ 0x1] aq-mode: Invalid parameter",
            "exit 1",
            true,
        ),
        (
            "[hevc_nvenc @ 0x1] Error setting option b_ref_mode to value 9.",
            "exit 1",
            true,
        ),
        (
            "[hevc_nvenc @ 0x1] InitializeEncoder failed: invalid param (8): Invalid Level.",
            "exit 1",
            true,
        ),
        (
            "[hevc_nvenc @ 0x1] OpenEncodeSessionEx failed: out of memory (10)",
            "exit 1",
            false,
        ),
        (
            "[hevc_nvenc @ 0x1] dl_fn->cuda_dl->cuInit(0) failed -> CUDA_ERROR_NO_DEVICE",
            "exit 1",
            false,
        ),
        ("x265 [error]: malloc of size 100 failed", "exit 1", false),
        ("Svt[error]: Instance 1: allocation failed", "exit 1", false),
        (
            "x265 [error]: Unable to initialize encoder",
            "kill -SEGV $$",
            false,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = FfmpegConfig::new(
            logging_ffmpeg(
                dir.path(),
                // `FFmpeg` adds the second line whatever the cause is.
                &format!(
                    "echo '{message}\nTask finished with error code: -22 (Invalid argument)' >&2; {end}"
                ),
            ),
            hevc_mkv_ffprobe(dir.path()),
            "test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        );
        let mut request = basic_request(dir.path(), "mkv", "hevc", profile_x265());
        request.profile.encoder_options = options(&[("sao", "1")]);
        for attempt in 1..=2 {
            let error = run_ffmpeg_transcode(&config, &request, video_source(1920, 1080, &[]))
                .await
                .unwrap_err();
            assert_eq!(
                matches!(error, FfmpegError::RequestRejected(_)),
                permanent,
                "{error}"
            );
            assert!(error.to_string().contains(message), "{error}");
            assert_eq!(
                error
                    .to_string()
                    .starts_with("ffmpeg was ended by signal 11 in the test encode"),
                end.starts_with("kill"),
                "{error}"
            );
            assert_eq!(
                matches!(error, FfmpegError::Crashed(_)),
                end.starts_with("kill")
            );
            assert_eq!(runs(dir.path()).len(), attempt, "a failure is tried again");
        }
    }
}

#[test]
fn nvenc_gets_a_bit_rate_limit_for_the_size_of_the_encoded_picture() {
    let limit = |profile: &TranscodeVideoProfile, (width, height)| {
        let args = codec_args(profile, video_source(width, height, &[]), false).unwrap();
        let at = args.iter().position(|arg| arg == "-maxrate")?;
        assert_eq!(args.iter().filter(|arg| *arg == "-maxrate").count(), 1);
        Some(args[at + 1].to_str().unwrap().to_owned())
    };
    let mut nvenc = profile_nvenc(voom_core::VideoDecodeMode::default());
    nvenc.codec_level = None;
    for (picture, expected) in [
        ((320, 240), "30M"),
        ((1920, 1088), "30M"),
        ((1080, 1920), "30M"),
        ((2048, 1088), "30M"),
        ((2050, 1088), "100M"),
        ((4096, 2176), "100M"),
        ((4098, 2176), "240M"),
        ((7680, 4320), "240M"),
    ] {
        assert_eq!(
            limit(&nvenc, picture).as_deref(),
            Some(expected),
            "{picture:?}"
        );
    }
    for (picture, frame_rate, expected) in [
        ((1920, 1080), (24_000, 1001), "30M"),
        ((1920, 1080), (120, 1), "30M"),
        ((1920, 1080), (150, 1), "100M"),
        ((3840, 2160), (120, 1), "100M"),
        ((3840, 2160), (300, 1), "240M"),
    ] {
        let mut source = video_source(picture.0, picture.1, &[]);
        source.encoder_frame_rate = Some(frame_rate);
        let args = codec_args(&nvenc, source, false).unwrap();
        let at = args.iter().position(|arg| arg == "-maxrate").unwrap();
        assert_eq!(args[at + 1], expected, "{picture:?} {frame_rate:?}");
    }
    let mut scaled = nvenc.clone();
    scaled.max_height = Some(1080);
    assert_eq!(limit(&scaled, (3840, 2160)).as_deref(), Some("30M"));

    let mut stated = nvenc.clone();
    stated.tuning.maxrate_kbps = Some(8_000);
    assert_eq!(limit(&stated, (3840, 2160)).as_deref(), Some("8000k"));
    let mut lossless = nvenc.clone();
    lossless.tune = Some("lossless".to_owned());
    assert_eq!(limit(&lossless, (1920, 1080)), None);
    let mut level = nvenc;
    level.codec_level = Some("4.1".to_owned());
    assert_eq!(limit(&level, (1920, 1080)), None);
    assert_eq!(limit(&profile_x265(), (1920, 1080)), None);
}

/// The test picture needs no hardware decoder, scaling or deinterlacing.
#[test]
fn the_nvenc_test_encode_reads_a_generated_picture_on_the_assigned_gpu() {
    let mut profile = profile_nvenc(voom_core::VideoDecodeMode::nvidia());
    profile.max_width = Some(1280);
    profile.deinterlace = voom_core::DeinterlaceMode::Auto;
    profile.encoder_options = options(&[("multipass", "fullres")]);
    let config = FfmpegConfig::new(
        "ffmpeg".into(),
        "ffprobe".into(),
        "8".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
    .with_accelerator(nvidia_descriptor());
    let source = video_source(1920, 1080, &[]);
    let codec_args = codec_args(&profile, source, false).unwrap();

    let command = settings_check_command(&config, &profile, source, &codec_args).unwrap();

    let command = command.as_std();
    let args: Vec<_> = command.get_args().filter_map(|arg| arg.to_str()).collect();
    let args = args.join(" ");
    assert!(
        args.starts_with("-hide_banner -nostdin -f lavfi -i testsrc2"),
        "{args}"
    );
    assert!(args.contains(" -multipass fullres "), "{args}");
    assert!(!args.contains("scale") && !args.contains("bwdif"), "{args}");
    assert!(args.contains(" -vf format="), "{args}");
    assert!(
        command
            .get_envs()
            .any(|(name, _)| name == "CUDA_VISIBLE_DEVICES")
    );
}

#[test]
fn no_frame_is_dropped_or_repeated_before_a_score() {
    let mut request = basic_request(Path::new("/"), "mkv", "hevc", profile_x265());
    assert_eq!(frame_pass_args(&request), [""; 0]);
    request.keep_every_frame = true;
    assert_eq!(frame_pass_args(&request), ["-fps_mode:v:0", "passthrough"]);
}
