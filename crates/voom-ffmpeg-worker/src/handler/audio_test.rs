use crate::DEFAULT_PROCESS_TIMEOUT;
use crate::ffmpeg::FfmpegConfig;
use std::path::Path;
use voom_core::{ErrorCode, FailureClass};
use voom_worker_protocol::{
    AudioExpectedFacts, AudioStreamRef, ExtractAudioInput, ExtractAudioOutput,
    ExtractAudioOutputDescriptor, ExtractAudioRequest,
};

use super::*;
use crate::handler::handler_test_support::{
    CUT_MATROSKA, config, stub_bin, transcode_audio_request,
};

fn audio_config(
    root: &Path,
    container: &str,
    codec: &str,
    snapshot_id: &str,
    language: &str,
    title: &str,
    default: u8,
) -> FfmpegConfig {
    let ffmpeg = stub_bin(
        root,
        "ffmpeg",
        "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
    );
    let ffprobe = stub_bin(
        root,
        "ffprobe",
        &format!(
            "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  *audio-stage*) cat <<'JSON'\n{{\"format\":{{\"format_name\":\"{container}\"}},\"streams\":[{{\"index\":1,\"codec_type\":\"audio\",\"codec_name\":\"{codec}\",\"channels\":6,\"channel_layout\":\"5.1\",\"tags\":{{\"snapshot_stream_id\":\"{snapshot_id}\",\"language\":\"{language}\",\"title\":\"{title}\"}},\"disposition\":{{\"default\":{default},\"forced\":0,\"comment\":0}}}}]}}\nJSON\n    ;;\n  *) cat <<'JSON'\n{{\"format\":{{\"format_name\":\"matroska\"}},\"streams\":[{{\"index\":1,\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"channels\":6,\"channel_layout\":\"5.1\",\"tags\":{{\"language\":\"eng\",\"title\":\"Main\"}},\"disposition\":{{\"default\":1,\"forced\":0,\"comment\":0}}}}]}}\nJSON\n    ;;\nesac\n"
        ),
    );
    FfmpegConfig::new(
        ffmpeg,
        ffprobe,
        "ffmpeg version test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
}

fn audio_config_two_outputs_reversed(root: &Path) -> FfmpegConfig {
    let ffmpeg = stub_bin(
        root,
        "ffmpeg",
        "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
    );
    let ffprobe = stub_bin(
        root,
        "ffprobe",
        "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  *audio-stage*) cat <<'JSON'\n{\"format\":{\"format_name\":\"matroska\"},\"streams\":[{\"index\":3,\"codec_type\":\"audio\",\"codec_name\":\"opus\",\"channels\":2,\"tags\":{\"snapshot_stream_id\":\"stream-3\",\"language\":\"jpn\",\"title\":\"Commentary\"},\"disposition\":{\"default\":0,\"forced\":0,\"comment\":1}},{\"index\":1,\"codec_type\":\"audio\",\"codec_name\":\"opus\",\"channels\":6,\"tags\":{\"snapshot_stream_id\":\"stream-1\",\"language\":\"eng\",\"title\":\"Main\"},\"disposition\":{\"default\":1,\"forced\":0,\"comment\":0}}]}\nJSON\n    ;;\n  *) cat <<'JSON'\n{\"format\":{\"format_name\":\"matroska\"},\"streams\":[{\"index\":1,\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"channels\":6,\"tags\":{\"language\":\"eng\",\"title\":\"Main\"},\"disposition\":{\"default\":1,\"forced\":0,\"comment\":0}},{\"index\":3,\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"channels\":2,\"tags\":{\"language\":\"jpn\",\"title\":\"Commentary\"},\"disposition\":{\"default\":0,\"forced\":0,\"comment\":1}}]}\nJSON\n    ;;\nesac\n",
    );
    FfmpegConfig::new(
        ffmpeg,
        ffprobe,
        "ffmpeg version test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
}

fn audio_extract_config(root: &Path, language: Option<&str>, title: Option<&str>) -> FfmpegConfig {
    let ffmpeg = stub_bin(
        root,
        "ffmpeg",
        "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
    );
    let tags = match (language, title) {
        (Some(language), Some(title)) => {
            format!("\"tags\":{{\"language\":\"{language}\",\"title\":\"{title}\"}},")
        }
        (Some(language), None) => format!("\"tags\":{{\"language\":\"{language}\"}},"),
        (None, Some(title)) => format!("\"tags\":{{\"title\":\"{title}\"}},"),
        (None, None) => String::new(),
    };
    let ffprobe = stub_bin(
        root,
        "ffprobe",
        &format!(
            "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  *extract-stage*) cat <<'JSON'\n{{\"format\":{{\"format_name\":\"ogg\"}},\"streams\":[{{\"index\":1,\"codec_type\":\"audio\",\"codec_name\":\"opus\",{tags}\"disposition\":{{\"default\":1,\"forced\":0,\"comment\":0}}}}]}}\nJSON\n    ;;\n  *) cat <<'JSON'\n{{\"format\":{{\"format_name\":\"matroska\"}},\"streams\":[{{\"index\":1,\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"tags\":{{\"language\":\"eng\",\"title\":\"Main\"}},\"disposition\":{{\"default\":1,\"forced\":0,\"comment\":0}}}}]}}\nJSON\n    ;;\nesac\n"
        ),
    );
    FfmpegConfig::new(
        ffmpeg,
        ffprobe,
        "ffmpeg version test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
}

async fn audio_expected(input: &Path) -> AudioExpectedFacts {
    let observed = crate::observe_file_facts(input).await.unwrap();
    AudioExpectedFacts {
        size_bytes: observed.size_bytes,
        content_hash: observed.content_hash,
        modified_at: observed.modified_at,
        local_file_key: None,
    }
}

fn extract_audio_request(
    root: &Path,
    input: &Path,
    expected: AudioExpectedFacts,
) -> ExtractAudioRequest {
    let stage = root.join("extract-stage");
    std::fs::create_dir_all(&stage).unwrap();
    ExtractAudioRequest {
        tag: None,
        input: ExtractAudioInput {
            path: input.to_string_lossy().into_owned(),
            expected,
        },
        output: ExtractAudioOutput {
            staging_root: stage.to_string_lossy().into_owned(),
            path: stage.join("input.audio.ogg").to_string_lossy().into_owned(),
            container: "ogg".to_owned(),
            audio_codec: "opus".to_owned(),
            overwrite: false,
        },
        selection: AudioStreamRef {
            snapshot_stream_id: "stream-1".to_owned(),
            provider_stream_index: 1,
        },
        outputs: None,
    }
}

fn plural_extract_audio_request(
    root: &Path,
    input: &Path,
    expected: AudioExpectedFacts,
) -> ExtractAudioRequest {
    let mut request = extract_audio_request(root, input, expected);
    let first = ExtractAudioOutputDescriptor {
        output_id: "extract_output_1".to_owned(),
        selection: request.selection.clone(),
        output: request.output.clone(),
    };
    let second = ExtractAudioOutputDescriptor {
        output_id: "extract_output_2".to_owned(),
        selection: AudioStreamRef {
            snapshot_stream_id: "stream-2".to_owned(),
            provider_stream_index: 2,
        },
        output: ExtractAudioOutput {
            staging_root: request.output.staging_root.clone(),
            path: root
                .join("extract-stage/input.second.audio.ogg")
                .to_string_lossy()
                .into_owned(),
            container: "ogg".to_owned(),
            audio_codec: "opus".to_owned(),
            overwrite: false,
        },
    };
    request.outputs = Some(vec![first, second]);
    request
}

fn audio_extract_plural_config(root: &Path, ffmpeg_body: &str) -> FfmpegConfig {
    audio_extract_plural_config_with_metadata(root, ffmpeg_body, false)
}

fn audio_extract_plural_config_with_metadata(
    root: &Path,
    ffmpeg_body: &str,
    identical_metadata: bool,
) -> FfmpegConfig {
    let ffmpeg = stub_bin(root, "ffmpeg", ffmpeg_body);
    let probe_body = "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  *extract-stage*second*) cat <<'JSON'\n{\"format\":{\"format_name\":\"ogg\"},\"streams\":[{\"index\":0,\"codec_type\":\"audio\",\"codec_name\":\"opus\",\"tags\":{\"snapshot_stream_id\":\"stream-2\",\"language\":\"jpn\",\"title\":\"Second\"},\"disposition\":{\"default\":0,\"forced\":0,\"comment\":0}}]}\nJSON\n    ;;\n  *extract-stage*) cat <<'JSON'\n{\"format\":{\"format_name\":\"ogg\"},\"streams\":[{\"index\":0,\"codec_type\":\"audio\",\"codec_name\":\"opus\",\"tags\":{\"snapshot_stream_id\":\"stream-1\",\"language\":\"eng\",\"title\":\"Main\"},\"disposition\":{\"default\":1,\"forced\":0,\"comment\":0}}]}\nJSON\n    ;;\n  *) cat <<'JSON'\n{\"format\":{\"format_name\":\"matroska\"},\"streams\":[{\"index\":1,\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"tags\":{\"language\":\"eng\",\"title\":\"Main\"},\"disposition\":{\"default\":1,\"forced\":0,\"comment\":0}},{\"index\":2,\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"tags\":{\"language\":\"jpn\",\"title\":\"Second\"},\"disposition\":{\"default\":0,\"forced\":0,\"comment\":0}}]}\nJSON\n    ;;\nesac\n";
    let probe_body = if identical_metadata {
        probe_body
            .replace("\"language\":\"jpn\"", "\"language\":\"eng\"")
            .replace("\"title\":\"Second\"", "\"title\":\"Main\"")
    } else {
        probe_body.to_owned()
    };
    let ffprobe = stub_bin(root, "ffprobe", &probe_body);
    FfmpegConfig::new(
        ffmpeg,
        ffprobe,
        "ffmpeg version test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
}

#[tokio::test]
async fn transcode_audio_existing_output_path_is_config_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "opus");
    tokio::fs::write(&request.output.path, b"exists")
        .await
        .unwrap();

    let err = handle_transcode_audio(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
}

#[tokio::test]
async fn incomplete_input_is_malformed_media_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, CUT_MATROSKA).await.unwrap();
    let expected = audio_expected(&input).await;
    let transcode = transcode_audio_request(dir.path(), &input, expected.clone(), "opus");
    let extract = extract_audio_request(dir.path(), &input, expected);
    let config = config(dir.path());

    let transcode_err = handle_transcode_audio(&transcode, &config)
        .await
        .unwrap_err();
    let extract_err = handle_extract_audio(&extract, &config).await.unwrap_err();

    for err in [transcode_err, extract_err] {
        assert_eq!(err.failure_class(), FailureClass::MalformedMedia);
        assert!(err.to_string().contains("media ends early"), "{err}");
    }
    assert!(!Path::new(&transcode.output.path).exists());
    assert!(!Path::new(&extract.output.path).exists());
}

#[tokio::test]
async fn transcode_audio_accepts_eac3_target() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "eac3");

    let result = handle_transcode_audio(
        &request,
        &audio_config(dir.path(), "matroska", "eac3", "stream-1", "eng", "Main", 1),
    )
    .await
    .unwrap();

    assert_eq!(result.output_audio_codecs, vec!["eac3".to_owned()]);
}

#[tokio::test]
async fn transcode_audio_rejects_unsupported_codec_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "mp3");

    let err = handle_transcode_audio(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
}

#[tokio::test]
async fn transcode_audio_rejects_unknown_profile_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request =
        transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "eac3");
    request.audio.profile = "premium".to_owned();

    let err = handle_transcode_audio(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
}

#[tokio::test]
async fn synthesize_audio_that_is_not_a_downmix_is_config_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request =
        transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "aac");
    request.audio.add_track = true;
    request.audio.target_channels = Some(6);
    let config = audio_config(dir.path(), "matroska", "aac", "stream-1", "eng", "Main", 1);

    let err = handle_transcode_audio(&request, &config).await.unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid, "{err}");
    assert!(err.to_string().contains("strict downmix"), "{err}");
}

#[tokio::test]
async fn synthesize_audio_without_target_channels_is_config_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request =
        transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "aac");
    request.audio.add_track = true;
    request.audio.target_channels = None;

    let err = handle_transcode_audio(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
}

#[tokio::test]
async fn extract_audio_output_path_outside_staging_root_is_config_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request = extract_audio_request(dir.path(), &input, audio_expected(&input).await);
    request.output.path = dir
        .path()
        .join("../escape.ogg")
        .to_string_lossy()
        .into_owned();

    let err = handle_extract_audio(&request, &config(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.error_code(), ErrorCode::WorkerConfigInvalid);
}

#[tokio::test]
async fn transcode_audio_rejects_selected_stream_id_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "opus");

    let err = handle_transcode_audio(
        &request,
        &audio_config(dir.path(), "matroska", "opus", "stream-9", "eng", "Main", 1),
    )
    .await
    .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::MalformedWorkerResult);
}

#[tokio::test]
async fn transcode_audio_rejects_selected_output_ordering_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let mut request =
        transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "opus");
    request.selection.selected_streams.push(AudioStreamRef {
        snapshot_stream_id: "stream-3".to_owned(),
        provider_stream_index: 3,
    });

    let err = handle_transcode_audio(&request, &audio_config_two_outputs_reversed(dir.path()))
        .await
        .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::MalformedWorkerResult);
}

#[tokio::test]
async fn transcode_audio_rejects_preservation_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "opus");

    let err = handle_transcode_audio(
        &request,
        &audio_config(dir.path(), "matroska", "opus", "stream-1", "fra", "Main", 1),
    )
    .await
    .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::MalformedWorkerResult);
}

#[tokio::test]
async fn extract_audio_rejects_dropped_source_language_or_title() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = extract_audio_request(dir.path(), &input, audio_expected(&input).await);

    let err = handle_extract_audio(
        &request,
        &audio_extract_config(dir.path(), None, Some("Main")),
    )
    .await
    .unwrap_err();

    assert_eq!(err.failure_class(), FailureClass::MalformedWorkerResult);
}

#[tokio::test]
async fn extract_audio_executes_plural_outputs_in_source_order() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = plural_extract_audio_request(dir.path(), &input, audio_expected(&input).await);

    let result = handle_extract_audio(
        &request,
        &audio_extract_plural_config(
            dir.path(),
            "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
        ),
    )
    .await
    .unwrap();

    let outputs = result.outputs.unwrap();
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0].output_id, "extract_output_1");
    assert_eq!(outputs[0].selection.snapshot_stream_id, "stream-1");
    assert_eq!(outputs[1].output_id, "extract_output_2");
    assert_eq!(outputs[1].selection.snapshot_stream_id, "stream-2");
    assert_eq!(outputs[1].output_language.as_deref(), Some("jpn"));
    assert_eq!(outputs[1].output_title.as_deref(), Some("Second"));
    assert!(Path::new(&outputs[0].path).is_file());
    assert!(Path::new(&outputs[1].path).is_file());
}

#[tokio::test]
async fn extract_audio_allows_identical_facts_for_distinct_plural_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = plural_extract_audio_request(dir.path(), &input, audio_expected(&input).await);

    let result = handle_extract_audio(
        &request,
        &audio_extract_plural_config_with_metadata(
            dir.path(),
            "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            true,
        ),
    )
    .await
    .unwrap();

    let outputs = result.outputs.unwrap();
    assert_ne!(outputs[0].output_id, outputs[1].output_id);
    assert_ne!(outputs[0].path, outputs[1].path);
    assert_eq!(outputs[0].output.size_bytes, outputs[1].output.size_bytes);
    assert_eq!(
        outputs[0].output.content_hash,
        outputs[1].output.content_hash
    );
    assert_eq!(outputs[0].output_language, outputs[1].output_language);
    assert_eq!(outputs[0].output_title, outputs[1].output_title);
}

#[tokio::test]
async fn extract_audio_rejects_plural_path_collision_before_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let marker = dir.path().join("ffmpeg-invoked");
    let mut request =
        plural_extract_audio_request(dir.path(), &input, audio_expected(&input).await);
    request.outputs.as_mut().unwrap()[1].output.path = request.outputs.as_ref().unwrap()[0]
        .output
        .path
        .to_uppercase();
    let ffmpeg = format!(
        "#!/bin/sh\nprintf invoked > '{}'\nexit 1\n",
        marker.display()
    );

    let error = handle_extract_audio(&request, &audio_extract_plural_config(dir.path(), &ffmpeg))
        .await
        .unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(!marker.exists());
}

#[tokio::test]
async fn extract_audio_second_output_failure_returns_no_partial_result() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();
    let request = plural_extract_audio_request(dir.path(), &input, audio_expected(&input).await);
    let ffmpeg = "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  *second*) exit 9 ;;\n  *) printf output > \"$last\" ;;\nesac\n";

    let error = handle_extract_audio(&request, &audio_extract_plural_config(dir.path(), ffmpeg))
        .await
        .unwrap_err();

    assert_eq!(
        error.failure_class(),
        FailureClass::ExternalSystemUnavailable
    );
    let outputs = request.outputs.as_ref().unwrap();
    assert!(Path::new(&outputs[0].output.path).is_file());
    assert!(!Path::new(&outputs[1].output.path).exists());
}

#[tokio::test]
async fn missing_audio_encoder_fails_before_input_access() {
    let dir = tempfile::tempdir().unwrap();
    for (codec, encoder) in [
        ("aac", "aac"),
        ("opus", "libopus"),
        ("eac3", "eac3"),
        ("ac3", "ac3"),
        ("flac", "flac"),
        ("alac", "alac"),
        ("pcm_s16le", "pcm_s16le"),
        ("pcm_s24le", "pcm_s24le"),
    ] {
        let request = transcode_audio_request(
            dir.path(),
            &dir.path().join("missing.mkv"),
            AudioExpectedFacts {
                size_bytes: 0,
                content_hash: "unused".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
            codec,
        );
        let config = config(dir.path()).with_available_audio_encoders(Vec::new());
        let error = handle_transcode_audio(&request, &config).await.unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
        assert!(
            error.to_string().contains(&format!("encoder `{encoder}`")),
            "{error}"
        );
        assert!(!Path::new(&request.output.path).exists());
    }
}

#[tokio::test]
async fn missing_audio_encoder_for_extraction_fails_before_input_access() {
    let dir = tempfile::tempdir().unwrap();
    let request = extract_audio_request(
        dir.path(),
        &dir.path().join("missing.mkv"),
        AudioExpectedFacts {
            size_bytes: 0,
            content_hash: "unused".to_owned(),
            modified_at: None,
            local_file_key: None,
        },
    );
    let config = config(dir.path()).with_available_audio_encoders(Vec::new());
    let error = handle_extract_audio(&request, &config).await.unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(error.to_string().contains("encoder `libopus`"), "{error}");
    assert!(!Path::new(&request.output.path).exists());
}

#[tokio::test]
async fn lossless_settings_on_lossy_target_fail_before_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.mkv");
    tokio::fs::write(&input, b"original media").await.unwrap();
    let mut request =
        transcode_audio_request(dir.path(), &input, audio_expected(&input).await, "aac");
    request.audio.lossless = Some(voom_worker_protocol::LosslessAudioSettings::default());
    let output_parent = dir.path().join("not-created");
    request.output.path = output_parent
        .join("audio.mkv")
        .to_string_lossy()
        .into_owned();
    let error = handle_transcode_audio(&request, &config(dir.path()))
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
    assert!(
        error.to_string().contains("lossless audio settings"),
        "{error}"
    );
    assert!(!output_parent.exists());
    assert_eq!(tokio::fs::read(&input).await.unwrap(), b"original media");
}

#[tokio::test]
async fn missing_pcm_mux_capability_fails_before_input_access() {
    let dir = tempfile::tempdir().unwrap();
    for codec in ["pcm_s16le", "pcm_s24le"] {
        let request = transcode_audio_request(
            dir.path(),
            &dir.path().join("missing.mkv"),
            AudioExpectedFacts {
                size_bytes: 0,
                content_hash: "unused".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
            codec,
        );
        let error = handle_transcode_audio(&request, &config(dir.path()))
            .await
            .unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
        assert!(error.to_string().contains("pcm_wavex"), "{error}");
        assert!(!Path::new(&request.output.path).exists());
    }
}

#[tokio::test]
async fn pcm_precision_conflict_precedes_encoder_and_input_access() {
    let dir = tempfile::tempdir().unwrap();
    for (codec, bits) in [("pcm_s16le", 24), ("pcm_s24le", 16)] {
        let mut request = transcode_audio_request(
            dir.path(),
            &dir.path().join("missing.mkv"),
            AudioExpectedFacts {
                size_bytes: 0,
                content_hash: "unused".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
            codec,
        );
        request.audio.lossless = Some(voom_worker_protocol::LosslessAudioSettings {
            bits_per_sample: Some(bits),
        });
        let config = config(dir.path()).with_available_audio_encoders(Vec::new());
        let error = handle_transcode_audio(&request, &config).await.unwrap_err();
        assert_eq!(error.error_code(), ErrorCode::WorkerConfigInvalid);
        assert!(
            error.to_string().contains("PCM precision settings"),
            "{error}"
        );
        assert!(!Path::new(&request.output.path).exists());
    }
}
