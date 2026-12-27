use serde_json::Value;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use super::{SourceTags, VideoTranscodeInput};
use voom_worker_protocol::{
    AudioStreamRef, ExtractAudioOutput, ExtractAudioRequest, TranscodeAudioOutput,
    TranscodeAudioRequest, TranscodeAudioSelection, TranscodeAudioSettings, TranscodeVideoProfile,
};

/// Writes a stub ffmpeg that records all its args one-per-line to args.txt in
/// the same directory, then writes "output" to the last arg (the output path).
pub(super) fn arg_capture_ffmpeg(dir: &Path) -> (PathBuf, PathBuf) {
    let args_path = dir.join("args.txt");
    let ffmpeg = stub_bin(
        dir,
        "ffmpeg",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
            args_path.display()
        ),
    );
    (ffmpeg, args_path)
}

pub(super) fn profile_x265_main10() -> TranscodeVideoProfile {
    TranscodeVideoProfile {
        name: "hevc-archive".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "libx265".to_owned(),
        crf: Some(18),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("slow".to_owned()),
        tune: None,
        codec_profile: Some("main10".to_owned()),
        codec_level: None,
        pixel_format: Some("yuv420p10le".to_owned()),
        max_width: None,
        max_height: None,
        copy_compatible: false,
        decode: voom_core::VideoDecodeMode::default(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    }
}

pub(super) fn profile_svtav1() -> TranscodeVideoProfile {
    TranscodeVideoProfile {
        name: "default-av1".to_owned(),
        target_codec: "av1".to_owned(),
        encoder: "libsvtav1".to_owned(),
        crf: Some(32),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("8".to_owned()),
        tune: None,
        codec_profile: None,
        codec_level: None,
        pixel_format: None,
        max_width: None,
        max_height: None,
        copy_compatible: false,
        decode: voom_core::VideoDecodeMode::default(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    }
}

pub(super) fn profile_libaom() -> TranscodeVideoProfile {
    TranscodeVideoProfile {
        name: "av1-archive".to_owned(),
        target_codec: "av1".to_owned(),
        encoder: "libaom-av1".to_owned(),
        crf: Some(20),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("4".to_owned()),
        tune: None,
        codec_profile: None,
        codec_level: None,
        pixel_format: None,
        max_width: None,
        max_height: None,
        copy_compatible: false,
        decode: voom_core::VideoDecodeMode::default(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    }
}

pub(super) fn profile_1080p() -> TranscodeVideoProfile {
    TranscodeVideoProfile {
        name: "hevc-1080p".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "libx265".to_owned(),
        crf: Some(23),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("medium".to_owned()),
        tune: None,
        codec_profile: None,
        codec_level: None,
        pixel_format: None,
        max_width: Some(1920),
        max_height: Some(1080),
        copy_compatible: true,
        decode: voom_core::VideoDecodeMode::default(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    }
}

pub(super) fn synthesize_audio_request(root: &Path) -> TranscodeAudioRequest {
    let mut request = transcode_audio_request(root, &[1], "aac");
    request.audio.add_track = true;
    request.audio.target_channels = Some(2);
    // The selection's snapshot id is the NEW derived companion track id, not
    // the source stream's id.
    request.selection.selected_streams[0].snapshot_stream_id = "synth-1".to_owned();
    request
}

/// ffprobe stub for synthesis: a 5.1 source (index 1) plus the stereo companion
/// (index 4) tagged with the new snapshot id, so the output probe resolves the
/// new downmixed stream.
pub(super) fn ffprobe_synthesize_stub(dir: &Path) -> PathBuf {
    let source = serde_json::json!({"format":{"format_name":"matroska"},"streams":[
        {"index":1,"codec_type":"audio","codec_name":"eac3","channels":6,
         "tags":{"language":"eng","title":"Main"},"disposition":{"default":1,"forced":0,"comment":0}},
        {"index":4,"codec_type":"audio","codec_name":"aac","channels":2,
         "tags":{"language":"jpn"},"disposition":{"default":0}},
        {"index":5,"codec_type":"subtitle","codec_name":"subrip"},
        {"index":6,"codec_type":"attachment","codec_name":"ttf"}
    ]});
    let mut output = source.clone();
    let streams = output["streams"].as_array_mut().unwrap();
    streams[2]["index"] = serde_json::json!(6);
    streams[3]["index"] = serde_json::json!(7);
    streams.insert(
        2,
        serde_json::json!({
            "index":5,"codec_type":"audio","codec_name":"aac","channels":2,
            "tags":{"language":"eng","snapshot_stream_id":"synth-1"},"disposition":{"default":0}
        }),
    );
    audio_probe_stub(dir, source, output)
}

pub(super) fn transcode_audio_request(
    root: &Path,
    selected: &[u32],
    target_codec: &str,
) -> TranscodeAudioRequest {
    TranscodeAudioRequest {
        tag: None,
        input: voom_worker_protocol::TranscodeAudioInput {
            path: root.join("input.mkv").to_string_lossy().into_owned(),
            expected: voom_worker_protocol::AudioExpectedFacts {
                size_bytes: 5,
                content_hash: "blake3:input".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
        },
        output: TranscodeAudioOutput {
            staging_root: root.to_string_lossy().into_owned(),
            path: root.join("out.mkv").to_string_lossy().into_owned(),
            container: "mkv".to_owned(),
            overwrite: false,
        },
        selection: TranscodeAudioSelection {
            selected_streams: selected
                .iter()
                .map(|index| AudioStreamRef {
                    snapshot_stream_id: format!("stream-{index}"),
                    provider_stream_index: *index,
                })
                .collect(),
        },
        audio: TranscodeAudioSettings {
            lossless: None,
            compatibility: None,
            target_codec: target_codec.to_owned(),
            profile: voom_worker_protocol::AUDIO_PROFILE_DEFAULT.to_owned(),
            add_track: false,
            target_channels: None,
        },
    }
}

pub(super) fn audio_probe_stub(dir: &Path, mut source: Value, mut output: Value) -> PathBuf {
    let mut records = Vec::new();
    for probe in [&mut source, &mut output] {
        let streams = probe["streams"].as_array_mut().unwrap();
        let mut packets = String::new();
        for stream in streams {
            if stream["codec_type"] != "audio" {
                continue;
            }
            stream["time_base"] = serde_json::json!("1/1000");
            writeln!(
                packets,
                "stream_index={}|pts=0|dts=0|duration=20|data_hash=SHA256:{}",
                stream["index"],
                "00".repeat(32)
            )
            .unwrap();
        }
        records.push(packets);
    }
    stub_bin(
        dir,
        "ffprobe",
        &format!(
            "#!/bin/sh\npackets=0\nfor arg; do last=$arg; [ \"$arg\" != -show_packets ] || packets=1; done\ncase \"$last\" in *input.mkv) if [ $packets = 1 ]; then cat <<'PACKETS'\n{}PACKETS\nelse cat <<'JSON'\n{}\nJSON\nfi ;; *) if [ $packets = 1 ]; then cat <<'PACKETS'\n{}PACKETS\nelse cat <<'JSON'\n{}\nJSON\nfi ;; esac\n",
            records[0], source, records[1], output
        ),
    )
}

pub(super) fn stub_bin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    voom_test_support::executable::write_executable(&path, body).unwrap();
    path
}

/// A `hevc_vaapi` profile: `qp` quality domain, no preset (spec §3), and a
/// hardware *surface* pixel format rather than a software one.
pub(super) fn profile_vaapi(
    decode: voom_core::VideoDecodeMode,
    pixel_format: Option<&str>,
    codec_profile: Option<&str>,
) -> TranscodeVideoProfile {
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
        codec_profile: codec_profile.map(str::to_owned),
        codec_level: None,
        pixel_format: pixel_format.map(str::to_owned),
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

pub(super) fn flac_source_json() -> Value {
    serde_json::json!({"index":1,"codec_type":"audio","codec_name":"flac",
        "sample_rate":"48000","sample_fmt":"s32","bits_per_raw_sample":"24",
        "channels":6,"channel_layout":"5.1","disposition":{"default":0,"forced":0,"comment":0}})
}

pub(super) fn extract_audio_request(root: &Path, selected: u32) -> ExtractAudioRequest {
    ExtractAudioRequest {
        tag: None,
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

pub(super) fn profile_nvenc(decode: voom_core::VideoDecodeMode) -> TranscodeVideoProfile {
    TranscodeVideoProfile {
        name: "hevc-nvenc".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "hevc_nvenc".to_owned(),
        crf: None,
        cq: Some(22),
        qp: None,
        bitrate_kbps: None,
        preset: Some("p5".to_owned()),
        tune: Some("hq".to_owned()),
        codec_profile: Some("main".to_owned()),
        codec_level: Some("5.1".to_owned()),
        pixel_format: Some("yuv420p".to_owned()),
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

pub(super) fn video_source(
    width: u32,
    height: u32,
    forced_subtitle_ordinals: &[usize],
) -> VideoTranscodeInput<'_> {
    VideoTranscodeInput {
        width,
        height,
        codec: "hevc",
        pixel_format: "yuv420p",
        forced_subtitle_ordinals,
        has_unnamed_subtitles: false,
        mp4_text_subtitles: &[],
        cover_art: &[],
        attachment_count: 0,
        statistics_tags: &[],
        unstated_colour: &[],
        unmarked_field_order: None,
        frame_rate: None,
        encoder_frame_rate: None,
        time_base: None,
        tags: &SourceTags::NONE,
    }
}
