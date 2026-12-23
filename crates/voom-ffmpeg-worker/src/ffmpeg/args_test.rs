use std::ffi::OsString;
use voom_worker_protocol::TranscodeVideoProfile;

use super::*;
use crate::ffmpeg::FfmpegError;
use crate::ffmpeg::ffmpeg_test_support::{
    profile_1080p, profile_libaom, profile_svtav1, profile_vaapi, profile_x265_main10,
};

#[test]
fn h264_mp4_uses_avc1_tag() {
    assert_eq!(
        container_args("mp4", "h264").unwrap(),
        ["-f", "mp4", "-tag:v", "avc1"].map(OsString::from)
    );
}

#[test]
fn video_codec_args_copy_video_emits_copy() {
    let profile = TranscodeVideoProfile::default_hevc();
    let args = video_codec_args(&profile, true).unwrap();
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(strs, &["-c:v", "copy"]);
}

#[test]
fn video_codec_args_x265_emits_required_flags() {
    let profile = TranscodeVideoProfile::default_hevc();
    let args = video_codec_args(&profile, false).unwrap();
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert!(strs.contains(&"-c:v"));
    assert!(strs.contains(&"libx265"));
    assert!(strs.contains(&"-crf"));
    assert!(strs.contains(&"23"));
    assert!(strs.contains(&"-preset"));
    assert!(strs.contains(&"medium"));
}

#[test]
fn video_codec_args_x265_optional_flags_emitted_when_set() {
    let profile = profile_x265_main10();
    let args = video_codec_args(&profile, false).unwrap();
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert!(strs.contains(&"-profile:v"));
    assert!(strs.contains(&"main10"));
    assert!(strs.contains(&"-pix_fmt"));
    assert!(strs.contains(&"yuv420p10le"));
}

#[test]
fn video_codec_args_svtav1_emits_preset_and_no_cpu_used() {
    let profile = profile_svtav1();
    let args = video_codec_args(&profile, false).unwrap();
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert!(strs.contains(&"libsvtav1"));
    assert!(strs.contains(&"-preset"));
    assert!(strs.contains(&"8"));
    assert!(!strs.contains(&"-cpu-used"));
    assert!(!strs.contains(&"-b:v"));
}

#[test]
fn video_codec_args_libaom_emits_cpu_used_and_bitrate_zero() {
    let profile = profile_libaom();
    let args = video_codec_args(&profile, false).unwrap();
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert!(strs.contains(&"libaom-av1"));
    assert!(strs.contains(&"-cpu-used"));
    assert!(strs.contains(&"4"));
    assert!(strs.contains(&"-b:v"));
    assert!(strs.contains(&"0"));
    assert!(!strs.contains(&"-preset"));
}

#[test]
fn video_codec_args_unknown_encoder_is_error() {
    let mut profile = TranscodeVideoProfile::default_hevc();
    profile.encoder = "libx264".to_owned();
    let err = video_codec_args(&profile, false).unwrap_err();
    assert!(matches!(err, FfmpegError::RequestRejected(_)));
}

#[test]
fn container_args_mkv_emits_matroska() {
    let args = container_args("mkv", "hevc").unwrap();
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(strs, &["-f", "matroska"]);
}

#[test]
fn container_args_mp4_hevc_tags_hvc1() {
    let args = container_args("mp4", "hevc").unwrap();
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert!(strs.contains(&"mp4"));
    assert!(strs.contains(&"-tag:v"));
    assert!(strs.contains(&"hvc1"));
}

#[test]
fn container_args_mp4_av1_tags_av01() {
    let args = container_args("mp4", "av1").unwrap();
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert!(strs.contains(&"mp4"));
    assert!(strs.contains(&"-tag:v"));
    assert!(strs.contains(&"av01"));
}

#[test]
fn container_args_mp4_unsupported_codec_is_error() {
    let err = container_args("mp4", "vp9").unwrap_err();
    assert!(matches!(err, FfmpegError::RequestRejected(_)));
}

#[test]
fn container_args_unsupported_container_is_error() {
    let err = container_args("webm", "hevc").unwrap_err();
    assert!(matches!(err, FfmpegError::RequestRejected(_)));
}

#[test]
fn scale_args_not_emitted_when_within_cap() {
    let profile = profile_1080p(); // max 1920x1080
    assert!(cpu_filter_args(&profile, 1280, 720, None).is_empty());
    assert!(cpu_filter_args(&profile, 1920, 1080, None).is_empty());
}

#[test]
fn scale_args_emitted_when_exceeds_cap() {
    let profile = profile_1080p(); // max 1920x1080
    let args = cpu_filter_args(&profile, 3840, 2160, None);
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(strs[0], "-vf");
    assert!(strs[1].contains("scale="));
    assert!(strs[1].contains("min("));
    assert!(strs[1].contains("trunc("));
}

#[test]
fn scale_args_not_emitted_when_no_cap_set() {
    let profile = TranscodeVideoProfile::default_hevc(); // no max_width/max_height
    assert!(cpu_filter_args(&profile, 9999, 9999, None).is_empty());
}

#[test]
fn scale_args_emitted_for_width_only_cap_when_source_wider() {
    let mut profile = profile_1080p();
    profile.max_width = Some(1920);
    profile.max_height = None;
    let args = cpu_filter_args(&profile, 3840, 1080, None);
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(strs[0], "-vf");
    assert!(strs[1].contains("min(1920,iw)"));
}

#[test]
fn scale_args_emitted_for_height_only_cap_when_source_taller() {
    let mut profile = profile_1080p();
    profile.max_width = None;
    profile.max_height = Some(1080);
    let args = cpu_filter_args(&profile, 1920, 2160, None);
    let strs: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(strs[0], "-vf");
    assert!(strs[1].contains("min(1080,ih)"));
}

#[test]
fn scale_args_not_emitted_for_single_cap_within_bound() {
    let mut profile = profile_1080p();
    profile.max_width = Some(1920);
    profile.max_height = None;
    assert!(cpu_filter_args(&profile, 1280, 9999, None).is_empty());
}

/// Rate control is stated on every VAAPI shape, never inherited. `auto` is
/// `-rc_mode`'s `FFmpeg` default, so relying on it would let rate-control behavior
/// move with an `FFmpeg` or driver upgrade (ADR 0052 §5).
#[test]
fn vaapi_always_states_rc_mode_cqp_and_never_relies_on_auto() {
    for decode in [
        voom_core::VideoDecodeMode::default(),
        voom_core::VideoDecodeMode::vaapi(),
    ] {
        for codec_profile in [None, Some("main"), Some("main10")] {
            let profile = profile_vaapi(decode, Some("nv12"), codec_profile);
            let args = video_codec_args(&profile, false).unwrap();
            let rc_mode = args.iter().position(|arg| arg == "-rc_mode").unwrap();
            assert_eq!(args[rc_mode + 1], "CQP");
            assert!(!args.iter().any(|arg| arg == "auto"), "{args:?}");
        }
    }
}

/// `codec_profile` reaches `-profile:v` verbatim. `hevc_vaapi`'s `-profile` is an
/// int-typed `AVOption` carrying named constants, so `FFmpeg` resolves `main10`
/// itself and rejects an unknown name — which is the behavior we want. A
/// name-to-integer table here would be a second place to keep correct.
#[test]
fn vaapi_passes_codec_profile_by_name_with_no_integer_mapping() {
    for (codec_profile, integer) in [("main", "1"), ("main10", "2")] {
        let profile = profile_vaapi(
            voom_core::VideoDecodeMode::default(),
            Some("nv12"),
            Some(codec_profile),
        );
        let args = video_codec_args(&profile, false).unwrap();
        let at = args.iter().position(|arg| arg == "-profile:v").unwrap();
        assert_eq!(args[at + 1], codec_profile);
        assert!(!args.iter().any(|arg| arg == integer), "{args:?}");
    }
}

/// The uploaded surface format already selects Main or Main10 (spec §2.2), so an
/// unconditional `-profile:v` would invent a value the operator never chose.
#[test]
fn vaapi_omits_profile_when_the_operator_set_none() {
    let profile = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("p010"), None);

    let args = video_codec_args(&profile, false).unwrap();

    assert!(!args.iter().any(|arg| arg == "-profile:v"), "{args:?}");
}

/// `codec_level` is outside the VAAPI vocabulary: `HEVC_VAAPI`'s `codec_levels` is
/// empty, so descriptor validation rejects it first. Reaching the builder with one
/// set means validation was bypassed — drop it silently and the operator's stated
/// level would vanish from a command that claims to honor the profile.
#[test]
fn vaapi_never_emits_level_and_refuses_a_profile_that_sets_one() {
    let clean = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("nv12"), None);
    let args = video_codec_args(&clean, false).unwrap();
    assert!(!args.iter().any(|arg| arg == "-level"), "{args:?}");

    let mut leveled = clean;
    leveled.codec_level = Some("5.1".to_owned());

    let err = video_codec_args(&leveled, false).unwrap_err();

    assert!(err.to_string().contains("codec_level"), "{err}");
    assert!(err.to_string().contains("5.1"), "{err}");
}

/// Issue #409's hard rule: a VAAPI failure is a failure. No error path may fall
/// back to a software encoder, so every rejected VAAPI request must name no
/// encoder at all rather than a substituted one.
#[test]
fn no_vaapi_failure_path_substitutes_a_software_encoder() {
    let software_encoders = ["libx265", "libsvtav1", "libaom-av1"];
    let mut no_quality = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("nv12"), None);
    no_quality.qp = None;
    let mut leveled = profile_vaapi(voom_core::VideoDecodeMode::default(), Some("nv12"), None);
    leveled.codec_level = Some("5.1".to_owned());

    for profile in [no_quality, leveled] {
        let err = video_codec_args(&profile, false).unwrap_err();
        for encoder in software_encoders {
            assert!(!err.to_string().contains(encoder), "{err}");
        }
    }
    for pixel_format in [Some("nv12"), Some("p010"), None] {
        let profile = profile_vaapi(voom_core::VideoDecodeMode::default(), pixel_format, None);
        let args = video_codec_args(&profile, false).unwrap();
        for encoder in software_encoders {
            assert!(!args.iter().any(|arg| arg == encoder), "{args:?}");
        }
    }
}

#[test]
fn codec_level_is_passed_in_the_form_each_software_encoder_obeys() {
    let mut x265 = TranscodeVideoProfile::default_hevc();
    x265.codec_level = Some("5.1".to_owned());
    let args = video_codec_args(&x265, false).unwrap();
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-x265-params", "level-idc=5.1"]),
        "{args:?}"
    );
    assert!(!args.contains(&OsString::from("-level")), "{args:?}");

    let mut svtav1 = profile_svtav1();
    svtav1.tune = None;
    svtav1.codec_level = Some("5.1".to_owned());
    let args = video_codec_args(&svtav1, false).unwrap();
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-svtav1-params", "level=51"]),
        "{args:?}"
    );
}
