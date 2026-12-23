use std::path::PathBuf;
use voom_worker_protocol::AudioOutputStreamFact;

use super::*;
use crate::ffmpeg::audio_probe::{
    audio_facts_from_probe, audio_output_stream_fact, probe_audio_output, probe_audio_streams,
};
use crate::ffmpeg::ffmpeg_test_support::{
    extract_audio_request, ffprobe_synthesize_stub, flac_source_json, synthesize_audio_request,
    transcode_audio_request,
};
use crate::ffmpeg::{AudioOutputProbe, DEFAULT_PROCESS_TIMEOUT, FfmpegConfig, FfmpegError};

fn verify_lossless_output_facts(codec: &str) {
    let dir = tempfile::tempdir().unwrap();
    let mut source = flac_source_json();
    source["codec_name"] = serde_json::json!(codec);
    let sources = audio_facts_from_probe(&serde_json::json!({"streams":[source.clone()]})).unwrap();
    for synthesis in [false, true] {
        let mut request = transcode_audio_request(dir.path(), &[1], codec);
        request.audio.add_track = synthesis;
        request.audio.target_channels = synthesis.then_some(2);
        let mut actual = source.clone();
        if synthesis {
            actual["channels"] = serde_json::json!(2);
            actual["channel_layout"] = serde_json::json!("stereo");
        }
        let fact = audio_output_stream_fact(&actual, "stream-1".to_owned(), Some(codec))
            .unwrap()
            .unwrap();
        let mut probe = AudioOutputProbe {
            container: "mkv".to_owned(),
            audio_codecs: vec![codec.to_owned()],
            selected_output_streams: vec![fact],
            output_language: None,
            output_title: None,
        };
        let verify = |probe: &AudioOutputProbe| {
            if synthesis {
                verify_synthesize_audio_probe(&sources, &request, 2, probe)
            } else {
                verify_transcode_audio_probe(
                    &sources,
                    &request.selection.selected_streams,
                    &request,
                    probe,
                )
            }
        };
        verify(&probe).unwrap();
        let expected = probe.selected_output_streams[0].clone();
        for field in ["rate", "precision", "layout", "format", "channels"] {
            let output = &mut probe.selected_output_streams[0];
            *output = expected.clone();
            match field {
                "rate" => output.sample_rate = Some(44_100),
                "precision" => output.bits_per_sample = Some(16),
                "layout" => output.channel_layout = Some("5.1(side)".to_owned()),
                "format" => output.sample_format = Some("flt".to_owned()),
                _ => output.channels = None,
            }
            assert!(verify(&probe).is_err(), "{field}, synthesis={synthesis}");
        }
    }
}

#[tokio::test]
async fn synthesize_rejects_unexpected_or_unobserved_companion_default() {
    let dir = tempfile::tempdir().unwrap();
    let ffprobe = ffprobe_synthesize_stub(dir.path());
    let config = FfmpegConfig::new(
        PathBuf::from("unused"),
        ffprobe,
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    let sources = probe_audio_streams(&config, &dir.path().join("input.mkv"))
        .await
        .unwrap();
    let request = synthesize_audio_request(dir.path());
    let mut probe = probe_audio_output(
        &config,
        &dir.path().join("out.mkv"),
        "mkv",
        &request.selection.selected_streams,
        Some("aac"),
    )
    .await
    .unwrap();
    for unexpected in [Some(true), None] {
        probe.selected_output_streams[0].default = unexpected;
        assert!(
            matches!(verify_synthesize_audio_probe(&sources[..1], &request, 2, &probe), Err(FfmpegError::OutputFactsMismatch(message)) if message.contains("non-default"))
        );
    }
}

#[test]
fn ac3_output_verifiers_reject_missing_or_inconsistent_layouts() {
    let dir = tempfile::tempdir().unwrap();
    let sources = audio_facts_from_probe(&serde_json::json!({"streams":[
        {"index":1,"codec_type":"audio","codec_name":"flac","channels":6,
         "channel_layout":"5.1","disposition":{"default":0}}
    ]}))
    .unwrap();
    let request = transcode_audio_request(dir.path(), &[1], "ac3");
    let mut probe = AudioOutputProbe {
        container: "mkv".to_owned(),
        audio_codecs: vec!["ac3".to_owned()],
        output_language: None,
        output_title: None,
        selected_output_streams: vec![AudioOutputStreamFact {
            sample_rate: None,
            sample_format: None,
            bits_per_sample: None,
            snapshot_stream_id: "stream-1".to_owned(),
            output_provider_stream_index: 1,
            codec: "ac3".to_owned(),
            language: None,
            title: None,
            default: Some(false),
            disposition: sources[0].disposition.clone(),
            channels: Some(6),
            channel_layout: Some("5.1(side)".to_owned()),
        }],
    };
    assert!(
        verify_transcode_audio_probe(
            &sources,
            &request.selection.selected_streams,
            &request,
            &probe
        )
        .is_ok()
    );
    assert!(verify_synthesize_audio_probe(&sources, &request, 6, &probe).is_ok());
    for layout in [None, Some("6.0"), Some("stereo")] {
        probe.selected_output_streams[0].channel_layout = layout.map(str::to_owned);
        assert!(
            verify_transcode_audio_probe(
                &sources,
                &request.selection.selected_streams,
                &request,
                &probe
            )
            .is_err()
        );
        assert!(verify_synthesize_audio_probe(&sources, &request, 6, &probe).is_err());
    }
    probe.selected_output_streams[0].channels = Some(2);
    probe.selected_output_streams[0].channel_layout = Some("stereo".to_owned());
    assert!(
        verify_transcode_audio_probe(
            &sources,
            &request.selection.selected_streams,
            &request,
            &probe
        )
        .is_err()
    );
    assert!(verify_synthesize_audio_probe(&sources, &request, 6, &probe).is_err());
}

#[test]
fn lossless_output_facts_must_match_source_or_transform() {
    for codec in ["flac", "alac", "pcm_s24le"] {
        verify_lossless_output_facts(codec);
    }
}

#[test]
fn eac3_postcheck_preserves_title_and_channel_contract() {
    let source = serde_json::json!({"index":1,"codec_type":"audio","codec_name":"flac", "channels":6,
        "channel_layout":"5.1", "tags":{"language":"eng","title":"Main"},
        "disposition":{"default":1,"forced":0,"comment":0}});
    let sources = audio_facts_from_probe(&serde_json::json!({"streams":[source.clone()]})).unwrap();
    let mut encoded = source;
    encoded["codec_name"] = serde_json::json!("eac3");
    let output = audio_output_stream_fact(&encoded, "selected".to_owned(), Some("eac3"))
        .unwrap()
        .unwrap();
    verify_preserved_audio_metadata(&sources[0], &output).unwrap();
    let mut wrong_title = output.clone();
    wrong_title.title = Some("Changed".to_owned());
    assert!(
        matches!(verify_preserved_audio_metadata(&sources[0], &wrong_title),
        Err(FfmpegError::OutputFactsMismatch(message)) if message == "selected audio title mismatch")
    );
    let mut wrong_channels = output;
    wrong_channels.channels = Some(2);
    assert!(
        matches!(verify_preserved_audio_metadata(&sources[0], &wrong_channels),
        Err(FfmpegError::OutputFactsMismatch(message)) if message == "selected audio channel count mismatch")
    );
}

#[test]
fn und_and_a_missing_language_are_the_same_in_every_audio_check() {
    let dir = tempfile::tempdir().unwrap();
    let audio = |codec: &str, language: Option<&str>| {
        let mut stream = serde_json::json!({
            "index": 1, "codec_type": "audio", "codec_name": codec, "channels": 2,
            "channel_layout": "stereo", "tags": {}, "disposition": {"default": 0}
        });
        if let Some(language) = language {
            stream["tags"]["language"] = serde_json::json!(language);
        }
        stream
    };
    for (source, output, same) in [
        (Some("und"), None, true),
        (None, Some("und"), true),
        (Some("und"), Some("und"), true),
        (None, None, true),
        (Some("eng"), Some("eng"), true),
        (Some("eng"), Some("jpn"), false),
        (Some("eng"), None, false),
        (Some("eng"), Some("und"), false),
        (None, Some("eng"), false),
        (Some("und"), Some("eng"), false),
    ] {
        let sources =
            audio_facts_from_probe(&serde_json::json!({"streams": [audio("flac", source)]}))
                .unwrap();
        let probe = |codec: &str, container: &str| AudioOutputProbe {
            container: container.to_owned(),
            audio_codecs: vec![codec.to_owned()],
            selected_output_streams: vec![
                audio_output_stream_fact(&audio(codec, output), "stream-1".to_owned(), Some(codec))
                    .unwrap()
                    .unwrap(),
            ],
            output_language: None,
            output_title: None,
        };
        let request = transcode_audio_request(dir.path(), &[1], "aac");
        let transcode = verify_transcode_audio_probe(
            &sources,
            &request.selection.selected_streams,
            &request,
            &probe("aac", "mkv"),
        );
        let synthesis = verify_synthesize_audio_probe(&sources, &request, 2, &probe("aac", "mkv"));
        let extract = verify_extract_audio_probe(
            &sources[0],
            &extract_audio_request(dir.path(), 1),
            &probe("opus", "ogg"),
        );
        // Extraction accepts a language that `FFmpeg` takes from the file's own tags.
        let extract_same = same || source.is_none();
        for (check, result, same) in [
            ("transcode", transcode, same),
            ("synthesis", synthesis, same),
            ("extract", extract, extract_same),
        ] {
            assert_eq!(
                result.is_ok(),
                same,
                "{check}: {source:?} -> {output:?}: {result:?}"
            );
        }
    }
}
