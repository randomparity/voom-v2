use voom_worker_protocol::AudioStreamRef;

use super::*;

#[test]
fn audio_probe_collects_integer_sample_facts() {
    let json = serde_json::json!({"streams":[
        {"index":0,"codec_type":"audio","codec_name":"pcm_s24le", "sample_rate":"48000",
         "sample_fmt":"s32","bits_per_raw_sample":"24","bits_per_sample":24,
         "channels":2,"channel_layout":"stereo"}
    ]});
    let sources = audio_facts_from_probe(&json).unwrap();
    assert_eq!(sources[0].sample_rate, Some(48_000));
    assert_eq!(sources[0].sample_format.as_deref(), Some("s32"));
    assert_eq!(sources[0].bits_per_sample, Some(24));
    let selected = [AudioStreamRef {
        snapshot_stream_id: "source".to_owned(),
        provider_stream_index: 0,
    }];
    let outputs = selected_output_streams(
        &audio_stream_values(&json).collect::<Vec<_>>(),
        &selected,
        None,
    )
    .unwrap();
    assert_eq!(outputs[0].sample_rate, Some(48_000));
    assert_eq!(outputs[0].sample_format.as_deref(), Some("s32"));
    assert_eq!(outputs[0].bits_per_sample, Some(24));
    let mut legacy_unknown = json.clone();
    legacy_unknown["streams"][0]["channels"] = serde_json::json!(0);
    legacy_unknown["streams"][0]["channel_layout"] = serde_json::json!("unknown");
    let legacy = audio_facts_from_probe(&legacy_unknown).unwrap();
    assert_eq!(
        legacy[0].channels,
        Some(0),
        "sample collection preserves existing lossy channel facts"
    );
    assert_eq!(legacy[0].channel_layout.as_deref(), Some("unknown"));
    let mut malformed = json;
    malformed["streams"][0]["bits_per_sample"] = serde_json::json!(40);
    assert!(audio_facts_from_probe(&malformed).is_err());
    assert!(
        selected_output_streams(
            &audio_stream_values(&malformed).collect::<Vec<_>>(),
            &selected,
            None
        )
        .is_err()
    );
}
