use super::*;
use crate::ffmpeg::FfmpegError;
use crate::ffmpeg::audio_probe::audio_facts_from_probe;
use crate::ffmpeg::ffmpeg_test_support::{flac_source_json, transcode_audio_request};

#[test]
fn audio_encoder_maps_supported_codecs_and_rejects_others() {
    assert_eq!(audio_encoder("aac").unwrap(), "aac");
    assert_eq!(audio_encoder("opus").unwrap(), "libopus");
    assert_eq!(audio_encoder("eac3").unwrap(), "eac3");
    assert!(matches!(
        audio_encoder("mp3").unwrap_err(),
        FfmpegError::RequestRejected(_)
    ));
}

#[test]
fn pcm_target_precision_is_explicit_and_never_reduces_source() {
    let dir = tempfile::tempdir().unwrap();
    for (codec, target) in [("pcm_s16le", 16), ("pcm_s24le", 24)] {
        for source_bits in [16, 24] {
            let mut source = flac_source_json();
            source["bits_per_raw_sample"] = serde_json::json!(source_bits);
            let sources = audio_facts_from_probe(&serde_json::json!({"streams":[source]})).unwrap();
            let mut request = transcode_audio_request(dir.path(), &[1], codec);
            let result = resolve_lossless_audio(&sources[0], &request);
            if source_bits > target {
                assert!(
                    result.is_err(),
                    "PCM must reject irreversible precision reduction"
                );
            } else {
                assert_eq!(result.unwrap().bits_per_sample, target);
            }
            request.audio.lossless = Some(voom_worker_protocol::LosslessAudioSettings {
                bits_per_sample: Some(if target == 16 { 24 } else { 16 }),
            });
            assert!(resolve_lossless_audio(&sources[0], &request).is_err());
        }
    }
}

#[test]
fn encoded_audio_drops_the_source_statistics_tags() {
    let mut source = flac_source_json();
    source["tags"] = serde_json::json!({
        "BPS": "900000", "NUMBER_OF_BYTES-eng": "5", "BPSX": "1", "DURATION": "1", "title": "Main"
    });
    let sources = audio_facts_from_probe(&serde_json::json!({"streams":[source]})).unwrap();
    let mut command = Command::new("ffmpeg");

    append_audio_metadata(&mut command, 2, &sources[0]);

    let args = command
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    for tag in ["BPS=", "NUMBER_OF_BYTES-eng="] {
        assert!(
            args.windows(2).any(|pair| pair == ["-metadata:s:a:2", tag]),
            "{tag}: {args:?}"
        );
    }
    assert!(!args.iter().any(|arg| arg == "BPSX=" || arg == "DURATION="));
}
