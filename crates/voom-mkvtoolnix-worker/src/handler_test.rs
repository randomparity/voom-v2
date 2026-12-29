use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use time::OffsetDateTime;
use voom_core::{ErrorCode, FailureClass, LeaseId, WorkerId};
use voom_worker_protocol::http::{HttpClient, HttpServer};
use voom_worker_protocol::{
    ClientHandle, NdjsonOutcome, OperationDispatch, OperationFuture, OperationKind,
    OperationRequest, ProgressFrame, RemuxExpectedFacts, RemuxInput, RemuxOutput, RemuxRequest,
    RemuxSelection, RemuxStreamRef, RemuxTrackGroup, ServerHandle, WorkerCredentials,
};

use crate::observe::observe_file_facts;
use crate::preflight::MkvmergeConfig;

use super::*;

#[tokio::test]
async fn bounded_command_error_preserves_terminal_frame() {
    for (end, class, status) in [
        (
            "exit 42",
            FailureClass::ExternalSystemUnavailable,
            "status 42",
        ),
        (
            "kill -SEGV $$",
            FailureClass::WorkerCrash,
            "mkvmerge was ended by signal 11",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let diagnostic = dir.path().join("diagnostic");
        std::fs::write(&diagnostic, "\u{1}".repeat(70_000)).unwrap();
        let binary = stub_bin(
            dir.path(),
            "mkvmerge",
            &format!(
                "#!/bin/sh\ncat '{}'\ncat '{}' >&2\n{end}\n",
                diagnostic.display(),
                diagnostic.display()
            ),
        );
        let config = MkvmergeConfig::new(binary, "test".into(), Duration::from_secs(5));
        let err: MkvtoolnixWorkerError = identify_tracks(&config, &dir.path().join("input"))
            .await
            .unwrap_err()
            .into();
        assert_eq!(err.failure_class(), class);
        assert_eq!(err.error_code(), class.into_error_code());
        let lease = LeaseId(u64::MAX);
        let frame = error_frame(lease, &err, 0);
        let bytes = body_from_frames(std::slice::from_ref(&frame)).unwrap();
        assert!(bytes.len() - 1 <= voom_worker_protocol::MAX_FRAME_BYTES);
        let outcome = voom_worker_protocol::NdjsonReader::new(bytes.as_slice(), lease)
            .next_frame()
            .await
            .unwrap();
        assert_eq!(outcome, NdjsonOutcome::Terminated(frame));
        assert!(err.to_string().contains(&format!("{status}: [truncated ")));
    }
}

#[tokio::test]
async fn handler_rejects_existing_output() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let input = root.join("input.mp4");
    let stage = root.join("stage");
    let output = stage.join("out.mkv");
    tokio::fs::create_dir_all(output.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&input, b"not real media").await.unwrap();
    tokio::fs::write(&output, b"stale").await.unwrap();

    let request = request_for_paths(&input, &stage, &output).await;
    let err = handle_remux(&request, &MkvmergeConfig::for_tests())
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("output path already exists"));
}

#[cfg(unix)]
#[tokio::test]
async fn handler_rejects_dangling_output_symlink() {
    let fixture = remux_fixture().await;
    let output = PathBuf::from(&fixture.request.output.path);
    let target = output
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("outside")
        .join("out.mkv");
    std::os::unix::fs::symlink(&target, &output).unwrap();

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("output path already exists"));
    assert!(!target.exists());
}

#[tokio::test]
async fn handler_rejects_missing_input_with_artifact_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let stage = root.join("stage");
    let request =
        request_for_paths(&root.join("missing.mp4"), &stage, &stage.join("out.mkv")).await;

    let err = handle_remux(&request, &MkvmergeConfig::for_tests())
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::ArtifactUnavailable);
}

#[tokio::test]
async fn handler_rejects_output_path_escape() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let input = root.join("input.mp4");
    let stage = root.join("stage");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = request_for_paths(&input, &stage, &root.join("out.mkv")).await;

    let err = handle_remux(&request, &MkvmergeConfig::for_tests())
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("escapes staging root"));
}

#[tokio::test]
async fn handler_rejects_non_canonical_staging_root() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    let stage = PathBuf::from(&request.output.staging_root);
    request.output.staging_root = stage.join("../stage").to_string_lossy().into_owned();

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("staging root must be canonical"));
}

#[tokio::test]
async fn handler_rejects_no_video_selection() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection = RemuxSelection {
        source_streams: vec![],
        audio_head_stream: None,
        keep_streams: vec![audio_ref("stream-1", 1)],
        default_streams: vec![],
        clear_default_streams: vec![],
        track_order: vec![RemuxTrackGroup::Audio],
        head_streams: vec![],
        forced_streams: vec![],
        clear_forced_streams: vec![],
    };

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("at least one video stream"));
}

/// Issue #1371: mkvmerge left out a track that it cannot read, here between video and audio.
#[tokio::test]
async fn handler_rejects_a_source_of_which_mkvmerge_lists_other_tracks() {
    use RemuxTrackGroup::{Attachment, Audio, Subtitle, Video};
    for (source_streams, accepted) in [
        (vec![], true),
        (vec![Video, Audio], true),
        (vec![Video, Audio, Attachment], true),
        (vec![Video, Subtitle, Audio], false),
        (vec![Video, Audio, Audio], false),
        (vec![Video, Subtitle], false),
        (vec![Video, Attachment, Audio], false),
        (vec![Video], false),
    ] {
        let fixture = remux_fixture().await;
        let mut request = fixture.request;
        request.selection.source_streams.clone_from(&source_streams);

        let result = handle_remux(&request, &fixture.config).await;

        assert_eq!(result.is_ok(), accepted, "{source_streams:?}: {result:?}");
        if let Err(error) = result {
            assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
            assert!(
                error.to_string().contains("mkvmerge lists the tracks"),
                "{error}"
            );
            assert!(!Path::new(&request.output.path).exists());
        }
    }
}

/// Issue #1413: mkvmerge sorts the tracks of a program stream, so index 1 can be another sound track.
#[tokio::test]
async fn handler_rejects_a_program_stream_with_several_tracks_of_one_kind() {
    use RemuxTrackGroup::{Audio, Video};
    let track = |id: u8, kind: &str| format!(r#"{{"id":{id},"type":"{kind}"}}"#);
    let tracks = [track(0, "video"), track(1, "audio"), track(2, "audio")].join(",");
    let body = fake_mkvmerge_body_from_input_and_output_tracks(&tracks, &tracks, "mkv")
        .replace(r#""container_type":"MP4""#, r#""container_type":21"#);
    let fixture = remux_fixture_with_mkvmerge(&body).await;
    let mut request = fixture.request;
    request.selection.source_streams = vec![Video, Audio, Audio];

    let error = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(error.to_string().contains("another order"), "{error}");
    assert!(!Path::new(&request.output.path).exists());
}

#[tokio::test]
async fn handler_rejects_dropping_source_video_tracks_before_provider_run() {
    let fixture = remux_fixture_with_two_input_videos_and_forbidden_provider_run().await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![video_ref("stream-0", 0), audio_ref("stream-2", 2)];
    request.selection.default_streams = vec![audio_ref("stream-2", 2)];
    request.selection.clear_default_streams = vec![video_ref("stream-0", 0)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(
        err.to_string()
            .contains("must keep all source video streams")
    );
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn handler_rejects_dropping_final_source_audio_before_provider_run() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![video_ref("stream-0", 0)];
    request.selection.default_streams = vec![];
    request.selection.clear_default_streams = vec![video_ref("stream-0", 0)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(
        err.to_string().contains("at least one source audio"),
        "{err}"
    );
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn handler_accepts_attachment_at_end_of_track_order() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.track_order = vec![RemuxTrackGroup::Video, RemuxTrackGroup::Attachment];

    let result = handle_remux(&request, &fixture.config).await.unwrap();

    assert_eq!(result.kept_snapshot_stream_ids, ["stream-0", "stream-1"]);
}

#[tokio::test]
async fn handler_executes_and_validates_attachment_keep_stream() {
    let fixture = remux_fixture_with_attachment_output("OpenSans.ttf", "font/ttf").await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![
        video_ref("stream-0", 0),
        audio_ref("stream-1", 1),
        attachment_ref("stream-2", 2),
    ];

    let result = handle_remux(&request, &fixture.config).await.unwrap();

    assert_eq!(
        result.kept_snapshot_stream_ids,
        ["stream-0", "stream-1", "stream-2"]
    );
    assert!(tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn handler_rejects_changed_output_attachment_identity() {
    let fixture = remux_fixture_with_attachment_output("renamed.ttf", "font/ttf").await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![
        video_ref("stream-0", 0),
        audio_ref("stream-1", 1),
        attachment_ref("stream-2", 2),
    ];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(err.to_string().contains("stream-2"), "{err}");
}

#[tokio::test]
async fn handler_rejects_changed_output_attachment_font_class() {
    let fixture =
        remux_fixture_with_attachment_output("OpenSans.ttf", "application/octet-stream").await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![
        video_ref("stream-0", 0),
        audio_ref("stream-1", 1),
        attachment_ref("stream-2", 2),
    ];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(err.to_string().contains("stream-2"), "{err}");
}

#[tokio::test]
async fn handler_rejects_attachment_in_track_flag_selection() {
    let fixture = remux_fixture_with_attachment_output("OpenSans.ttf", "font/ttf").await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![
        video_ref("stream-0", 0),
        audio_ref("stream-1", 1),
        attachment_ref("stream-2", 2),
    ];
    request.selection.default_streams = vec![attachment_ref("stream-2", 2)];
    request.selection.clear_default_streams = vec![];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(
        err.to_string()
            .contains("default_streams cannot contain attachments"),
        "{err}"
    );
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn handler_rejects_default_streams_outside_keep_streams() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.default_streams = vec![audio_ref("stream-2", 1)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("default_streams must be a subset"));
}

#[tokio::test]
async fn handler_rejects_clear_default_streams_outside_keep_streams() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.clear_default_streams = vec![audio_ref("stream-2", 1)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(
        err.to_string()
            .contains("clear_default_streams must be a subset")
    );
}

#[tokio::test]
async fn handler_rejects_duplicate_head_refs_before_provider_run() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.head_streams = vec![audio_ref("stream-1", 1), audio_ref("stream-1", 1)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("duplicate snapshot_stream_id"));
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn handler_rejects_head_streams_outside_keep_streams_before_provider_run() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.head_streams = vec![audio_ref("stream-2", 2)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("head_streams must be a subset"));
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn handler_rejects_attachment_head_before_remux_run() {
    let fixture = remux_fixture_with_attachment_output("OpenSans.ttf", "font/ttf").await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![
        video_ref("stream-0", 0),
        audio_ref("stream-1", 1),
        attachment_ref("stream-2", 2),
    ];
    request.selection.head_streams = vec![attachment_ref("stream-2", 2)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(
        err.to_string()
            .contains("head_streams cannot contain attachments")
    );
    assert!(!tokio::fs::try_exists(&request.output.path).await.unwrap());
}

#[tokio::test]
async fn a_selected_stream_the_source_lacks_is_a_malformed_result() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![
        video_ref("stream-0", 0),
        audio_ref("stream-1", 1),
        audio_ref("stream-9", 9),
    ];
    request.selection.default_streams = Vec::new();

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult, "{err}");
    assert!(
        err.to_string().contains("missing mkvmerge track id"),
        "{err}"
    );
}

#[tokio::test]
async fn handler_rejects_input_drift_after_provider_run() {
    let fixture = remux_fixture_with_fake_mkvmerge_that_mutates_input().await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::ArtifactChecksumMismatch);
}

#[tokio::test]
async fn handler_maps_mkvmerge_nonzero_exit_to_external_system_unavailable() {
    let fixture = remux_fixture_with_mkvmerge(&fake_mkvmerge_body_with_provider_failure()).await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::ExternalSystemUnavailable);
    assert!(err.to_string().contains("status 23"));
}

#[tokio::test]
async fn handler_maps_mkvmerge_timeout_to_external_system_unavailable() {
    let mut fixture =
        remux_fixture_with_mkvmerge(&fake_mkvmerge_body_with_provider_timeout()).await;
    fixture.config.timeout = std::time::Duration::from_millis(10);

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::ExternalSystemUnavailable);
    assert!(err.to_string().contains("timed out"));
}

#[tokio::test]
async fn a_large_source_gets_more_time() {
    let mut fixture =
        remux_fixture_with_mkvmerge(&fake_mkvmerge_body_with_provider_timeout()).await;
    // The run takes two seconds. The source has five bytes.
    fixture.config.timeout = std::time::Duration::from_secs(1);
    fixture.config.bytes_per_timeout = 1;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert!(!err.to_string().contains("timed out"), "{err}");
}

#[tokio::test]
async fn handler_rejects_selected_stream_mismatch() {
    let fixture = remux_fixture_with_output_probe(vec!["stream-0"], vec![]).await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(err.to_string().contains("selected stream mismatch"));
}

#[tokio::test]
async fn handler_rejects_default_track_mismatch() {
    let fixture = remux_fixture_with_output_probe(vec!["stream-0", "stream-1"], vec![]).await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(err.to_string().contains("default stream mismatch"));
}

#[tokio::test]
async fn handler_rejects_forced_track_mismatch() {
    let mut fixture =
        remux_fixture_with_output_probe(vec!["stream-0", "stream-1"], vec!["stream-1"]).await;
    fixture.request.selection.forced_streams = vec![audio_ref("stream-1", 1)];

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(err.to_string().contains("forced stream mismatch"));
}

#[tokio::test]
async fn handler_rejects_non_mkv_output_facts() {
    let fixture = remux_fixture_with_output_container("mp4").await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(err.to_string().contains("output container"));
}

#[tokio::test]
async fn handler_rejects_no_video_output_tracks() {
    let fixture = remux_fixture_with_output_specs(vec![
        output_track("audio", false),
        output_track("audio", true),
    ])
    .await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(
        err.to_string()
            .contains("output must include at least one video")
    );
}

#[tokio::test]
async fn handler_rejects_wrong_selected_stream_kind_order() {
    let fixture = remux_fixture_with_output_specs(vec![
        output_track("audio", false),
        output_track("video", true),
    ])
    .await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(err.to_string().contains("selected stream mismatch"));
}

#[tokio::test]
async fn handler_rejects_wrong_same_kind_selected_track() {
    let fixture = remux_fixture_with_input_specs_and_output_specs(
        vec![
            input_track("video"),
            input_track_with_language("audio", "eng"),
            input_track_with_language("audio", "spa"),
        ],
        vec![
            output_track("video", false),
            output_track_with_language("audio", true, "spa"),
        ],
    )
    .await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(
        err.to_string()
            .contains("selected stream identity mismatch")
    );
}

#[tokio::test]
async fn handler_rejects_changed_single_audio_commentary_disposition() {
    let fixture = remux_fixture_with_input_specs_and_output_specs(
        vec![
            input_track("video"),
            input_track_with_commentary("audio", true),
        ],
        vec![
            output_track("video", false),
            output_track_with_commentary("audio", true, false),
        ],
    )
    .await;

    let err = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(
        err.to_string().contains("commentary disposition mismatch"),
        "{err}"
    );
}

#[tokio::test]
async fn handler_accepts_one_of_several_tracks_with_equal_labels() {
    let fixture = remux_fixture_with_input_specs_and_output_specs(
        vec![
            input_track("video"),
            input_track("audio"),
            input_track("audio"),
        ],
        vec![output_track("video", false), output_track("audio", true)],
    )
    .await;

    let result = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap();

    assert_eq!(result.kept_snapshot_stream_ids, ["stream-0", "stream-1"]);
}

/// Audio tracks at provider indexes 0 and 1 of the source; the first one is kept.
fn check_kept_audio(input: [Value; 2], output: Value) -> Result<(), MkvtoolnixWorkerError> {
    let mapping = |tracks: Vec<Value>| {
        let tracks = tracks
            .into_iter()
            .enumerate()
            .map(|(id, properties)| {
                serde_json::json!({"id": id, "type": "audio", "properties": properties})
            })
            .collect::<Vec<_>>();
        crate::mkvmerge::track_mapping_from_identify(&serde_json::json!({"tracks": tracks}))
            .unwrap()
    };
    let kept = audio_ref("stream-0", 0);
    validate_output_track_identity(
        &mapping(input.into()),
        &mapping(vec![output]),
        &[&kept],
        &kept,
        0,
    )
}

#[test]
fn track_uids_tell_tracks_with_equal_labels_apart() {
    let und = |uid: u64| serde_json::json!({"language": "und", "uid": uid});

    check_kept_audio([und(11), und(u64::MAX)], und(11)).unwrap();
    let wrong = check_kept_audio([und(11), und(u64::MAX)], und(u64::MAX)).unwrap_err();
    assert!(wrong.to_string().contains("track UID"), "{wrong}");
    // `mkvmerge` gives one of two tracks with the same UID a new one.
    check_kept_audio([und(11), und(11)], und(12)).unwrap();
}

#[test]
fn a_source_without_stated_languages_matches_a_new_file_with_und() {
    let unstated = serde_json::json!({});
    let und = serde_json::json!({"language": "und", "uid": 5});
    let eng = serde_json::json!({"language": "eng", "uid": 5});

    check_kept_audio([unstated.clone(), eng.clone()], und).unwrap();
    let wrong = check_kept_audio([unstated, eng.clone()], eng).unwrap_err();
    assert!(wrong.to_string().contains("identity mismatch"), "{wrong}");
}

#[tokio::test]
async fn handler_accepts_complete_ambiguous_same_kind_identity_set() {
    let fixture = remux_fixture_with_input_specs_and_output_specs(
        vec![
            input_track("video"),
            input_track("audio"),
            input_track("audio"),
        ],
        vec![
            output_track("video", false),
            output_track("audio", true),
            output_track("audio", false),
        ],
    )
    .await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![
        video_ref("stream-0", 0),
        audio_ref("stream-1", 1),
        audio_ref("stream-2", 2),
    ];

    let result = handle_remux(&request, &fixture.config).await.unwrap();

    assert_eq!(
        result.kept_snapshot_stream_ids,
        ["stream-0", "stream-1", "stream-2"]
    );
}

#[test]
fn output_validation_rejects_ambiguous_attachment_identity() {
    let input_mapping = crate::mkvmerge::track_mapping_from_identify(&serde_json::json!({
        "tracks": [],
        "attachments": [
            {
                "id": 3,
                "file_name": "font.ttf",
                "content_type": "font/ttf",
                "size": 26
            },
            {
                "id": 5,
                "file_name": "font.ttf",
                "content_type": "application/x-truetype-font",
                "size": 26
            }
        ]
    }))
    .unwrap();
    let output_mapping = crate::mkvmerge::track_mapping_from_identify(&serde_json::json!({
        "tracks": [],
        "attachments": [{
            "id": 7,
            "file_name": "font.ttf",
            "content_type": "font/ttf",
            "size": 26
        }]
    }))
    .unwrap();
    let err = validate_output_track_identity(
        &input_mapping,
        &output_mapping,
        &[&attachment_ref("stream-0", 0)],
        &attachment_ref("stream-0", 0),
        0,
    )
    .unwrap_err();

    assert!(
        err.to_string()
            .contains("selected stream identity is ambiguous"),
        "{err}"
    );
}

#[tokio::test]
async fn handler_accepts_video_keep_when_track_order_omits_video() {
    let fixture = remux_fixture_with_output_specs(vec![
        output_track("audio", true),
        output_track("video", false),
    ])
    .await;
    let mut request = fixture.request;
    request.selection.track_order = vec![RemuxTrackGroup::Audio];

    let result = handle_remux(&request, &fixture.config).await.unwrap();

    assert_eq!(result.kept_snapshot_stream_ids, ["stream-0", "stream-1"]);
}

#[tokio::test]
async fn handler_accepts_output_reordered_by_track_order() {
    let fixture = remux_fixture_with_output_specs(vec![
        output_track("audio", true),
        output_track("video", false),
    ])
    .await;
    let mut request = fixture.request;
    request.selection.track_order = vec![RemuxTrackGroup::Audio, RemuxTrackGroup::Video];

    let result = handle_remux(&request, &fixture.config).await.unwrap();

    assert_eq!(result.kept_snapshot_stream_ids, ["stream-0", "stream-1"]);
    assert_eq!(result.default_snapshot_stream_ids, ["stream-1"]);
}

#[tokio::test]
async fn handler_accepts_output_reordered_by_head_selection() {
    let fixture = remux_fixture_with_output_specs(vec![
        output_track("audio", true),
        output_track("video", false),
    ])
    .await;
    let mut request = fixture.request;
    request.selection.head_streams = vec![audio_ref("stream-1", 1)];

    let result = handle_remux(&request, &fixture.config).await.unwrap();

    assert_eq!(result.kept_snapshot_stream_ids, ["stream-0", "stream-1"]);
}

#[tokio::test]
async fn handler_rejects_output_that_ignores_head_selection() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.head_streams = vec![audio_ref("stream-1", 1)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::MalformedWorkerResult);
    assert!(
        err.to_string().contains("selected stream mismatch"),
        "{err}"
    );
}

#[tokio::test]
async fn handler_accepts_reordered_defaults_in_output_order() {
    let fixture = remux_fixture_with_input_specs_and_output_specs(
        vec![
            input_track("video"),
            input_track("audio"),
            input_track("subtitles"),
        ],
        vec![
            output_track("subtitles", true),
            output_track("video", false),
            output_track("audio", true),
        ],
    )
    .await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![
        video_ref("stream-0", 0),
        audio_ref("stream-1", 1),
        subtitle_ref("stream-2", 2),
    ];
    request.selection.default_streams = vec![audio_ref("stream-1", 1), subtitle_ref("stream-2", 2)];
    request.selection.clear_default_streams = vec![video_ref("stream-0", 0)];
    request.selection.track_order = vec![
        RemuxTrackGroup::Subtitle,
        RemuxTrackGroup::Video,
        RemuxTrackGroup::Audio,
    ];

    let result = handle_remux(&request, &fixture.config).await.unwrap();

    assert_eq!(
        result.kept_snapshot_stream_ids,
        ["stream-0", "stream-1", "stream-2"]
    );
    assert_eq!(result.default_snapshot_stream_ids, ["stream-1", "stream-2"]);
}

#[tokio::test]
async fn handler_rejects_overwrite_true() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.output.overwrite = true;

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("overwrite must be false"));
}

#[tokio::test]
async fn handler_rejects_unsupported_output_container() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.output.container = "mp4".to_owned();

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("container must be mkv"));
}

#[tokio::test]
async fn handler_rejects_duplicate_keep_snapshot_stream_id() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![video_ref("stream-0", 0), audio_ref("stream-0", 1)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("duplicate snapshot_stream_id"));
}

#[tokio::test]
async fn handler_rejects_duplicate_keep_provider_index() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.selection.keep_streams = vec![video_ref("stream-0", 0), audio_ref("stream-1", 0)];

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(err.to_string().contains("duplicate provider_stream_index"));
}

/// A Matroska file whose Segment declares 200 bytes and holds 5.
const CUT_MATROSKA: [u8; 17] = [
    0x1a, 0x45, 0xdf, 0xa3, 0x81, 0, // EBML header
    0x18, 0x53, 0x80, 0x67, 0x40, 200, // Segment
    0, 0, 0, 0, 0,
];

#[tokio::test]
async fn handler_rejects_incomplete_input_before_provider_run() {
    let fixture = remux_fixture().await;
    let input = Path::new(&fixture.request.input.path);
    let output = Path::new(&fixture.request.output.path);
    tokio::fs::write(input, CUT_MATROSKA).await.unwrap();
    let request = request_for_paths(input, output.parent().unwrap(), output).await;

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::MalformedMedia);
    assert!(err.to_string().contains("media ends early"), "{err}");
    assert!(!output.exists());
}

#[tokio::test]
async fn handler_rejects_expected_size_hash_mismatch() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.input.expected.content_hash = "blake3:not-the-current-content".to_owned();

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::ArtifactChecksumMismatch);
    assert!(err.to_string().contains("expected size/hash"));
}

#[tokio::test]
async fn handler_rejects_expected_modified_at_mismatch() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.input.expected.modified_at = Some("2000-01-01T00:00:00Z".to_owned());

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::ArtifactChecksumMismatch);
    assert!(err.to_string().contains("expected modified_at"));
}

#[tokio::test]
async fn handler_rejects_expected_local_file_key_when_observer_cannot_verify_it() {
    let fixture = remux_fixture().await;
    let mut request = fixture.request;
    request.input.expected.local_file_key = Some("dev:ino".to_owned());

    let err = handle_remux(&request, &fixture.config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::ArtifactChecksumMismatch);
    assert!(err.to_string().contains("expected local_file_key"));
}

#[tokio::test]
async fn handler_returns_success_result_echoing_selected_ids() {
    let fixture = remux_fixture().await;

    let result = handle_remux(&fixture.request, &fixture.config)
        .await
        .unwrap();

    assert_eq!(result.kept_snapshot_stream_ids, ["stream-0", "stream-1"]);
    assert_eq!(result.default_snapshot_stream_ids, ["stream-1"]);
    assert_eq!(result.output_container, "mkv");
}

#[tokio::test]
async fn malformed_request_payload_is_accepted_then_terminal_error() {
    let request = OperationRequest {
        operation: OperationKind::Remux,
        lease_id: LeaseId(42),
        payload: serde_json::json!({"input": 1}),
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    };

    let frames = dispatch_frames(
        handle_operation_with_test_config(request, MkvmergeConfig::for_tests())
            .await
            .unwrap(),
    );

    assert_terminal_error(
        frames.last().unwrap(),
        FailureClass::MalformedWorkerResult,
        ErrorCode::MalformedWorkerResult,
    );
}

#[tokio::test]
async fn streaming_operation_acknowledges_and_reports_progress_before_completion() {
    const PROGRESS_IDLE_DEADLINE_MS: u32 = 40;

    let credentials = WorkerCredentials {
        worker_id: WorkerId(8),
        worker_epoch: 1,
        secret: "secret".to_owned().into(),
    };
    let operation_release = Arc::new(tokio::sync::Notify::new());
    let handler_release = Arc::clone(&operation_release);
    let handler = Arc::new(move |request: OperationRequest| {
        let operation_release = Arc::clone(&handler_release);
        Box::pin(async move {
            stream_operation(
                request.lease_id,
                OffsetDateTime::now_utc(),
                PROGRESS_IDLE_DEADLINE_MS,
                voom_worker_protocol::ToolRunRecorder::channel().1,
                async move {
                    operation_release.notified().await;
                    Err(config_invalid("test", "finished".to_owned()))
                },
            )
        }) as OperationFuture
    });
    let running = HttpServer::new(credentials.clone(), handler)
        .serve("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let client = HttpClient::with_timeouts(
        running.bound,
        Duration::from_secs(1),
        Duration::from_secs(1),
    );
    let request = OperationRequest {
        operation: OperationKind::Remux,
        lease_id: LeaseId(42),
        payload: serde_json::json!({}),
        heartbeat_deadline_ms: 100,
        progress_idle_deadline_ms: PROGRESS_IDLE_DEADLINE_MS,
    };

    let mut dispatch = client
        .dispatch(&credentials, "streaming-ack", request)
        .await
        .unwrap();

    let mut progress_count = 0;
    loop {
        let outcome = tokio::time::timeout(Duration::from_secs(1), dispatch.frames.next_frame())
            .await
            .unwrap()
            .unwrap();
        match outcome {
            NdjsonOutcome::Frame(ProgressFrame::Progress { .. }) => {
                progress_count += 1;
                if progress_count == 2 {
                    operation_release.notify_one();
                }
            }
            NdjsonOutcome::Terminated(ProgressFrame::Error { .. }) => break,
            other => {
                assert!(matches!(
                    other,
                    NdjsonOutcome::Terminated(ProgressFrame::Error { .. })
                ));
                break;
            }
        }
    }
    assert!(progress_count >= 2);
    let _ = running.shutdown.send(());
    let _ = running.joined.await;
}

struct RemuxFixture {
    _temp: tempfile::TempDir,
    request: RemuxRequest,
    config: MkvmergeConfig,
}

async fn remux_fixture() -> RemuxFixture {
    remux_fixture_with_output_probe(vec!["stream-0", "stream-1"], vec!["stream-1"]).await
}

async fn remux_fixture_with_output_probe(
    kept_ids: Vec<&str>,
    default_ids: Vec<&str>,
) -> RemuxFixture {
    remux_fixture_with_mkvmerge(&fake_mkvmerge_body(&kept_ids, &default_ids, "mkv", false)).await
}

async fn remux_fixture_with_output_container(container: &str) -> RemuxFixture {
    remux_fixture_with_mkvmerge(&fake_mkvmerge_body(
        &["stream-0", "stream-1"],
        &["stream-1"],
        container,
        false,
    ))
    .await
}

async fn remux_fixture_with_output_specs(output_specs: Vec<OutputTrackSpec>) -> RemuxFixture {
    remux_fixture_with_mkvmerge(&fake_mkvmerge_body_with_output_specs(
        &output_specs,
        "mkv",
        false,
    ))
    .await
}

async fn remux_fixture_with_input_specs_and_output_specs(
    input_specs: Vec<InputTrackSpec>,
    output_specs: Vec<OutputTrackSpec>,
) -> RemuxFixture {
    remux_fixture_with_mkvmerge(&fake_mkvmerge_body_with_input_and_output_specs(
        &input_specs,
        &output_specs,
        "mkv",
    ))
    .await
}

async fn remux_fixture_with_fake_mkvmerge_that_mutates_input() -> RemuxFixture {
    remux_fixture_with_mkvmerge(&fake_mkvmerge_body(
        &["stream-0", "stream-1"],
        &["stream-1"],
        "mkv",
        true,
    ))
    .await
}

async fn remux_fixture_with_two_input_videos_and_forbidden_provider_run() -> RemuxFixture {
    remux_fixture_with_mkvmerge(&fake_mkvmerge_body_with_two_input_videos_forbidden_provider_run())
        .await
}

async fn remux_fixture_with_attachment_output(
    output_name: &str,
    output_mime_type: &str,
) -> RemuxFixture {
    remux_fixture_with_mkvmerge(&fake_mkvmerge_body_with_attachment_output(
        output_name,
        output_mime_type,
    ))
    .await
}

async fn remux_fixture_with_mkvmerge(body: &str) -> RemuxFixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let input = root.join("input.mp4");
    let stage = root.join("stage");
    let output = stage.join("out.mkv");
    tokio::fs::create_dir_all(&stage).await.unwrap();
    tokio::fs::write(&input, b"input").await.unwrap();
    let command = stub_bin(&root, "mkvmerge", body);
    let request = request_for_paths(&input, &stage, &output).await;
    RemuxFixture {
        _temp: temp,
        request,
        config: MkvmergeConfig {
            command,
            provider_version: "mkvmerge v80.0 ('Roundabout') 64-bit".to_owned(),
            timeout: std::time::Duration::from_secs(5),
            bytes_per_timeout: 1_000,
            tool_runs: voom_worker_protocol::ToolRunRecorder::default(),
        },
    }
}

async fn request_for_paths(
    input: &Path,
    staging_root: impl AsRef<Path>,
    output: &Path,
) -> RemuxRequest {
    let staging_root = staging_root.as_ref();
    tokio::fs::create_dir_all(staging_root).await.unwrap();
    let expected = if tokio::fs::try_exists(input).await.unwrap() {
        let observed = observe_file_facts(input).await.unwrap();
        RemuxExpectedFacts {
            size_bytes: observed.size_bytes,
            content_hash: observed.content_hash,
            modified_at: observed.modified_at,
            local_file_key: observed.local_file_key,
        }
    } else {
        RemuxExpectedFacts {
            size_bytes: 1,
            content_hash: "blake3:missing".to_owned(),
            modified_at: None,
            local_file_key: None,
        }
    };
    RemuxRequest {
        tag: None,
        input: RemuxInput {
            path: input.to_string_lossy().into_owned(),
            expected,
        },
        output: RemuxOutput {
            staging_root: staging_root.to_string_lossy().into_owned(),
            path: output.to_string_lossy().into_owned(),
            container: "mkv".to_owned(),
            overwrite: false,
        },
        selection: RemuxSelection {
            source_streams: vec![],
            audio_head_stream: None,
            keep_streams: vec![video_ref("stream-0", 0), audio_ref("stream-1", 1)],
            default_streams: vec![audio_ref("stream-1", 1)],
            clear_default_streams: vec![video_ref("stream-0", 0)],
            track_order: vec![RemuxTrackGroup::Video, RemuxTrackGroup::Audio],
            head_streams: vec![],
            forced_streams: vec![],
            clear_forced_streams: vec![],
        },
    }
}

fn video_ref(snapshot_stream_id: &str, provider_stream_index: u32) -> RemuxStreamRef {
    RemuxStreamRef {
        snapshot_stream_id: snapshot_stream_id.to_owned(),
        provider_stream_index,
    }
}

fn audio_ref(snapshot_stream_id: &str, provider_stream_index: u32) -> RemuxStreamRef {
    RemuxStreamRef {
        snapshot_stream_id: snapshot_stream_id.to_owned(),
        provider_stream_index,
    }
}

fn subtitle_ref(snapshot_stream_id: &str, provider_stream_index: u32) -> RemuxStreamRef {
    RemuxStreamRef {
        snapshot_stream_id: snapshot_stream_id.to_owned(),
        provider_stream_index,
    }
}

fn attachment_ref(snapshot_stream_id: &str, provider_stream_index: u32) -> RemuxStreamRef {
    RemuxStreamRef {
        snapshot_stream_id: snapshot_stream_id.to_owned(),
        provider_stream_index,
    }
}

fn fake_mkvmerge_body(
    output_kept_ids: &[&str],
    output_default_ids: &[&str],
    output_container: &str,
    mutate_input: bool,
) -> String {
    let output_tracks = output_kept_ids
        .iter()
        .enumerate()
        .map(|(index, stream_id)| {
            let default = output_default_ids.contains(stream_id);
            let track_type = if *stream_id == "stream-0" {
                "video"
            } else {
                "audio"
            };
            format!(
                r#"{{"id":{},"type":"{}","properties":{{"default_track":{},"number":{}}}}}"#,
                index + 20,
                track_type,
                default,
                index + 1
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "--identify" ]; then
  last=""
  for arg in "$@"; do last="$arg"; done
  case "$last" in
    *out.mkv)
      cat <<'JSON'
{{"container":{{"properties":{{"container_type":"{output_container}"}}}},"tracks":[{output_tracks}]}}
JSON
      ;;
    *)
      cat <<'JSON'
{{"container":{{"properties":{{"container_type":"MP4"}}}},"tracks":[{{"id":7,"type":"video","properties":{{"number":1}}}},{{"id":12,"type":"audio","properties":{{"number":2}}}}]}}
JSON
      ;;
  esac
  exit 0
fi
last=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--output" ]; then out="$arg"; fi
  last="$arg"
  prev="$arg"
done
printf output > "$out"
{mutate_line}
"#,
        mutate_line = if mutate_input {
            "printf changed >> \"$last\""
        } else {
            ":"
        }
    )
}

#[derive(Debug, Clone, Copy)]
struct InputTrackSpec {
    kind: &'static str,
    language: Option<&'static str>,
    commentary: Option<bool>,
}

fn input_track(kind: &'static str) -> InputTrackSpec {
    InputTrackSpec {
        kind,
        language: None,
        commentary: None,
    }
}

fn input_track_with_language(kind: &'static str, language: &'static str) -> InputTrackSpec {
    InputTrackSpec {
        kind,
        language: Some(language),
        commentary: None,
    }
}

fn input_track_with_commentary(kind: &'static str, commentary: bool) -> InputTrackSpec {
    InputTrackSpec {
        kind,
        language: None,
        commentary: Some(commentary),
    }
}

#[derive(Debug, Clone, Copy)]
struct OutputTrackSpec {
    kind: &'static str,
    default: bool,
    language: Option<&'static str>,
    commentary: Option<bool>,
}

fn output_track(kind: &'static str, default: bool) -> OutputTrackSpec {
    OutputTrackSpec {
        kind,
        default,
        language: None,
        commentary: None,
    }
}

fn output_track_with_language(
    kind: &'static str,
    default: bool,
    language: &'static str,
) -> OutputTrackSpec {
    OutputTrackSpec {
        kind,
        default,
        language: Some(language),
        commentary: None,
    }
}

fn output_track_with_commentary(
    kind: &'static str,
    default: bool,
    commentary: bool,
) -> OutputTrackSpec {
    OutputTrackSpec {
        kind,
        default,
        language: None,
        commentary: Some(commentary),
    }
}

fn fake_mkvmerge_body_with_output_specs(
    output_specs: &[OutputTrackSpec],
    output_container: &str,
    mutate_input: bool,
) -> String {
    let output_tracks = output_specs
        .iter()
        .enumerate()
        .map(|(index, spec)| {
            let properties = track_properties(spec.language, spec.commentary);
            format!(
                r#"{{"id":{},"type":"{}","properties":{{"default_track":{},"number":{}{properties}}}}}"#,
                index + 20,
                spec.kind,
                spec.default,
                index + 1,
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    fake_mkvmerge_body_from_output_tracks(&output_tracks, output_container, mutate_input)
}

fn fake_mkvmerge_body_with_input_and_output_specs(
    input_specs: &[InputTrackSpec],
    output_specs: &[OutputTrackSpec],
    output_container: &str,
) -> String {
    let input_tracks = input_specs
        .iter()
        .enumerate()
        .map(|(index, spec)| {
            let properties = track_properties(spec.language, spec.commentary);
            format!(
                r#"{{"id":{},"type":"{}","properties":{{"number":{}{properties}}}}}"#,
                index + 7,
                spec.kind,
                index + 1,
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let output_tracks = output_specs
        .iter()
        .enumerate()
        .map(|(index, spec)| {
            let properties = track_properties(spec.language, spec.commentary);
            format!(
                r#"{{"id":{},"type":"{}","properties":{{"default_track":{},"number":{}{properties}}}}}"#,
                index + 20,
                spec.kind,
                spec.default,
                index + 1,
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    fake_mkvmerge_body_from_input_and_output_tracks(&input_tracks, &output_tracks, output_container)
}

fn track_properties(language: Option<&str>, commentary: Option<bool>) -> String {
    let mut properties = language.map_or_else(String::new, |language| {
        format!(r#","language":"{language}""#)
    });
    if let Some(commentary) = commentary {
        properties.push_str(if commentary {
            r#","flag_commentary":true"#
        } else {
            r#","flag_commentary":false"#
        });
    }
    properties
}

fn fake_mkvmerge_body_from_input_and_output_tracks(
    input_tracks: &str,
    output_tracks: &str,
    output_container: &str,
) -> String {
    format!(
        r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "--identify" ]; then
  last=""
  for arg in "$@"; do last="$arg"; done
  case "$last" in
    *out.mkv)
      cat <<'JSON'
{{"container":{{"properties":{{"container_type":"{output_container}"}}}},"tracks":[{output_tracks}]}}
JSON
      ;;
    *)
      cat <<'JSON'
{{"container":{{"properties":{{"container_type":"MP4"}}}},"tracks":[{input_tracks}]}}
JSON
      ;;
  esac
  exit 0
fi
last=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--output" ]; then out="$arg"; fi
  last="$arg"
  prev="$arg"
done
printf output > "$out"
"#
    )
}

fn fake_mkvmerge_body_from_output_tracks(
    output_tracks: &str,
    output_container: &str,
    mutate_input: bool,
) -> String {
    format!(
        r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "--identify" ]; then
  last=""
  for arg in "$@"; do last="$arg"; done
  case "$last" in
    *out.mkv)
      cat <<'JSON'
{{"container":{{"properties":{{"container_type":"{output_container}"}}}},"tracks":[{output_tracks}]}}
JSON
      ;;
    *)
      cat <<'JSON'
{{"container":{{"properties":{{"container_type":"MP4"}}}},"tracks":[{{"id":7,"type":"video","properties":{{"number":1}}}},{{"id":12,"type":"audio","properties":{{"number":2}}}}]}}
JSON
      ;;
  esac
  exit 0
fi
last=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--output" ]; then out="$arg"; fi
  last="$arg"
  prev="$arg"
done
printf output > "$out"
{mutate_line}
"#,
        mutate_line = if mutate_input {
            "printf changed >> \"$last\""
        } else {
            ":"
        }
    )
}

fn fake_mkvmerge_body_with_two_input_videos_forbidden_provider_run() -> String {
    r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--identify" ]; then
  cat <<'JSON'
{"container":{"properties":{"container_type":"MP4"}},"tracks":[{"id":7,"type":"video","properties":{"number":1}},{"id":8,"type":"video","properties":{"number":2}},{"id":12,"type":"audio","properties":{"number":3}}]}
JSON
  exit 0
fi
printf '%s\n' 'provider run forbidden' >&2
exit 42
"#
    .to_owned()
}

fn fake_mkvmerge_body_with_attachment_output(output_name: &str, output_mime_type: &str) -> String {
    format!(
        r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "--identify" ]; then
  last=""
  for arg in "$@"; do last="$arg"; done
  case "$last" in
    *out.mkv)
      cat <<'JSON'
{{"container":{{"type":"Matroska"}},"tracks":[{{"id":20,"type":"video","properties":{{"default_track":false,"number":1}}}},{{"id":21,"type":"audio","properties":{{"default_track":true,"number":2}}}}],"attachments":[{{"id":5,"file_name":"{output_name}","content_type":"{output_mime_type}","size":26}}]}}
JSON
      ;;
    *)
      cat <<'JSON'
{{"container":{{"type":"Matroska"}},"tracks":[{{"id":7,"type":"video","properties":{{"default_track":false,"number":1}}}},{{"id":12,"type":"audio","properties":{{"default_track":true,"number":2}}}}],"attachments":[{{"id":3,"file_name":"OpenSans.ttf","content_type":"application/x-truetype-font","size":26}}]}}
JSON
      ;;
  esac
  exit 0
fi
out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--output" ]; then out="$arg"; fi
  prev="$arg"
done
printf output > "$out"
"#
    )
}

fn fake_mkvmerge_body_with_provider_failure() -> String {
    r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--identify" ]; then
  last=""
  for arg in "$@"; do last="$arg"; done
  case "$last" in
    *out.mkv)
      cat <<'JSON'
{"container":{"properties":{"container_type":"mkv"}},"tracks":[{"id":20,"type":"video","properties":{"default_track":false,"number":1}},{"id":21,"type":"audio","properties":{"default_track":true,"number":2}}]}
JSON
      ;;
    *)
      cat <<'JSON'
{"container":{"properties":{"container_type":"MP4"}},"tracks":[{"id":7,"type":"video","properties":{"number":1}},{"id":12,"type":"audio","properties":{"number":2}}]}
JSON
      ;;
  esac
  exit 0
fi
printf '%s\n' 'mkvmerge failed deliberately' >&2
exit 23
"#
    .to_owned()
}

fn fake_mkvmerge_body_with_provider_timeout() -> String {
    r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--identify" ]; then
  last=""
  for arg in "$@"; do last="$arg"; done
  case "$last" in
    *out.mkv)
      cat <<'JSON'
{"container":{"properties":{"container_type":"mkv"}},"tracks":[{"id":20,"type":"video","properties":{"default_track":false,"number":1}},{"id":21,"type":"audio","properties":{"default_track":true,"number":2}}]}
JSON
      ;;
    *)
      cat <<'JSON'
{"container":{"properties":{"container_type":"MP4"}},"tracks":[{"id":7,"type":"video","properties":{"number":1}},{"id":12,"type":"audio","properties":{"number":2}}]}
JSON
      ;;
  esac
  exit 0
fi
sleep 2
"#
    .to_owned()
}

fn handle_operation_with_test_config(
    req: OperationRequest,
    config: MkvmergeConfig,
) -> OperationFuture {
    operation_handler(config)(req)
}

fn dispatch_frames(dispatch: OperationDispatch) -> Vec<ProgressFrame> {
    let body = match dispatch.body {
        voom_worker_protocol::http::OperationBody::Buffered(body) => body,
        other @ voom_worker_protocol::http::OperationBody::Streaming(_) => {
            assert!(
                matches!(
                    other,
                    voom_worker_protocol::http::OperationBody::Buffered(_)
                ),
                "mkvtoolnix worker should buffer test responses"
            );
            Vec::new()
        }
    };
    body.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

fn assert_terminal_error(frame: &ProgressFrame, class: FailureClass, code: ErrorCode) {
    let ProgressFrame::Error {
        class: actual_class,
        code: actual_code,
        message,
        payload,
        ..
    } = frame
    else {
        assert!(
            matches!(frame, ProgressFrame::Error { .. }),
            "expected terminal error frame, got {frame:?}"
        );
        return;
    };
    assert_eq!(*actual_class, class);
    assert_eq!(*actual_code, code);
    assert!(!message.trim().is_empty());
    assert!(payload.is_some());
}

fn stub_bin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    voom_test_support::executable::write_executable(&path, body).unwrap();
    path
}

#[tokio::test]
async fn compatibility_remux_checks_actual_order_and_defaults() {
    for output in [
        vec![
            output_track("video", false),
            output_track_with_language("audio", false, "und"),
            output_track("subtitles", false),
            output_track_with_language("audio", true, "eng"),
        ],
        vec![
            output_track("video", false),
            output_track_with_language("audio", false, "eng"),
            output_track("subtitles", false),
            output_track_with_language("audio", true, "und"),
        ],
    ] {
        let fixture = remux_fixture_with_input_specs_and_output_specs(
            vec![
                input_track("video"),
                input_track_with_language("audio", "und"),
                input_track("subtitles"),
                input_track_with_language("audio", "eng"),
            ],
            output,
        )
        .await;
        let mut request = fixture.request;
        let selected = audio_ref("stream-3", 3);
        request.selection.keep_streams = vec![
            video_ref("stream-0", 0),
            audio_ref("stream-1", 1),
            subtitle_ref("stream-2", 2),
            selected.clone(),
        ];
        request.selection.audio_head_stream = Some(selected.clone());
        request.selection.default_streams = vec![selected];
        request.selection.clear_default_streams = vec![audio_ref("stream-1", 1)];
        let error = handle_remux(&request, &fixture.config).await.unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::MalformedWorkerResult);
    }
}

#[tokio::test]
async fn option_like_remux_paths_are_rejected_before_file_access_or_identify() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let input = root.join("missing-input.mkv");
    let stage = root.join("stage");
    let output = stage.join("out.mkv");
    let config = MkvmergeConfig::new(
        root.join("missing-mkvmerge"),
        "test".to_owned(),
        Duration::from_secs(5),
    );
    for field in ["input_path", "output_path"] {
        let mut request = request_for_paths(&input, &stage, &output).await;
        if field == "input_path" {
            request.input.path = "-clip.mkv".to_owned();
        } else {
            request.output.path = "-clip.mkv".to_owned();
        }
        let err = handle_remux(&request, &config).await.unwrap_err();
        assert_eq!(err.failure_class(), FailureClass::WorkerConfigInvalid);
        assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
        assert!(err.to_string().contains(field), "{err}");
        assert!(err.to_string().contains("must not begin with '-'"), "{err}");
    }
}

#[tokio::test]
async fn a_remux_streams_each_tool_run_before_its_result() {
    let fixture = remux_fixture().await;
    let output = fixture.request.output.path.clone();
    let request = OperationRequest {
        operation: OperationKind::Remux,
        lease_id: LeaseId(42),
        payload: serde_json::json!(fixture.request),
        heartbeat_deadline_ms: 1_000,
        progress_idle_deadline_ms: 1_000,
    };
    let credentials = WorkerCredentials {
        worker_id: WorkerId(7),
        worker_epoch: 1,
        secret: "secret".to_owned().into(),
    };
    let running = HttpServer::new(credentials.clone(), operation_handler(fixture.config))
        .serve("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let timeout = Duration::from_secs(5);
    let mut dispatch = HttpClient::with_timeouts(running.bound, timeout, timeout)
        .dispatch(&credentials, "remux", request)
        .await
        .unwrap();

    let mut runs = Vec::new();
    loop {
        match dispatch.frames.next_frame().await.unwrap() {
            NdjsonOutcome::Frame(ProgressFrame::ToolRun { report, .. }) => runs.push(report),
            NdjsonOutcome::Frame(_) => {}
            NdjsonOutcome::Terminated(ProgressFrame::Result { .. }) => break,
            other => unreachable!("the remux succeeds: {other:?}"),
        }
    }
    let starts: Vec<_> = runs
        .iter()
        .filter_map(|run| match run {
            voom_worker_protocol::ToolRunReport::Started(start) => Some(start),
            voom_worker_protocol::ToolRunReport::Ended(_) => None,
        })
        .collect();
    let purposes: Vec<_> = starts.iter().map(|start| start.purpose.as_str()).collect();
    assert_eq!(purposes, ["identify_tracks", "remux", "identify_tracks"]);
    assert_eq!(runs.len(), 6, "each run also reports its end");
    assert!(starts[1].args.contains(&output));
}
