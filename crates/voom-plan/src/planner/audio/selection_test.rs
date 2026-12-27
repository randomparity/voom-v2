use voom_policy::{MediaSnapshotInput, TargetKind, TargetRef, TrackFilter};

use voom_policy::ComparisonOp;

use super::{
    AudioBundleRole, AudioDispositionFact, AudioPlanShape, AudioPlanningBlock,
    SnapshotAudioStreamFact, evaluate_audio_filter, extract_output_name_suffixes, extraction_role,
    selected_audio_streams, stream_facts, synthesize_audio_companions, synthesize_audio_shape,
    transcode_audio_shape,
};
use crate::planner::audio::{AUDIO_TRANSCODE_CONTAINER, ExtractAudioOutputDescriptor};

fn surround_fact() -> SnapshotAudioStreamFact {
    SnapshotAudioStreamFact {
        codec: Some("eac3".to_owned()),
        channels: Some(6),
        channel_layout: Some("5.1".to_owned()),
        ..audio_fact(Some(false))
    }
}

#[test]
fn synthesize_audio_shape_plans_stereo_downmix_of_surround_source() {
    // The 5.1 + stereo companion case (#276): a 6-channel source downmixed to 2.
    let snapshot = snapshot_with_audio_facts(vec![surround_fact()]);
    assert_eq!(
        synthesize_audio_shape(&snapshot, "aac", 2, None),
        AudioPlanShape::Planned
    );
}

#[test]
fn synthesize_audio_shape_blocks_when_target_is_not_a_downmix() {
    let snapshot = snapshot_with_audio_facts(vec![surround_fact()]);
    // Equal channel count is not a downmix.
    assert_eq!(
        synthesize_audio_shape(&snapshot, "aac", 6, None),
        AudioPlanShape::Blocked(AudioPlanningBlock::SynthesisNotDownmix)
    );
    // An upmix (more channels than the source) is likewise rejected.
    assert_eq!(
        synthesize_audio_shape(&snapshot, "aac", 8, None),
        AudioPlanShape::Blocked(AudioPlanningBlock::SynthesisNotDownmix)
    );
}

#[test]
fn synthesize_audio_shape_is_a_no_op_when_filter_matches_nothing() {
    let snapshot = snapshot_with_audio_facts(vec![surround_fact()]);
    let filter = TrackFilter::Channels(voom_policy::compiled::ChannelsTrackFilter {
        op: ComparisonOp::Gte,
        value: 8,
    });
    assert_eq!(
        synthesize_audio_shape(&snapshot, "aac", 2, Some(&filter)),
        AudioPlanShape::NoOp
    );
}

fn track(index: u32, codec: &str, channels: u32, language: &str) -> SnapshotAudioStreamFact {
    SnapshotAudioStreamFact {
        snapshot_stream_id: format!("audio-{index}"),
        provider_stream_index: index,
        codec: Some(codec.to_owned()),
        channels: Some(channels),
        language: Some(language.to_owned()),
        title: None,
        ..audio_fact(Some(false))
    }
}

fn titled(track: SnapshotAudioStreamFact, title: &str) -> SnapshotAudioStreamFact {
    SnapshotAudioStreamFact {
        title: Some(title.to_owned()),
        ..track
    }
}

/// The sources that get a stereo AAC track. None means that the operation has no work.
fn sources_of_new_tracks(tracks: Vec<SnapshotAudioStreamFact>) -> Option<Vec<String>> {
    let snapshot = snapshot_with_audio_facts(tracks);
    match synthesize_audio_shape(&snapshot, "aac", 2, None) {
        AudioPlanShape::NoOp => None,
        AudioPlanShape::Planned => Some(
            synthesize_audio_companions(&snapshot, "aac", 2, None, "operation")
                .unwrap()
                .into_iter()
                .map(|companion| companion.source_snapshot_stream_id)
                .collect(),
        ),
        AudioPlanShape::Blocked(block) => unreachable!("blocked: {block:?}"),
    }
}

#[test]
fn a_track_that_exists_is_not_added_again() {
    let source = track(1, "eac3", 6, "eng");
    assert_eq!(
        sources_of_new_tracks(vec![source.clone()]),
        Some(vec!["audio-1".to_owned()])
    );
    assert_eq!(
        sources_of_new_tracks(vec![source, track(2, "aac", 2, "eng")]),
        None
    );
}

#[test]
fn only_a_track_with_the_wanted_codec_channels_language_and_role_counts() {
    let commentary = SnapshotAudioStreamFact {
        commentary: Some(true),
        disposition: AudioDispositionFact {
            default: Some(false),
            forced: Some(false),
            commentary: Some(true),
        },
        ..track(2, "aac", 2, "eng")
    };
    // Only the surround track is selected, so that the other track is not taken for a source.
    let surround = TrackFilter::Channels(voom_policy::compiled::ChannelsTrackFilter {
        op: ComparisonOp::Gt,
        value: 2,
    });
    for other in [
        track(2, "ac3", 2, "eng"),
        track(2, "aac", 1, "eng"),
        track(2, "aac", 2, "ger"),
        commentary,
    ] {
        let snapshot = snapshot_with_audio_facts(vec![track(1, "eac3", 6, "eng"), other.clone()]);
        assert_eq!(
            synthesize_audio_shape(&snapshot, "aac", 2, Some(&surround)),
            AudioPlanShape::Planned,
            "{other:?}"
        );
    }
}

#[test]
fn a_missing_language_is_the_same_as_an_undetermined_one() {
    let untagged = SnapshotAudioStreamFact {
        language: None,
        ..track(1, "eac3", 6, "und")
    };
    assert_eq!(
        sources_of_new_tracks(vec![untagged, track(2, "aac", 2, "und")]),
        None
    );
}

#[test]
fn one_existing_track_answers_for_one_source() {
    assert_eq!(
        sources_of_new_tracks(vec![
            track(1, "eac3", 6, "eng"),
            track(2, "dts", 6, "eng"),
            track(3, "aac", 2, "eng"),
        ]),
        Some(vec!["audio-2".to_owned()])
    );
}

#[test]
fn a_source_first_takes_the_track_with_its_own_title() {
    assert_eq!(
        sources_of_new_tracks(vec![
            titled(track(1, "eac3", 6, "eng"), "Cinema"),
            titled(track(2, "eac3", 6, "eng"), "Restored"),
            titled(track(3, "aac", 2, "eng"), "Restored"),
        ]),
        Some(vec!["audio-1".to_owned()])
    );
    // A title that was changed later does not matter.
    assert_eq!(
        sources_of_new_tracks(vec![
            titled(track(1, "eac3", 6, "eng"), "Cinema"),
            titled(track(2, "aac", 2, "eng"), "Stereo"),
        ]),
        None
    );
}

#[test]
fn a_selected_stereo_track_without_a_surround_source_still_blocks() {
    let snapshot =
        snapshot_with_audio_facts(vec![track(1, "eac3", 6, "eng"), track(2, "aac", 2, "ger")]);
    assert_eq!(
        synthesize_audio_shape(&snapshot, "aac", 2, None),
        AudioPlanShape::Blocked(AudioPlanningBlock::SynthesisNotDownmix)
    );
}

#[test]
fn synthesize_audio_shape_blocks_when_unknown_channels_leave_the_match_undecided() {
    let stream = SnapshotAudioStreamFact {
        channels: None,
        ..surround_fact()
    };
    let snapshot = snapshot_with_audio_facts(vec![stream]);
    let filter = TrackFilter::Channels(voom_policy::compiled::ChannelsTrackFilter {
        op: ComparisonOp::Gte,
        value: 6,
    });
    assert_eq!(
        synthesize_audio_shape(&snapshot, "aac", 2, Some(&filter)),
        AudioPlanShape::Blocked(AudioPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn synthesize_audio_shape_blocks_when_source_channels_unknown() {
    let stream = SnapshotAudioStreamFact {
        channels: None,
        ..surround_fact()
    };
    let snapshot = snapshot_with_audio_facts(vec![stream]);
    assert_eq!(
        synthesize_audio_shape(&snapshot, "aac", 2, None),
        AudioPlanShape::Blocked(AudioPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn stream_facts_parse_audio_streams_with_disposition_commentary() {
    let facts = stream_facts(&snapshot_with_streams(&serde_json::json!([
        {
            "id": "stream-1",
            "index": 1,
            "kind": "audio",
            "codec_name": "aac",
            "language": "eng",
            "title": "Commentary",
            "channels": 2,
            "disposition": {
                "default": true,
                "forced": false,
                "comment": true
            }
        }
    ])))
    .unwrap();

    assert_eq!(
        facts,
        vec![SnapshotAudioStreamFact {
            snapshot_stream_id: "stream-1".to_owned(),
            provider_stream_index: 1,
            codec: Some("aac".to_owned()),
            language: Some("eng".to_owned()),
            title: Some("Commentary".to_owned()),
            channels: Some(2),
            channel_layout: None,
            default: Some(true),
            disposition: AudioDispositionFact {
                default: Some(true),
                forced: Some(false),
                commentary: Some(true),
            },
            commentary: Some(true),
        }]
    );
}

#[test]
fn stream_facts_reject_duplicate_provider_indexes() {
    let snapshot = snapshot_with_audio_facts(vec![
        audio_fact(Some(false)),
        SnapshotAudioStreamFact {
            snapshot_stream_id: "stream-2".to_owned(),
            ..audio_fact(Some(false))
        },
    ]);

    assert_eq!(
        stream_facts(&snapshot),
        Err(AudioPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn extract_names_resolve_collision_created_by_first_suffix_pass() {
    let outputs = [
        output_descriptor("Audio/1", "extract_output_deadbeefdeadbeef"),
        output_descriptor("audio:1", "extract_output_cafebabecafebabe"),
        output_descriptor(
            "audio-1-deadbeefdeadbeef",
            "extract_output_0123456789abcdef",
        ),
    ];

    let names = extract_output_name_suffixes(&outputs, "opus").unwrap();

    assert_eq!(
        names,
        vec![
            "Audio-1-deadbeefdeadbeef.opus.ogg",
            "audio-1-cafebabecafebabe.opus.ogg",
            "audio-1-deadbeefdeadbeef-0123456789abcdef.opus.ogg",
        ]
    );
}

#[test]
fn commentary_filter_requires_known_commentary_fact() {
    let commentary_stream = audio_fact(Some(true));
    let unknown_stream = audio_fact(None);

    assert_eq!(
        evaluate_audio_filter(
            &TrackFilter::Commentary(voom_policy::compiled::CommentaryTrackFilter {}),
            &commentary_stream
        ),
        Ok(true)
    );
    assert_eq!(
        evaluate_audio_filter(
            &TrackFilter::Commentary(voom_policy::compiled::CommentaryTrackFilter {}),
            &unknown_stream
        ),
        Err(AudioPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn default_and_forced_filters_block_when_the_flag_is_missing_or_malformed() {
    let default = TrackFilter::Default(voom_policy::compiled::DefaultTrackFilter {});
    let forced = TrackFilter::Forced(voom_policy::compiled::ForcedTrackFilter {});
    let codec = TrackFilter::CodecIn(voom_policy::compiled::CodecInTrackFilter {
        values: vec!["aac".to_owned()],
    });
    for disposition in [
        serde_json::json!(null),
        serde_json::json!({}),
        serde_json::json!({"default": 1, "forced": "yes"}),
    ] {
        let mut snapshot = snapshot_with_audio_facts(vec![audio_fact(Some(false))]);
        snapshot.stream_summary["streams"][1]["disposition"] = disposition;
        for filter in [&default, &forced] {
            let negated = TrackFilter::Not(voom_policy::compiled::NotTrackFilter {
                inner: Box::new(filter.clone()),
            });
            for filter in [filter, &negated] {
                assert_eq!(
                    selected_audio_streams(&snapshot, Some(filter)),
                    Err(AudioPlanningBlock::InsufficientSnapshotFacts)
                );
            }
        }
        for unrelated in [None, Some(&codec)] {
            assert_eq!(
                selected_audio_streams(&snapshot, unrelated).unwrap().len(),
                1
            );
        }
    }

    let mut stream = audio_fact(Some(false));
    stream.default = Some(true);
    assert_eq!(evaluate_audio_filter(&default, &stream), Ok(true));
    assert_eq!(evaluate_audio_filter(&forced, &stream), Ok(false));
}

#[test]
fn extraction_role_maps_known_commentary_and_blocks_unknown_commentary() {
    let commentary_stream = audio_fact(Some(true));
    let unknown_stream = audio_fact(None);

    assert_eq!(
        extraction_role(&commentary_stream),
        Ok(AudioBundleRole::CommentaryAudio)
    );
    assert_eq!(
        extraction_role(&unknown_stream),
        Err(AudioPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn transcode_audio_shape_plans_streams_missing_descriptive_facts() {
    // No per-stream descriptive fact is a transcode build input (ADR-0011);
    // a stream with a known codec plans regardless of title/commentary/
    // language/channels presence.
    let stream = SnapshotAudioStreamFact {
        title: None,
        language: None,
        channels: None,
        disposition: AudioDispositionFact {
            default: Some(false),
            forced: Some(false),
            commentary: None,
        },
        commentary: None,
        ..audio_fact(Some(false))
    };
    let snapshot = snapshot_with_audio_facts(vec![stream]);

    assert_eq!(
        transcode_audio_shape(&snapshot, "opus", AUDIO_TRANSCODE_CONTAINER, None),
        AudioPlanShape::Planned
    );
}

#[test]
fn transcode_audio_shape_blocks_stream_without_codec() {
    // Codec is the real plannability floor: without it the shape cannot decide
    // no-op vs transcode, so it blocks.
    let mut stream = audio_fact(Some(false));
    stream.codec = None;
    let snapshot = snapshot_with_audio_facts(vec![stream]);

    assert_eq!(
        transcode_audio_shape(&snapshot, "opus", AUDIO_TRANSCODE_CONTAINER, None),
        AudioPlanShape::Blocked(AudioPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn audio_and_filter_false_branch_beats_later_missing_fact() {
    let mut stream = audio_fact(None);
    stream.language = Some("jpn".to_owned());
    let filter = TrackFilter::And(voom_policy::compiled::AndTrackFilter {
        filters: vec![
            TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["eng".to_owned()],
            }),
            TrackFilter::Commentary(voom_policy::compiled::CommentaryTrackFilter {}),
        ],
    });

    assert_eq!(evaluate_audio_filter(&filter, &stream), Ok(false));
}

#[test]
fn audio_or_filter_does_not_mask_unsupported_selector() {
    let filter = TrackFilter::Or(voom_policy::compiled::OrTrackFilter {
        filters: vec![
            TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["eng".to_owned()],
            }),
            TrackFilter::Font(voom_policy::compiled::FontTrackFilter {}),
        ],
    });

    assert_eq!(
        evaluate_audio_filter(&filter, &audio_fact(Some(false))),
        Err(AudioPlanningBlock::UnsupportedSelector)
    );
}

#[test]
fn audio_language_filter_untagged_matches_as_und() {
    // A missing language tag is treated as `und`, never a planning block
    // (issue #272): it is excluded by a non-`und` value set and kept by `und`.
    let untagged = SnapshotAudioStreamFact {
        language: None,
        ..audio_fact(Some(false))
    };

    assert_eq!(
        evaluate_audio_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["eng".to_owned()],
            }),
            &untagged,
        ),
        Ok(false)
    );
    assert_eq!(
        evaluate_audio_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["und".to_owned()],
            }),
            &untagged,
        ),
        Ok(true)
    );
}

#[test]
fn audio_language_filter_explicit_und_matches_like_untagged() {
    let explicit_und = SnapshotAudioStreamFact {
        language: Some("und".to_owned()),
        ..audio_fact(Some(false))
    };

    assert_eq!(
        evaluate_audio_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["und".to_owned()],
            }),
            &explicit_und,
        ),
        Ok(true)
    );
    assert_eq!(
        evaluate_audio_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["eng".to_owned()],
            }),
            &explicit_und,
        ),
        Ok(false)
    );
}

#[test]
fn eac3_transcode_blocks_unsupported_layouts() {
    for (channels, layout) in [
        (8, "7.1"),
        (7, "6.1"),
        (6, "6.0"),
        (2, "mono"),
        (0, "stereo"),
        (6, "unknown"),
    ] {
        let mut snapshot = snapshot_with_audio_facts(vec![audio_fact(Some(false))]);
        snapshot.stream_summary["streams"][1]["channels"] = serde_json::json!(channels);
        snapshot.stream_summary["streams"][1]["channel_layout"] = serde_json::json!(layout);
        assert_eq!(
            transcode_audio_shape(&snapshot, "eac3", AUDIO_TRANSCODE_CONTAINER, None),
            AudioPlanShape::Blocked(AudioPlanningBlock::UnsupportedMediaShape),
            "an EAC3 encode cannot preserve {channels}/{layout}"
        );
    }
}

#[test]
fn eac3_transcode_accepts_supported_layouts() {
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
            let mut snapshot = snapshot_with_audio_facts(vec![audio_fact(Some(false))]);
            snapshot.stream_summary["streams"][1]["channels"] = serde_json::json!(channels);
            snapshot.stream_summary["streams"][1]["channel_layout"] = serde_json::json!(layout);
            assert_eq!(
                transcode_audio_shape(&snapshot, "eac3", AUDIO_TRANSCODE_CONTAINER, None),
                AudioPlanShape::Planned,
                "the native EAC3 encoder accepts {channels}/{layout}"
            );
        }
    }
}

#[test]
fn eac3_transcode_requires_layout_facts_only_when_encoding() {
    for (channels, layout) in [
        (serde_json::Value::Null, serde_json::json!("stereo")),
        (serde_json::json!(u64::MAX), serde_json::json!("stereo")),
        (serde_json::json!(3), serde_json::Value::Null),
        (serde_json::json!(6), serde_json::Value::Null),
    ] {
        let mut snapshot = snapshot_with_audio_facts(vec![audio_fact(Some(false))]);
        snapshot.stream_summary["streams"][1]["channels"] = channels;
        snapshot.stream_summary["streams"][1]["channel_layout"] = layout;
        assert_eq!(
            transcode_audio_shape(&snapshot, "eac3", AUDIO_TRANSCODE_CONTAINER, None),
            AudioPlanShape::Blocked(AudioPlanningBlock::InsufficientSnapshotFacts)
        );
        assert_eq!(
            transcode_audio_shape(&snapshot, "opus", AUDIO_TRANSCODE_CONTAINER, None),
            AudioPlanShape::Planned,
            "other codecs retain their existing planning floor"
        );
        snapshot.stream_summary["streams"][1]["codec_name"] = serde_json::json!("eac3");
        assert_eq!(
            transcode_audio_shape(&snapshot, "eac3", AUDIO_TRANSCODE_CONTAINER, None),
            AudioPlanShape::NoOp,
            "a true no-op does not invoke the encoder"
        );
    }
}

#[test]
fn eac3_transcode_takes_one_and_two_channels_without_a_layout() {
    for channels in [1, 2] {
        let mut snapshot = snapshot_with_audio_facts(vec![audio_fact(Some(false))]);
        snapshot.stream_summary["streams"][1]["channels"] = serde_json::json!(channels);
        snapshot.stream_summary["streams"][1]["channel_layout"] = serde_json::Value::Null;
        assert_eq!(
            transcode_audio_shape(&snapshot, "eac3", AUDIO_TRANSCODE_CONTAINER, None),
            AudioPlanShape::Planned,
            "{channels}"
        );
    }
}

#[test]
fn eac3_admission_preserves_selection_and_noops() {
    let mut snapshot = snapshot_with_audio_facts(vec![
        audio_fact(Some(false)),
        SnapshotAudioStreamFact {
            snapshot_stream_id: "foreign-surround".to_owned(),
            provider_stream_index: 2,
            language: Some("jpn".to_owned()),
            channels: Some(8),
            ..audio_fact(Some(false))
        },
    ]);
    snapshot.stream_summary["streams"][1]["channel_layout"] = serde_json::json!("stereo");
    snapshot.stream_summary["streams"][2]["channel_layout"] = serde_json::json!("7.1");
    let filter = TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
        values: vec!["eng".to_owned()],
    });
    assert_eq!(
        transcode_audio_shape(&snapshot, "eac3", "mkv", Some(&filter)),
        AudioPlanShape::Planned
    );
    assert_eq!(
        transcode_audio_shape(&snapshot, "eac3", "mkv", None),
        AudioPlanShape::Blocked(AudioPlanningBlock::UnsupportedMediaShape)
    );
    snapshot.stream_summary["streams"][1]["codec_name"] = serde_json::json!("eac3");
    assert_eq!(
        transcode_audio_shape(&snapshot, "eac3", "mkv", Some(&filter)),
        AudioPlanShape::NoOp
    );
    snapshot.stream_summary["streams"][1]["channels"] = serde_json::json!(8);
    snapshot.stream_summary["streams"][1]["channel_layout"] = serde_json::json!("7.1");
    snapshot.container = Some("mp4".to_owned());
    assert_eq!(
        transcode_audio_shape(&snapshot, "eac3", "mkv", Some(&filter)),
        AudioPlanShape::Blocked(AudioPlanningBlock::UnsupportedMediaShape)
    );
    snapshot.stream_summary["video_stream_count"] = serde_json::json!(0);
    assert_eq!(
        transcode_audio_shape(&snapshot, "eac3", "mkv", None),
        AudioPlanShape::Blocked(AudioPlanningBlock::NoVideo)
    );
}

#[test]
fn eac3_plan_diagnostic_explains_preservation() {
    let filter = TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
        values: vec!["eng".to_owned(), "und".to_owned()],
    });
    for language in ["eng", "und"] {
        let snapshot = snapshot_with_audio_facts(vec![SnapshotAudioStreamFact {
            codec: Some("truehd".to_owned()),
            language: Some(language.to_owned()),
            channels: Some(8),
            channel_layout: Some("7.1".to_owned()),
            ..audio_fact(Some(false))
        }]);
        let plan =
            crate::planner::audio::plan_transcode("audio", &snapshot, "eac3", "mkv", Some(&filter));
        assert_eq!(plan.status, crate::NodeStatus::Blocked);
        assert!(plan.capability.is_none());
        assert!(plan.status_reason.contains("preserve"));
        assert!(plan.status_reason.contains("synthesize audio"));
        assert_eq!(
            plan.diagnostics[0].code,
            crate::PlanningDiagnosticCode::UnsupportedMediaShape
        );
        assert!(plan.operation_payload.get("target_channels").is_none());
    }
}

fn audio_fact(commentary: Option<bool>) -> SnapshotAudioStreamFact {
    SnapshotAudioStreamFact {
        snapshot_stream_id: "stream-1".to_owned(),
        provider_stream_index: 1,
        codec: Some("aac".to_owned()),
        language: Some("eng".to_owned()),
        title: Some("Main".to_owned()),
        channels: Some(2),
        channel_layout: Some("stereo".to_owned()),
        default: Some(false),
        disposition: AudioDispositionFact {
            default: Some(false),
            forced: Some(false),
            commentary,
        },
        commentary,
    }
}

fn output_descriptor(
    source_snapshot_stream_id: &str,
    output_id: &str,
) -> ExtractAudioOutputDescriptor {
    ExtractAudioOutputDescriptor {
        output_id: output_id.to_owned(),
        source_snapshot_stream_id: source_snapshot_stream_id.to_owned(),
        source_provider_stream_index: 1,
        name_suffix: String::new(),
        bundle_role: AudioBundleRole::ExternalAudio,
    }
}

fn snapshot_with_audio_facts(streams: Vec<SnapshotAudioStreamFact>) -> MediaSnapshotInput {
    let json_streams = streams
        .into_iter()
        .map(|stream| {
            serde_json::json!({
                "id": stream.snapshot_stream_id,
                "index": stream.provider_stream_index,
                "kind": "audio",
                "codec_name": stream.codec,
                "language": stream.language,
                "title": stream.title,
                "channels": stream.channels,
                "channel_layout": stream.channel_layout,
                "disposition": {
                    "default": stream.disposition.default,
                    "forced": stream.disposition.forced,
                    "commentary": stream.disposition.commentary
                }
            })
        })
        .collect::<Vec<_>>();
    let mut all_streams = vec![serde_json::json!({
        "id": "video-1",
        "index": 0,
        "kind": "video",
        "codec_name": "h264"
    })];
    all_streams.extend(json_streams);
    let mut snapshot = snapshot_with_streams(&serde_json::Value::Array(all_streams));
    snapshot.stream_summary["video_stream_count"] = serde_json::json!(1);
    snapshot
}

fn snapshot_with_streams(streams: &serde_json::Value) -> MediaSnapshotInput {
    MediaSnapshotInput {
        ordinal: 0,
        target: TargetRef::Synthetic {
            key: "variant-1".to_owned(),
            kind: TargetKind::MediaVariant,
        },
        container: Some("mkv".to_owned()),
        stream_summary: serde_json::json!({ "streams": streams }),
        video_codec: None,
        width: None,
        height: None,
        hdr: None,
        bitrate: None,
        duration_millis: None,
        audio_languages: Vec::new(),
        subtitle_languages: Vec::new(),
        health_flags: Vec::new(),
        existing_media_snapshot_id: None,
    }
}

#[test]
fn a_titled_commentary_track_is_commentary_but_keeps_its_recorded_flag() {
    let facts = stream_facts(&snapshot_with_streams(&serde_json::json!([{
        "id": "stream-1", "index": 1, "kind": "audio", "title": "Cast commentary",
        "disposition": {"commentary": false}
    }])))
    .unwrap();

    assert_eq!(
        extraction_role(&facts[0]),
        Ok(AudioBundleRole::CommentaryAudio)
    );
    assert_eq!(facts[0].disposition.commentary, Some(false));
}
