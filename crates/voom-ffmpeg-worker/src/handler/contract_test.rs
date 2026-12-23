use std::path::Path;
use voom_worker_protocol::AudioExpectedFacts;

use super::*;
use crate::handler::handler_test_support::transcode_audio_request;

#[test]
fn compatibility_request_mode_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let mut request = transcode_audio_request(
        dir.path(),
        &dir.path().join("input.mkv"),
        AudioExpectedFacts {
            size_bytes: 1,
            content_hash: "blake3:input".to_owned(),
            modified_at: None,
            local_file_key: None,
        },
        "aac",
    );
    request.audio.target_channels = Some(2);
    request.selection.selected_streams[0].snapshot_stream_id = "derived".to_owned();
    request.audio.compatibility = Some(
        serde_json::from_value(serde_json::json!({
            "source_snapshot_stream_id": "source", "source_channels": 2,
            "source_channel_layout": "stereo", "target_channel_layout": "stereo",
            "retained_streams": [{"snapshot_stream_id": "source", "provider_stream_index": 1}]
        }))
        .unwrap(),
    );
    assert!(
        validate_transcode_audio_contract(&request).is_err(),
        "replace mode cannot carry compatibility settings"
    );
    request.audio.add_track = true;
    assert!(validate_transcode_audio_contract(&request).is_ok());
    let mut forged = request.clone();
    forged.selection.selected_streams[0].snapshot_stream_id = "source".to_owned();
    assert!(validate_transcode_audio_contract(&forged).is_err());
    let mut forged = request.clone();
    forged
        .audio
        .compatibility
        .as_mut()
        .unwrap()
        .retained_streams
        .clear();
    assert!(validate_transcode_audio_contract(&forged).is_err());
    request
        .selection
        .selected_streams
        .push(request.selection.selected_streams[0].clone());
    assert!(validate_transcode_audio_contract(&request).is_err());
}

#[test]
fn reject_option_like_path_flags_only_leading_dash() {
    assert!(reject_option_like_path("p", Path::new("-foo.mkv")).is_err());
    assert!(reject_option_like_path("p", Path::new("--")).is_err());
    // An absolute staging path (the normal case) begins with '/', and a
    // leading-'-' component *inside* an absolute path is harmless because the
    // whole arg no longer begins with '-'.
    assert!(reject_option_like_path("p", Path::new("/stage/-foo.mkv")).is_ok());
    assert!(reject_option_like_path("p", Path::new("/stage/out.mkv")).is_ok());
    assert!(reject_option_like_path("p", Path::new("out.mkv")).is_ok());
}
