use crate::DEFAULT_PROCESS_TIMEOUT;
use crate::ffmpeg::{FfmpegConfig, InputProbe, VaapiDeviceBinding};
use std::path::{Path, PathBuf};
use voom_worker_protocol::{
    AUDIO_PROFILE_DEFAULT, AudioExpectedFacts, AudioStreamRef, TranscodeAudioInput,
    TranscodeAudioOutput, TranscodeAudioRequest, TranscodeAudioSelection, TranscodeAudioSettings,
    TranscodeVideoExpectedFacts, TranscodeVideoInput, TranscodeVideoOutput, TranscodeVideoProfile,
    TranscodeVideoRequest,
};

/// A Matroska file whose Segment declares 200 bytes and holds 5.
pub(super) const CUT_MATROSKA: [u8; 17] = [
    0x1a, 0x45, 0xdf, 0xa3, 0x81, 0, // EBML header
    0x18, 0x53, 0x80, 0x67, 0x40, 200, // Segment
    0, 0, 0, 0, 0,
];

pub(super) fn vaapi_binding(root: &Path, decoders: Vec<String>) -> VaapiDeviceBinding {
    VaapiDeviceBinding {
        render_node: root.join("renderD129"),
        descriptor: voom_worker_protocol::VaapiVideoAcceleratorDescriptor {
            pci_address: "0000:f4:00.0".to_owned(),
            device_name: "radeonsi".to_owned(),
            driver_version: "Mesa Gallium 26.1.5 (radeonsi, strix_halo)".to_owned(),
            encoders: vec!["hevc_vaapi".to_owned()],
            decoders,
            max_sessions: 1,
            encode_pixel_formats: vec!["nv12".to_owned()],
        },
    }
}

pub(super) async fn request(root: &Path, input: &Path) -> TranscodeVideoRequest {
    let stage = root.join("stage");
    tokio::fs::create_dir(&stage).await.unwrap();
    let expected = if tokio::fs::try_exists(input).await.unwrap() {
        let observed = crate::observe_file_facts(input).await.unwrap();
        TranscodeVideoExpectedFacts {
            size_bytes: observed.size_bytes,
            content_hash: observed.content_hash,
            modified_at: observed.modified_at,
            local_file_key: None,
        }
    } else {
        TranscodeVideoExpectedFacts {
            size_bytes: 1,
            content_hash: "blake3:missing".to_owned(),
            modified_at: None,
            local_file_key: None,
        }
    };
    TranscodeVideoRequest {
        tag: None,
        input: TranscodeVideoInput {
            path: input.to_string_lossy().into_owned(),
            expected,
            video_codec: None,
            video_pixel_format: None,
        },
        output: TranscodeVideoOutput {
            staging_root: stage.to_string_lossy().into_owned(),
            path: stage.join("input.hevc.mkv").to_string_lossy().into_owned(),
            container: "mkv".to_owned(),
            video_codec: "hevc".to_owned(),
            overwrite: false,
        },
        profile: TranscodeVideoProfile::default_hevc(),
        hardware_assignment: None,
        copy_video: false,
        keep_every_frame: false,
    }
}

pub(super) fn config(root: &Path) -> FfmpegConfig {
    let ffmpeg = stub_bin(
        root,
        "ffmpeg",
        "#!/bin/sh\nlast=\"\"\nfor arg in \"$@\"; do last=\"$arg\"; done\nprintf output > \"$last\"\n",
    );
    // ffprobe returns the same JSON for both probe_input and probe_output calls.
    // Includes width/height/pix_fmt so both probes succeed.
    let ffprobe = stub_bin(
        root,
        "ffprobe",
        "#!/bin/sh\ncat <<'JSON'\n{\"format\":{\"format_name\":\"matroska\"},\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"hevc\",\"width\":1920,\"height\":1080,\"pix_fmt\":\"yuv420p\"}]}\nJSON\n",
    );
    FfmpegConfig::new(
        ffmpeg,
        ffprobe,
        "ffmpeg version test".to_owned(),
        DEFAULT_PROCESS_TIMEOUT,
    )
}

pub(super) fn transcode_audio_request(
    root: &Path,
    input: &Path,
    expected: AudioExpectedFacts,
    target_codec: &str,
) -> TranscodeAudioRequest {
    let stage = root.join("audio-stage");
    std::fs::create_dir_all(&stage).unwrap();
    TranscodeAudioRequest {
        tag: None,
        input: TranscodeAudioInput {
            path: input.to_string_lossy().into_owned(),
            expected,
        },
        output: TranscodeAudioOutput {
            staging_root: stage.to_string_lossy().into_owned(),
            path: stage.join("input.audio.mkv").to_string_lossy().into_owned(),
            container: "mkv".to_owned(),
            overwrite: false,
        },
        selection: TranscodeAudioSelection {
            selected_streams: vec![AudioStreamRef {
                snapshot_stream_id: "stream-1".to_owned(),
                provider_stream_index: 1,
            }],
        },
        audio: TranscodeAudioSettings {
            lossless: None,
            compatibility: None,
            target_codec: target_codec.to_owned(),
            profile: AUDIO_PROFILE_DEFAULT.to_owned(),
            add_track: false,
            target_channels: None,
        },
    }
}

pub(super) fn stub_bin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    voom_test_support::executable::write_executable(&path, body).unwrap();
    path
}

pub(super) fn input_probe_with_codec(codec: &str) -> InputProbe {
    InputProbe {
        video_stream_index: 0,
        duration_ms: Some(1000),
        width: 1920,
        height: 1080,
        codec: codec.to_owned(),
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
    }
}
