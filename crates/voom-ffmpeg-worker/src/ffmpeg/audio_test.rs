use std::path::{Path, PathBuf};
use voom_worker_protocol::{AudioStreamRef, ExtractAudioOutput, ExtractAudioRequest};

use super::*;
use crate::ffmpeg::audio_probe::stream_tag;
use crate::ffmpeg::ffmpeg_test_support::{
    arg_capture_ffmpeg, audio_probe_stub, ffprobe_synthesize_stub, flac_source_json, stub_bin,
    synthesize_audio_request, transcode_audio_request,
};
use crate::ffmpeg::probe::probe_json;
use crate::ffmpeg::{DEFAULT_PROCESS_TIMEOUT, FfmpegConfig};

fn compatibility_settings() -> voom_worker_protocol::AudioCompatibilitySettings {
    voom_worker_protocol::AudioCompatibilitySettings {
        retained_streams: vec![
            voom_worker_protocol::CompatibilityStreamIdentity {
                snapshot_stream_id: "stream-0".to_owned(),
                provider_stream_index: 0,
            },
            voom_worker_protocol::CompatibilityStreamIdentity {
                snapshot_stream_id: "stream-1".to_owned(),
                provider_stream_index: 1,
            },
        ],
        source_snapshot_stream_id: "stream-1".to_owned(),
        source_channels: 2,
        source_channel_layout: "stereo".to_owned(),
        target_channel_layout: "stereo".to_owned(),
    }
}

fn generated_compatibility_source(dir: &Path) -> PathBuf {
    let input = dir.join("input.mkv");
    let generated = std::process::Command::new("ffmpeg")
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
            "anullsrc=r=48000:cl=stereo",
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
            "-metadata:s:a:0",
            "language=eng",
        ])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    input
}

fn with_subtitle(source: &Path) -> PathBuf {
    let captions = source.with_file_name("captions.srt");
    std::fs::write(&captions, "1\n00:00:00,000 --> 00:00:00,100\nHi\n").unwrap();
    let input = source.with_file_name("subtitled.mkv");
    let muxed = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(source)
        .arg("-i")
        .arg(&captions)
        .args(["-map", "0", "-map", "1", "-c", "copy"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        muxed.status.success(),
        "{}",
        String::from_utf8_lossy(&muxed.stderr)
    );
    input
}

fn extract_audio_request(root: &Path, selected: u32) -> ExtractAudioRequest {
    ExtractAudioRequest {
        input: voom_worker_protocol::ExtractAudioInput {
            path: root.join("input.mkv").to_string_lossy().into_owned(),
            expected: voom_worker_protocol::AudioExpectedFacts {
                size_bytes: 5,
                content_hash: "blake3:input".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
        },
        output: ExtractAudioOutput {
            staging_root: root.to_string_lossy().into_owned(),
            path: root.join("out.ogg").to_string_lossy().into_owned(),
            container: "ogg".to_owned(),
            audio_codec: "opus".to_owned(),
            overwrite: false,
        },
        selection: AudioStreamRef {
            snapshot_stream_id: format!("stream-{selected}"),
            provider_stream_index: selected,
        },
        outputs: None,
    }
}

fn ffprobe_audio_stub(
    dir: &Path,
    container: &str,
    first_codec: &str,
    third_codec: &str,
) -> PathBuf {
    let streams = serde_json::json!({"format":{"format_name":container},"streams":[
        {"index":1,"codec_type":"audio","codec_name":first_codec,"channels":6,"channel_layout":"5.1",
         "tags":{"language":"eng","title":"Main"},"disposition":{"default":1,"forced":0,"comment":0}},
        {"index":2,"codec_type":"audio","codec_name":"aac","channels":2},
        {"index":3,"codec_type":"audio","codec_name":third_codec,
         "tags":{"language":"jpn","title":"Commentary"},"disposition":{"default":0,"forced":0,"comment":1}}
    ]});
    audio_probe_stub(dir, streams.clone(), streams)
}

async fn verify_lossless_bad_facts(codec: &str) {
    let mut invalid_sources = Vec::new();
    for field in [
        "sample_rate",
        "sample_fmt",
        "bits_per_raw_sample",
        "channels",
        "channel_layout",
    ] {
        let mut source = flac_source_json();
        source.as_object_mut().unwrap().remove(field);
        invalid_sources.push(source);
    }
    for (field, value) in [
        (
            "sample_rate",
            serde_json::json!(if codec == "flac" { 655_351 } else { 0 }),
        ),
        ("sample_fmt", serde_json::json!("fltp")),
        ("bits_per_raw_sample", serde_json::json!(32)),
        ("channels", serde_json::json!(10)),
        ("channel_layout", serde_json::json!("stereo")),
    ] {
        let mut source = flac_source_json();
        source[field] = value;
        invalid_sources.push(source);
    }
    for bad in invalid_sources {
        for synthesis in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut first = flac_source_json();
            first["index"] = serde_json::json!(0);
            let json =
                serde_json::json!({"format":{"format_name":"matroska"},"streams":[first,bad]});
            let ffprobe = stub_bin(
                dir.path(),
                "ffprobe",
                &format!("#!/bin/sh\ncat <<'JSON'\n{json}\nJSON\n"),
            );
            let ffmpeg = stub_bin(
                dir.path(),
                "ffmpeg",
                "#!/bin/sh\nfor last; do :; done\nprintf output > \"$last\"\n",
            );
            let config =
                FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);
            let mut request = transcode_audio_request(dir.path(), &[0, 1], codec);
            request.audio.add_track = synthesis;
            request.audio.target_channels = synthesis.then_some(1);
            let output = dir.path().join("out.mkv");
            let error =
                run_ffmpeg_transcode_audio(&config, &dir.path().join("in"), &output, &request)
                    .await
                    .unwrap_err();
            assert!(
                error.to_string().contains("FLAC")
                    || error.to_string().contains("audio sample facts")
                    || (synthesis && error.to_string().contains("strict downmix")),
                "{bad}: {error}"
            );
            assert!(
                !output.exists(),
                "a bad later selection must prevent encoder startup"
            );
        }
    }
}

async fn verify_lossless_settings(codec: &str) {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("args");
    let mut source = flac_source_json();
    source["codec_name"] = serde_json::json!(codec);
    let json = serde_json::json!({"format":{"format_name":"matroska"},"streams":[source]});
    let ffprobe = stub_bin(
        dir.path(),
        "ffprobe",
        &format!("#!/bin/sh\ncat <<'JSON'\n{json}\nJSON\n"),
    );
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nfor last; do :; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);
    let mut request = transcode_audio_request(dir.path(), &[1], codec);
    let output = dir.path().join("out");
    run_ffmpeg_transcode_audio(&config, &dir.path().join("in"), &output, &request)
        .await
        .unwrap();
    let args = std::fs::read_to_string(&args_path).unwrap();
    for setting in [
        format!("-c:a:0\n{codec}\n").as_str(),
        if codec == "alac" {
            "-sample_fmt:a:0\ns32p\n"
        } else {
            "-sample_fmt:a:0\ns32\n"
        },
        "-bits_per_raw_sample:a:0\n24\n",
        "-ar:a:0\n48000\n",
        "-channel_layout:a:0\n5.1\n",
    ] {
        assert!(args.contains(setting), "missing {setting}: {args}");
    }
    assert_eq!(
        args.contains("-compression_level:a:0\n5\n"),
        codec == "flac"
    );
    assert!(
        !args.contains("-b:a:"),
        "lossless encoding has no target bitrate"
    );
    request.audio.lossless = Some(voom_worker_protocol::LosslessAudioSettings {
        bits_per_sample: Some(16),
    });
    std::fs::remove_file(&output).unwrap();
    let error = run_ffmpeg_transcode_audio(&config, &dir.path().join("in"), &output, &request)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("without reduction")
            || error.to_string().contains("PCM precision"),
        "{error}"
    );
    assert!(!output.exists());
}

#[tokio::test]
async fn compatibility_validates_actual_source_before_encoding() {
    // The stub reports a six-channel source while the request pins stereo.
    // A rejected source must never reach the output-writing FFmpeg stub.
    let dir = tempfile::tempdir().unwrap();
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        "#!/bin/sh\nfor last; do :; done\nprintf output > \"$last\"\n",
    );
    let config = FfmpegConfig::new(
        ffmpeg,
        ffprobe_synthesize_stub(dir.path()),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    let mut request = synthesize_audio_request(dir.path());
    request.audio.compatibility = Some(compatibility_settings());
    let output = dir.path().join("out.mkv");
    let result =
        run_ffmpeg_transcode_audio(&config, &dir.path().join("input.mkv"), &output, &request).await;
    assert!(
        result.is_err(),
        "actual source facts must match pinned compatibility settings"
    );
    assert!(
        !output.exists(),
        "bad source facts must fail before encoding"
    );
}

#[tokio::test]
async fn compatibility_encoding_preserves_originals_and_identity() {
    let dir = tempfile::tempdir().unwrap();
    let input = with_subtitle(&generated_compatibility_source(dir.path()));
    let config = FfmpegConfig::new(
        PathBuf::from("ffmpeg"),
        PathBuf::from("ffprobe"),
        "8".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    let mut request = synthesize_audio_request(dir.path());
    let mut settings = compatibility_settings();
    settings
        .retained_streams
        .push(voom_worker_protocol::CompatibilityStreamIdentity {
            snapshot_stream_id: "stream-2".to_owned(),
            provider_stream_index: 2,
        });
    request.audio.compatibility = Some(settings);
    let output = dir.path().join("out.mkv");
    let result = run_ffmpeg_transcode_audio(&config, &input, &output, &request)
        .await
        .unwrap();
    assert_eq!(result.selected_output_streams[0].channels, Some(2));
    let actual = probe_json(&config, &output).await.unwrap();
    let streams = actual["streams"].as_array().unwrap();
    assert_eq!(
        streams.len(),
        4,
        "one companion, copied original video, audio and subtitle"
    );
    assert_eq!(streams[1]["codec_name"], "flac");
    assert_eq!(
        stream_tag(&streams[1], "voom_compatibility_stream_id").as_deref(),
        Some("stream-1")
    );
    assert_eq!(
        stream_tag(&streams[2], "voom_compatibility_stream_id").as_deref(),
        Some("synth-1")
    );
    assert_eq!(
        stream_tag(&streams[2], "voom_compatibility_source_stream_id").as_deref(),
        Some("stream-1")
    );
    assert_eq!(streams[2]["codec_name"], "aac");
    assert_eq!(streams[2]["channel_layout"], "stereo");
    assert_eq!(streams[2]["disposition"]["default"], 0);
    assert_eq!(streams[3]["codec_type"], "subtitle");
    assert_eq!(
        stream_tag(&streams[3], "voom_compatibility_stream_id").as_deref(),
        Some("stream-2")
    );
}

#[tokio::test]
async fn audio_transcode_maps_all_streams_and_encodes_only_selected_audio_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("args.txt");
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    let ffprobe = ffprobe_audio_stub(dir.path(), "matroska", "opus", "opus");
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();

    run_ffmpeg_transcode_audio(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &input,
        &output,
        &transcode_audio_request(dir.path(), &[1, 3], "opus"),
    )
    .await
    .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-map\n0\n"));
    assert!(args.contains("-c\ncopy\n"));
    assert!(args.contains("-c:a:0\nlibopus\n"));
    assert!(args.contains("-c:a:2\nlibopus\n"));
    assert!(!args.contains("-c:a:1\nlibopus\n"));
    // opus default profile is 48 kbps/channel: stream 1 is 6-channel (288k);
    // stream 3 reports no channel count and falls back to stereo (96k).
    assert!(args.contains("-b:a:0\n288k\n"));
    assert!(args.contains("-b:a:2\n96k\n"));
}

#[tokio::test]
async fn eac3_transcode_5_1_emits_eac3_encoder_and_channel_scaled_bitrate() {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("args.txt");
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    let ffprobe = ffprobe_audio_stub(dir.path(), "matroska", "eac3", "eac3");
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();

    let probe = run_ffmpeg_transcode_audio(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &input,
        &output,
        &transcode_audio_request(dir.path(), &[1], "eac3"),
    )
    .await
    .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-c:a:0\neac3\n"));
    // eac3 default profile is 96 kbps/channel; a 5.1 (6-channel) source → 576k.
    assert!(args.contains("-b:a:0\n576k\n"));
    // The 6-channel (5.1) layout is preserved and verified in the output probe.
    assert_eq!(
        probe.selected_output_streams[0].channels,
        Some(6),
        "eac3 5.1 output must preserve six channels"
    );
}

#[tokio::test]
async fn audio_extraction_maps_exactly_one_selected_audio_stream() {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("args.txt");
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    let ffprobe = ffprobe_audio_stub(dir.path(), "ogg", "opus", "opus");
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.ogg");
    tokio::fs::write(&input, b"input").await.unwrap();

    run_ffmpeg_extract_audio(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &input,
        &output,
        &extract_audio_request(dir.path(), 3),
    )
    .await
    .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-map\n0:3\n"));
    assert!(!args.contains("-map\n0\n"));
    assert!(args.contains("-metadata:s:a:0\nsnapshot_stream_id=stream-3\n"));
}

#[tokio::test]
async fn opus_extraction_requests_ogg_output() {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("args.txt");
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    let ffprobe = ffprobe_audio_stub(dir.path(), "ogg", "opus", "opus");
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.ogg");
    tokio::fs::write(&input, b"input").await.unwrap();

    run_ffmpeg_extract_audio(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &input,
        &output,
        &extract_audio_request(dir.path(), 1),
    )
    .await
    .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-f\nogg\n"));
    assert!(args.contains("-c:a\nlibopus\n"));
    assert!(args.contains("-mapping_family\n1\n"));
    assert!(args.contains("-channel_layout\n5.1\n"));
}

#[tokio::test]
async fn audio_transcode_writes_metadata_and_disposition_for_selected_streams() {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("args.txt");
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    let ffprobe = ffprobe_audio_stub(dir.path(), "matroska", "opus", "opus");
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();

    run_ffmpeg_transcode_audio(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &input,
        &output,
        &transcode_audio_request(dir.path(), &[1], "opus"),
    )
    .await
    .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-metadata:s:a:0\nlanguage=eng\n"));
    assert!(args.contains("-metadata:s:a:0\ntitle=Main\n"));
    assert!(args.contains("-disposition:a:0\n+default\n"));
}

#[tokio::test]
async fn audio_extraction_writes_source_language_and_title_metadata_when_present() {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("args.txt");
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    let ffprobe = ffprobe_audio_stub(dir.path(), "ogg", "opus", "opus");
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.ogg");
    tokio::fs::write(&input, b"input").await.unwrap();

    run_ffmpeg_extract_audio(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &input,
        &output,
        &extract_audio_request(dir.path(), 1),
    )
    .await
    .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    assert!(args.contains("-metadata:s:a:0\nlanguage=eng\n"));
    assert!(args.contains("-metadata:s:a:0\ntitle=Main\n"));
}

#[tokio::test]
async fn synthesize_audio_places_companion_after_the_source_audio() {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("args.txt");
    let ffmpeg = stub_bin(
        dir.path(),
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    let ffprobe = ffprobe_synthesize_stub(dir.path());
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("out.mkv");
    tokio::fs::write(&input, b"input").await.unwrap();

    let probe = run_ffmpeg_transcode_audio(
        &FfmpegConfig::new(
            ffmpeg,
            ffprobe,
            "ffmpeg version test".to_owned(),
            DEFAULT_PROCESS_TIMEOUT,
        ),
        &input,
        &output,
        &synthesize_audio_request(dir.path()),
    )
    .await
    .unwrap();

    let args = std::fs::read_to_string(args_path).unwrap();
    // Both source audio streams are copied, then the first is mapped again and
    // encoded as audio ordinal 2, before the subtitle and the attachments.
    let lines = args.lines().collect::<Vec<_>>();
    let maps = lines
        .windows(2)
        .filter(|pair| pair[0] == "-map")
        .map(|pair| pair[1])
        .collect::<Vec<_>>();
    assert_eq!(maps, ["0:1", "0:4", "0:1", "0:5", "0:t?"]);
    assert!(args.contains("-c\ncopy\n"));
    assert!(args.contains("-c:a:2\naac\n"));
    // Downmix to stereo; aac default profile is 64 kbps/channel → 128k.
    assert!(args.contains("-ac:a:2\n2\n"));
    assert!(args.contains("-b:a:2\n128k\n"));
    assert!(args.contains("-metadata:s:a:2\nsnapshot_stream_id=synth-1\n"));
    assert!(args.contains("-disposition:a:0\n+default\n"));
    assert!(args.contains("-disposition:a:2\n-default\n"));
    assert_eq!(probe.selected_output_streams[0].default, Some(false));
    // The companion carries the downmixed channel count, not the source's six.
    assert_eq!(probe.selected_output_streams[0].channels, Some(2));
    assert_eq!(probe.selected_output_streams[0].codec, "aac");
}

#[tokio::test]
async fn synthesize_multiple_companions_preserves_original_default_selection() {
    for source_default in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (ffmpeg, args_path) = arg_capture_ffmpeg(dir.path());
        let streams = serde_json::json!([
            {"index":1,"codec_type":"audio","codec_name":"eac3","channels":6,
             "tags":{"language":"eng","title":"Main"},
             "disposition":{"default":u8::from(source_default),"forced":1,"comment":1}},
            {"index":3,"codec_type":"audio","codec_name":"eac3","channels":6,
             "tags":{"language":"jpn"},"disposition":{"default":0}}
        ]);
        let mut output_streams = streams.as_array().unwrap().clone();
        for (offset, language) in ["eng", "jpn"].into_iter().enumerate() {
            output_streams.push(serde_json::json!({
                "index":4+offset,"codec_type":"audio","codec_name":"aac","channels":2,
                "tags":{"language":language,"snapshot_stream_id":format!("synth-{offset}")},
                "disposition":{"default":0,"forced":1,"comment":1}
            }));
        }
        let ffprobe = audio_probe_stub(
            dir.path(),
            serde_json::json!({"format":{"format_name":"matroska"},"streams":streams}),
            serde_json::json!({"format":{"format_name":"matroska"},"streams":output_streams}),
        );
        let mut request = synthesize_audio_request(dir.path());
        request.selection.selected_streams = [1, 3]
            .into_iter()
            .enumerate()
            .map(|(i, index)| AudioStreamRef {
                snapshot_stream_id: format!("synth-{i}"),
                provider_stream_index: index,
            })
            .collect();
        let input = dir.path().join("input.mkv");
        tokio::fs::write(&input, b"input").await.unwrap();
        run_ffmpeg_transcode_audio(
            &FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT),
            &input,
            &dir.path().join("out.mkv"),
            &request,
        )
        .await
        .unwrap();
        let args = std::fs::read_to_string(args_path).unwrap();
        let original_flag = if source_default {
            "+default"
        } else {
            "-default"
        };
        assert!(
            args.contains(&format!("-disposition:a:0\n{original_flag}\n")),
            "original default selection must remain explicit"
        );
        assert!(args.contains("-disposition:a:1\n-default\n"));
        for ordinal in [2, 3] {
            assert!(
                args.contains(&format!("-disposition:a:{ordinal}\n-default\n")),
                "companions cannot compete with original default selection"
            );
        }
        assert!(args.contains(if source_default {
            "default+forced+comment"
        } else {
            "forced+comment"
        }));
    }
}

#[tokio::test]
async fn ordinary_companion_does_not_inherit_compatibility_identity() {
    let dir = tempfile::tempdir().unwrap();
    let input = generated_compatibility_source(dir.path());
    let config = FfmpegConfig::new(
        PathBuf::from("ffmpeg"),
        PathBuf::from("ffprobe"),
        "8".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    let mut compatibility = synthesize_audio_request(dir.path());
    compatibility.audio.compatibility = Some(compatibility_settings());
    let compatible = dir.path().join("compatible.mkv");
    run_ffmpeg_transcode_audio(&config, &input, &compatible, &compatibility)
        .await
        .unwrap();
    let mut ordinary = synthesize_audio_request(dir.path());
    ordinary.audio.target_channels = Some(1);
    ordinary.selection.selected_streams = vec![AudioStreamRef {
        snapshot_stream_id: "ordinary-1".to_owned(),
        provider_stream_index: 2,
    }];
    let output = dir.path().join("ordinary.mkv");
    run_ffmpeg_transcode_audio(&config, &compatible, &output, &ordinary)
        .await
        .unwrap();
    let actual = probe_json(&config, &output).await.unwrap();
    let streams = actual["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 4);
    assert_eq!(
        stream_tag(&streams[2], "voom_compatibility_stream_id").as_deref(),
        Some("synth-1")
    );
    assert_eq!(
        stream_tag(&streams[2], "voom_compatibility_source_stream_id").as_deref(),
        Some("stream-1")
    );
    assert_eq!(
        stream_tag(&streams[3], "voom_compatibility_stream_id").as_deref(),
        Some("ordinary-1"),
        "a new ordinary companion cannot reuse the source identity"
    );
    assert!(
        stream_tag(&streams[3], "voom_compatibility_source_stream_id").is_none(),
        "ordinary companions cannot impersonate the existing compatibility companion"
    );
    assert_eq!(streams[3]["disposition"]["default"], 0);
    assert_eq!(streams[3]["channels"], 1);
}

#[tokio::test]
async fn ac3_rejects_unsupported_source_facts_before_creating_output() {
    for (channels, layout) in [
        (None, Some("stereo")),
        (Some(2), None),
        (Some(0), Some("stereo")),
        (Some(2), Some("mono")),
        (Some(3), Some("3.0")),
        (Some(8), Some("7.1")),
        (Some(6), Some("6.0")),
        (Some(6), Some("unknown")),
        (Some(8), None),
        (Some(8), Some("unknown")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = serde_json::json!({"format":{"format_name":"matroska"},"streams":[
            {"index":1,"codec_type":"audio","codec_name":"flac","channels":channels,"channel_layout":layout}
        ]});
        let ffprobe = stub_bin(
            dir.path(),
            "ffprobe",
            &format!("#!/bin/sh\ncat <<'JSON'\n{source}\nJSON\n"),
        );
        let ffmpeg = stub_bin(
            dir.path(),
            "ffmpeg",
            "#!/bin/sh\nfor last; do :; done\nprintf output > \"$last\"\n",
        );
        let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);
        for synthesis in [false, true] {
            if synthesis && channels == Some(8) && layout == Some("7.1") {
                continue;
            }
            let mut request = transcode_audio_request(dir.path(), &[1], "ac3");
            request.audio.add_track = synthesis;
            request.audio.target_channels = synthesis.then_some(1);
            let output = dir.path().join("out.mkv");
            let result = run_ffmpeg_transcode_audio(
                &config,
                &dir.path().join("input.mkv"),
                &output,
                &request,
            )
            .await;
            assert!(
                result.is_err(),
                "{channels:?}/{layout:?}, synthesis={synthesis}"
            );
            assert!(
                !output.exists(),
                "invalid {channels:?}/{layout:?} must fail before output creation"
            );
        }
    }
}

#[tokio::test]
async fn ac3_synthesis_rejects_unsupported_target_before_probing() {
    let dir = tempfile::tempdir().unwrap();
    let config = FfmpegConfig::new(
        PathBuf::from("unused"),
        PathBuf::from("unused"),
        "test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    );
    for count in [0, 3, 8, u64::MAX] {
        let mut request = synthesize_audio_request(dir.path());
        request.audio.target_codec = "ac3".to_owned();
        request.audio.target_channels = Some(count);
        let error = run_ffmpeg_transcode_audio(
            &config,
            &dir.path().join("missing"),
            &dir.path().join("out"),
            &request,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("AC-3 synthesis supports"),
            "{error}"
        );
        assert!(!dir.path().join("out").exists());
    }
}

#[tokio::test]
async fn lossless_rejects_bad_facts_before_output() {
    for codec in ["flac", "alac", "pcm_s24le"] {
        verify_lossless_bad_facts(codec).await;
    }
}

#[tokio::test]
async fn lossless_settings_emit_precision_without_bitrate() {
    for codec in ["flac", "alac", "pcm_s24le"] {
        verify_lossless_settings(codec).await;
    }
}

#[tokio::test]
async fn eac3_rejects_unsupported_source_facts_before_encoding() {
    for (channels, layout) in [
        (Some(8), Some("7.1")),
        (Some(6), Some("6.0")),
        (Some(7), Some("6.1")),
        (Some(2), Some("mono")),
        (Some(0), Some("stereo")),
        (None, Some("stereo")),
        (Some(2), None),
        (Some(2), Some("")),
        (Some(6), Some("unknown")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("encoded");
        let ffmpeg = stub_bin(
            dir.path(),
            "ffmpeg",
            &format!(
                "#!/bin/sh\ntouch '{}'\nfor last; do :; done\nprintf output > \"$last\"\n",
                marker.display()
            ),
        );
        let mut source = serde_json::json!({"format":{"format_name":"matroska"},"streams":[
            {"index":1,"codec_type":"audio","codec_name":"flac","channels":channels,"channel_layout":layout}
        ]});
        if channels.is_none() {
            source["streams"][0]
                .as_object_mut()
                .unwrap()
                .remove("channels");
        }
        if layout.is_none() {
            source["streams"][0]
                .as_object_mut()
                .unwrap()
                .remove("channel_layout");
        }
        let ffprobe = audio_probe_stub(dir.path(), source.clone(), source);
        let config = FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);
        let output = dir.path().join("out.mkv");
        let error = run_ffmpeg_transcode_audio(
            &config,
            &dir.path().join("input.mkv"),
            &output,
            &transcode_audio_request(dir.path(), &[1], "eac3"),
        )
        .await
        .unwrap_err();
        assert!(
            !marker.exists(),
            "unsupported {channels:?}/{layout:?} must not invoke the encoder"
        );
        assert!(
            !output.exists(),
            "unsupported layout must fail before output creation"
        );
        assert!(error.to_string().contains("E-AC-3"), "{error}");
    }
}

#[tokio::test]
async fn eac3_source_admission_accepts_supported_pairs_and_ignores_unselected_streams() {
    for (channels, layouts) in [
        (1, vec!["mono"]),
        (2, vec!["stereo", "2 channels (FC+LFE)"]),
        (3, vec!["2.1", "3.0", "3.0(back)"]),
        (
            4,
            vec![
                "3.1",
                "4.0",
                "quad",
                "quad(side)",
                "4 channels (FL+FR+LFE+BC)",
            ],
        ),
        (5, vec!["4.1", "5.0", "5.0(side)"]),
        (6, vec!["5.1", "5.1(side)"]),
    ] {
        for layout in layouts {
            let dir = tempfile::tempdir().unwrap();
            let source = serde_json::json!({"format":{"format_name":"matroska"},"streams":[
                {"index":1,"codec_type":"audio","codec_name":"eac3","channels":channels,"channel_layout":layout},
                {"index":2,"codec_type":"audio","codec_name":"flac","channels":8,"channel_layout":"7.1"}
            ]});
            let ffprobe = audio_probe_stub(dir.path(), source.clone(), source);
            let ffmpeg = stub_bin(
                dir.path(),
                "ffmpeg",
                "#!/bin/sh\nfor last; do :; done\nprintf output > \"$last\"\n",
            );
            let config =
                FfmpegConfig::new(ffmpeg, ffprobe, "test".to_owned(), DEFAULT_PROCESS_TIMEOUT);
            let result = run_ffmpeg_transcode_audio(
                &config,
                &dir.path().join("input.mkv"),
                &dir.path().join("out.mkv"),
                &transcode_audio_request(dir.path(), &[1], "eac3"),
            )
            .await;
            assert!(
                result.is_ok(),
                "native supported {channels}/{layout}: {result:?}"
            );
        }
    }
}
