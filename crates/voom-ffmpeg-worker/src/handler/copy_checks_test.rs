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
