use voom_core::ErrorCode;

use super::*;
use crate::handler::handler_test_support::input_probe_with_codec;

#[test]
fn validate_copy_codec_accepts_h265_alias_against_hevc_target() {
    let probe = input_probe_with_codec("h265");
    assert!(validate_copy_codec("hevc", &probe).is_ok());
}

#[test]
fn validate_copy_codec_accepts_hevc_against_h265_target() {
    let probe = input_probe_with_codec("hevc");
    assert!(validate_copy_codec("h265", &probe).is_ok());
}

#[test]
fn validate_copy_codec_rejects_mismatched_codec() {
    let probe = input_probe_with_codec("h264");
    let err = validate_copy_codec("hevc", &probe).unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
}

#[test]
fn validate_copy_codec_level_compares_the_probed_number_by_meaning() {
    let mut profile = TranscodeVideoProfile::default_hevc();
    profile.codec_level = Some("5.1".to_owned());
    let mut probe = input_probe_with_codec("hevc");
    probe.codec_level = Some("153".to_owned());
    validate_copy_codec_level(&profile, &probe).unwrap();
    probe.codec_level = Some("120".to_owned());
    validate_copy_codec_level(&profile, &probe).unwrap_err();
}

#[test]
fn validate_copy_pixel_format_accepts_full_range_eight_bit() {
    let mut profile = TranscodeVideoProfile::default_hevc();
    profile.pixel_format = Some("yuv420p".to_owned());
    let mut probe = input_probe_with_codec("hevc");
    probe.pixel_format = "yuvj420p".to_owned();
    validate_copy_pixel_format(&profile, &probe).unwrap();
}
