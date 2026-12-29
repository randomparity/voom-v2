use crate::ffmpeg::InputProbe;
use voom_worker_protocol::{TranscodeVideoProfile, VideoHardwareAssignment};

use super::*;
use crate::handler::TranscodeVideoError;
use crate::handler::handler_test_support::{
    config, input_probe_with_codec, request, vaapi_binding,
};

/// A `hevc_vaapi` profile with a VAAPI decode mode, as migration 0032 stores one.
fn vaapi_profile(decode: voom_core::VideoDecodeMode) -> TranscodeVideoProfile {
    TranscodeVideoProfile {
        name: "hevc-vaapi".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "hevc_vaapi".to_owned(),
        crf: None,
        cq: None,
        qp: Some(24),
        bitrate_kbps: None,
        preset: None,
        tune: None,
        codec_profile: None,
        codec_level: None,
        pixel_format: Some("nv12".to_owned()),
        max_width: None,
        max_height: None,
        decode,
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
        copy_compatible: false,
    }
}

#[tokio::test]
async fn one_shot_nvenc_request_requires_configured_run_local_worker() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile.encoder = "hevc_nvenc".to_owned();
    request.profile.crf = None;
    request.profile.cq = Some(22);
    request.profile.preset = Some("p5".to_owned());

    let source = InputProbe {
        video_stream_index: 0,
        duration_ms: Some(1000),
        width: 1920,
        height: 1080,
        codec: "h264".to_owned(),
        pixel_format: "yuv420p".to_owned(),
        codec_profile: None,
        codec_level: None,
        video_stream_count: 1,
        cover_art: Vec::new(),
        attachment_count: 0,
        statistics_tags: Vec::new(),
        unstated_colour: Vec::new(),
        unmarked_field_order: None,
        frame_rate: None,
        encoder_frame_rate: None,
        time_base: None,
        is_hdr: false,
        tags: crate::ffmpeg::SourceTags::NONE,
        forced_subtitle_ordinals: Vec::new(),
        has_unnamed_subtitles: false,
        restated_tracks: Vec::new(),
    };
    let err = validate_video_hardware_binding(&request, &config(dir.path()), &source).unwrap_err();

    assert!(
        err.to_string()
            .contains("voom worker run-local --kind ffmpeg --nvidia-device GPU-<uuid>")
    );
}

/// A VAAPI transcode is only legal on a worker the scheduler bound to a device.
/// An unassigned one used to be treated as merely "non-software" and rejected with
/// the software worker's message, which told the operator nothing about VAAPI.
#[tokio::test]
async fn one_shot_vaapi_request_requires_configured_run_local_worker() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile = vaapi_profile(voom_core::VideoDecodeMode::default());

    let err = validate_video_hardware_binding(
        &request,
        &config(dir.path()),
        &input_probe_with_codec("h264"),
    )
    .unwrap_err();

    assert!(
        err.to_string()
            .contains("voom worker run-local --kind ffmpeg --vaapi-device"),
        "{err}"
    );
}

/// The assignment must name the device this worker actually bound. VAAPI identity
/// is the PCI address (ADR 0052 §1), so both it and the derived token are checked:
/// a mismatch means the scheduler leased a different device than the one
/// `-vaapi_device` would open.
#[tokio::test]
async fn vaapi_assignment_for_another_device_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile = vaapi_profile(voom_core::VideoDecodeMode::default());
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:03:00.0",
        "0000:03:00.0",
    ));
    let config = config(dir.path()).with_vaapi_device(vaapi_binding(
        dir.path(),
        vec!["h264".to_owned(), "hevc".to_owned()],
    ));

    let err = validate_video_hardware_binding(&request, &config, &input_probe_with_codec("h264"))
        .unwrap_err();

    assert!(err.to_string().contains("0000:03:00.0"), "{err}");
    assert!(err.to_string().contains("0000:f4:00.0"), "{err}");
}

#[tokio::test]
async fn assigned_vaapi_work_on_an_unbound_worker_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile = vaapi_profile(voom_core::VideoDecodeMode::default());
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:f4:00.0",
        "0000:f4:00.0",
    ));

    let err = validate_video_hardware_binding(
        &request,
        &config(dir.path()),
        &input_probe_with_codec("h264"),
    )
    .unwrap_err();

    assert!(err.to_string().contains("unbound"), "{err}");
}

/// Advertised decode capability is probe-proven per codec (ADR 0052 §2), so a
/// `vaapi`-decode request for a codec this driver build never decoded must fail
/// rather than let ffmpeg discover it mid-encode.
#[tokio::test]
async fn vaapi_decode_requires_a_probe_proven_decoder_for_the_source_codec() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile = vaapi_profile(voom_core::VideoDecodeMode::vaapi());
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:f4:00.0",
        "0000:f4:00.0",
    ));
    let config =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));

    validate_video_hardware_binding(&request, &config, &input_probe_with_codec("hevc")).unwrap();
    let err = validate_video_hardware_binding(&request, &config, &input_probe_with_codec("av1"))
        .unwrap_err();

    assert!(err.to_string().contains("av1"), "{err}");
    assert!(err.to_string().contains("0000:f4:00.0"), "{err}");
}

/// `h265` is the alias `vaapi_video_decode_codec` folds onto `hevc`, and the planner
/// and scheduler both compare through it. An exact string test here accepted a
/// narrower set than they did, so a source ffprobe spells that way was planned,
/// scheduled, and then refused by the worker for a decoder the device had proven.
#[tokio::test]
async fn vaapi_decode_accepts_the_source_codec_alias_the_planner_accepts() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile = vaapi_profile(voom_core::VideoDecodeMode::vaapi());
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:f4:00.0",
        "0000:f4:00.0",
    ));
    let config =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));

    validate_video_hardware_binding(&request, &config, &input_probe_with_codec("h265")).unwrap();
    validate_video_hardware_binding(&request, &config, &input_probe_with_codec("HEVC")).unwrap();

    // Still refuses a codec the device genuinely never probed.
    let err = validate_video_hardware_binding(&request, &config, &input_probe_with_codec("av1"))
        .unwrap_err();
    assert!(err.to_string().contains("av1"), "{err}");
}

/// A VAAPI-decoded source reaches the encoder as hardware frames at the depth the
/// *decoder* chose, because `vaapi_filter_args` deliberately emits no `-vf` on
/// that path. Pairing a 10-bit source with an 8-bit surface therefore cannot be
/// reconciled anywhere downstream: on real hardware `hevc_vaapi` answers
/// `No usable encoding profile found`, which reaches the operator as a worker
/// crash wrapping an `FFmpeg` dump instead of a typed, actionable config error.
#[tokio::test]
async fn vaapi_decode_rejects_a_source_whose_bit_depth_the_surface_cannot_carry() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile = vaapi_profile(voom_core::VideoDecodeMode::vaapi());
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:f4:00.0",
        "0000:f4:00.0",
    ));
    let config =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));
    let mut ten_bit = input_probe_with_codec("hevc");
    ten_bit.pixel_format = "yuv420p10le".to_owned();

    let err = validate_video_hardware_binding(&request, &config, &ten_bit).unwrap_err();

    assert!(
        matches!(err, TranscodeVideoError::ConfigInvalid { .. }),
        "expected ConfigInvalid, got: {err}"
    );
    assert!(err.to_string().contains("yuv420p10le"), "{err}");
    assert!(err.to_string().contains("nv12"), "{err}");
}

/// The check pins depth, not format spelling: `p010` surfaces carry the 10-bit
/// source the previous test rejects. Planning always names a surface, so a job without
/// one is refused rather than read as 8-bit (ADR 0165).
#[tokio::test]
async fn vaapi_decode_accepts_each_surface_that_matches_the_source_bit_depth() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile = vaapi_profile(voom_core::VideoDecodeMode::vaapi());
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:f4:00.0",
        "0000:f4:00.0",
    ));
    let config =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));
    let eight_bit = input_probe_with_codec("hevc");
    let mut ten_bit = input_probe_with_codec("hevc");
    ten_bit.pixel_format = "yuv420p10le".to_owned();

    validate_video_hardware_binding(&request, &config, &eight_bit).unwrap();

    request.profile.pixel_format = Some("p010".to_owned());
    validate_video_hardware_binding(&request, &config, &ten_bit).unwrap();

    request.profile.pixel_format = None;
    validate_video_hardware_binding(&request, &config, &eight_bit).unwrap_err();
}

/// Software decode uploads through `format=<surface>,hwupload`, which converts the
/// frame before it reaches the device. A depth change there is the operator asking
/// for exactly that conversion, so the check must not fire.
#[tokio::test]
async fn software_decode_into_a_vaapi_encoder_still_allows_a_depth_change() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    request.profile = vaapi_profile(voom_core::VideoDecodeMode::default());
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:f4:00.0",
        "0000:f4:00.0",
    ));
    let config =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));
    let mut ten_bit = input_probe_with_codec("hevc");
    ten_bit.pixel_format = "yuv420p10le".to_owned();

    validate_video_hardware_binding(&request, &config, &ten_bit).unwrap();
}

/// ADR 0049 §5, applied to the new backend: a device-bound worker does not run
/// software video work, so it cannot occupy a GPU with an encode any worker could
/// have done. The software branch tests `config.accelerator()`, so a config that
/// did not represent a bound VAAPI device would read as unaccelerated here and
/// **accept** the assignment — the silent software fallback #409 forbids, with the
/// GPU idle and the queue none the wiser.
///
/// The same software request must still be accepted by a genuinely unbound worker,
/// with or without an explicit software assignment: refusing there would strand
/// every software transcode.
#[tokio::test]
async fn a_vaapi_bound_worker_refuses_software_video_work() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    let mut request = request(dir.path(), &input).await;
    let bound =
        config(dir.path()).with_vaapi_device(vaapi_binding(dir.path(), vec!["hevc".to_owned()]));
    let unbound = config(dir.path());

    let err = validate_video_hardware_binding(&request, &bound, &input_probe_with_codec("hevc"))
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("software video work requires an unbound software worker"),
        "{err}"
    );
    validate_video_hardware_binding(&request, &unbound, &input_probe_with_codec("hevc")).unwrap();
    request.hardware_assignment = Some(VideoHardwareAssignment::software());
    validate_video_hardware_binding(&request, &unbound, &input_probe_with_codec("hevc")).unwrap();
    assert!(
        validate_video_hardware_binding(&request, &bound, &input_probe_with_codec("hevc")).is_err()
    );
}
