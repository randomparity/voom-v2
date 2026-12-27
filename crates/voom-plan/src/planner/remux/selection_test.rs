use serde_json::json;
use voom_policy::{
    ComparisonOp, MediaSnapshotInput, TargetKind, TargetRef, TrackFilter, TrackTarget,
};

use super::{RemuxPlanningBlock, SnapshotFact, SnapshotStreamFact, evaluate_filter, stream_facts};

#[test]
fn remux_stream_facts_parse_normalized_streams() {
    let streams = json!([
        {
            "id": "stream-0",
            "index": 0,
            "kind": "video",
            "codec_name": "h264",
            "disposition": {
                "default": true
            }
        },
        {
            "id": "stream-1",
            "index": 1,
            "kind": "audio",
            "codec_name": "aac",
            "language": "eng",
            "channels": 6,
            "title": "Main",
            "disposition": {
                "forced": true
            }
        }
    ]);
    let snapshot = snapshot_with_streams(&streams);

    let facts = stream_facts(&snapshot).unwrap();

    assert_eq!(
        facts,
        vec![
            SnapshotStreamFact {
                snapshot_stream_id: "stream-0".to_owned(),
                provider_stream_index: 0,
                kind: TrackTarget::Video,
                codec_name: Some("h264".to_owned()),
                language: SnapshotFact::Missing,
                channels: None,
                title: None,
                mime_type: None,
                filename: None,
                attached_picture: false,
                commentary: SnapshotFact::Missing,
                is_default: SnapshotFact::Value(true),
                is_forced: SnapshotFact::Missing,
            },
            SnapshotStreamFact {
                snapshot_stream_id: "stream-1".to_owned(),
                provider_stream_index: 1,
                kind: TrackTarget::Audio,
                codec_name: Some("aac".to_owned()),
                language: SnapshotFact::Value("eng".to_owned()),
                channels: Some(6),
                title: Some("Main".to_owned()),
                mime_type: None,
                filename: None,
                attached_picture: false,
                commentary: SnapshotFact::Missing,
                is_default: SnapshotFact::Missing,
                is_forced: SnapshotFact::Value(true),
            },
        ]
    );
}

/// #820 / ADR 0125: ffprobe reports cover art as a `video` stream, but mkvmerge
/// carries it as an attachment. Classifying it as video put it in default and
/// forced flag lists the worker must refuse.
#[test]
fn remux_stream_facts_classify_attached_pictures_as_attachments() {
    let streams = json!([
        {"id": "main", "index": 0, "kind": "video", "codec_name": "hevc",
         "disposition": {"default": true}},
        {"id": "mp4-cover", "index": 1, "kind": "video", "codec_name": "mjpeg",
         "disposition": {"default": false, "attached_pic": true}},
        {"id": "mkv-cover", "index": 2, "kind": "video", "codec_name": "mjpeg",
         "filename": "cover.jpg", "mime_type": "image/jpeg",
         "disposition": {"default": false}},
        {"id": "stray-filename-tag", "index": 3, "kind": "video", "codec_name": "h264",
         "filename": "feature.mkv"},
        {"id": "non-image-tags", "index": 4, "kind": "video", "codec_name": "mjpeg",
         "filename": "feature.mkv", "mime_type": "video/x-matroska"},
        {"id": "author-tagged-video", "index": 5, "kind": "video", "codec_name": "h264",
         "filename": "poster.png", "mime_type": "image/png"}
    ]);

    let facts = stream_facts(&snapshot_with_streams(&streams)).unwrap();
    let kinds = facts
        .iter()
        .map(|stream| (stream.snapshot_stream_id.as_str(), stream.kind))
        .collect::<Vec<_>>();

    assert_eq!(
        kinds,
        [
            ("main", TrackTarget::Video),
            ("mp4-cover", TrackTarget::Attachment),
            ("mkv-cover", TrackTarget::Attachment),
            ("stray-filename-tag", TrackTarget::Video),
            ("non-image-tags", TrackTarget::Video),
            ("author-tagged-video", TrackTarget::Video),
        ]
    );
    assert!(facts[1].attached_picture);
    assert!(!facts[2].attached_picture);
}

/// Issue #1371: the chapter titles of an MP4 file are a data stream.
#[test]
fn remux_stream_facts_leave_data_streams_out() {
    let kinds = |last: &str| {
        let streams = json!([
            {"id": "main", "index": 0, "kind": "video"},
            {"id": "timecode", "index": 1, "kind": "data", "codec_name": null},
            {"id": "sound", "index": 2, "kind": "audio"},
            {"id": "last", "index": 3, "kind": last}
        ]);
        stream_facts(&snapshot_with_streams(&streams)).map(|facts| {
            facts
                .iter()
                .map(|fact| (fact.snapshot_stream_id.clone(), fact.provider_stream_index))
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(
        kinds("data"),
        Ok(vec![("main".to_owned(), 0), ("sound".to_owned(), 2)])
    );
    assert_eq!(
        kinds("unknown"),
        Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn remux_stream_facts_block_on_malformed_attached_pic() {
    let streams = json!([
        {"id": "cover", "index": 0, "kind": "video", "disposition": {"attached_pic": 1}}
    ]);

    assert_eq!(
        stream_facts(&snapshot_with_streams(&streams)),
        Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
    );
}

/// An MP4 cover has no MIME fact; it is an image, never a font, so a font
/// filter must decide rather than block the file.
#[test]
fn remux_font_filter_is_false_for_attached_picture_without_mime_type() {
    let mut stream = attachment_stream(None);
    stream.filename = None;
    stream.attached_picture = true;

    let font = TrackFilter::Font(voom_policy::compiled::FontTrackFilter {});

    assert_eq!(evaluate_filter(&font, &stream), Ok(false));
    assert_eq!(
        evaluate_filter(
            &TrackFilter::Not(voom_policy::compiled::NotTrackFilter {
                inner: Box::new(font)
            }),
            &stream
        ),
        Ok(true)
    );
}

#[test]
fn remux_stream_facts_missing_stream_id_blocks_planning() {
    let streams = json!([
        {
            "index": 0,
            "kind": "audio"
        }
    ]);
    let snapshot = snapshot_with_streams(&streams);

    let err = stream_facts(&snapshot).unwrap_err();

    assert_eq!(err, RemuxPlanningBlock::InsufficientSnapshotFacts);
}

#[test]
fn remux_stream_facts_reject_duplicate_provider_indexes() {
    let streams = json!([
        {"id": "stream-1", "index": 1, "kind": "audio"},
        {"id": "stream-2", "index": 1, "kind": "subtitle"}
    ]);

    assert_eq!(
        stream_facts(&snapshot_with_streams(&streams)),
        Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn remux_language_filter_untagged_matches_as_und() {
    // A missing language tag is treated as `und` (ISO 639-2 undetermined) rather
    // than blocking planning (ADR 0021, issue #272): excluded by a non-`und` value
    // set, kept by `und`.
    let untagged = audio_stream(None);

    assert_eq!(
        evaluate_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["eng".to_owned()],
            }),
            &untagged,
        ),
        Ok(false)
    );
    assert_eq!(
        evaluate_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["und".to_owned()],
            }),
            &untagged,
        ),
        Ok(true)
    );
}

#[test]
fn remux_language_filter_explicit_und_matches_like_untagged() {
    let explicit_und = audio_stream(Some("und"));

    assert_eq!(
        evaluate_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["und".to_owned()],
            }),
            &explicit_und,
        ),
        Ok(true)
    );
    assert_eq!(
        evaluate_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["eng".to_owned()],
            }),
            &explicit_und,
        ),
        Ok(false)
    );
}

#[test]
fn remux_language_filter_blocks_on_non_string_value() {
    let streams = json!([{
        "id": "malformed",
        "index": 1,
        "kind": "audio",
        "language": 7
    }]);
    let facts = stream_facts(&snapshot_with_streams(&streams)).unwrap();

    assert_eq!(
        evaluate_filter(
            &TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
                values: vec!["und".to_owned()],
            }),
            &facts[0],
        ),
        Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn remux_default_and_forced_filters_require_boolean_facts_under_negation() {
    let streams = json!([
        {
            "id": "missing",
            "index": 1,
            "kind": "audio",
            "disposition": {}
        },
        {
            "id": "malformed",
            "index": 2,
            "kind": "audio",
            "disposition": {"default": 0, "forced": "false"}
        }
    ]);
    let facts = stream_facts(&snapshot_with_streams(&streams)).unwrap();

    for fact in &facts {
        for filter in [
            TrackFilter::Default(voom_policy::compiled::DefaultTrackFilter {}),
            TrackFilter::Forced(voom_policy::compiled::ForcedTrackFilter {}),
        ] {
            assert_eq!(
                evaluate_filter(&filter, fact),
                Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
            );
            assert_eq!(
                evaluate_filter(
                    &TrackFilter::Not(voom_policy::compiled::NotTrackFilter {
                        inner: Box::new(filter),
                    }),
                    fact,
                ),
                Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
            );
        }
    }
}

#[test]
fn remux_or_returns_true_before_later_insufficient_child() {
    // A title-less stream makes `title contains` insufficient; `Or` must return
    // true from the matching codec child without surfacing the later block.
    let stream = audio_stream(None);

    let matched = evaluate_filter(
        &TrackFilter::Or(voom_policy::compiled::OrTrackFilter {
            filters: vec![
                TrackFilter::CodecIn(voom_policy::compiled::CodecInTrackFilter {
                    values: vec!["aac".to_owned()],
                }),
                TrackFilter::TitleContains(voom_policy::compiled::TitleContainsTrackFilter {
                    value: "main".to_owned(),
                }),
            ],
        }),
        &stream,
    )
    .unwrap();

    assert!(matched);
}

#[test]
fn remux_and_evaluates_later_missing_facts_after_false_child() {
    // A title-less stream makes `title contains` insufficient; `And` must surface
    // that block even though an earlier child already evaluated false.
    let stream = audio_stream(None);

    let err = evaluate_filter(
        &TrackFilter::And(voom_policy::compiled::AndTrackFilter {
            filters: vec![
                TrackFilter::CodecIn(voom_policy::compiled::CodecInTrackFilter {
                    values: vec!["flac".to_owned()],
                }),
                TrackFilter::TitleContains(voom_policy::compiled::TitleContainsTrackFilter {
                    value: "main".to_owned(),
                }),
            ],
        }),
        &stream,
    )
    .unwrap_err();

    assert_eq!(err, RemuxPlanningBlock::InsufficientSnapshotFacts);
}

#[test]
fn remux_title_contains_is_case_sensitive() {
    let stream = SnapshotStreamFact {
        snapshot_stream_id: "stream-0".to_owned(),
        provider_stream_index: 0,
        kind: TrackTarget::Audio,
        codec_name: Some("aac".to_owned()),
        language: SnapshotFact::Value("eng".to_owned()),
        channels: Some(2),
        title: Some("Main Audio".to_owned()),
        mime_type: None,
        filename: None,
        attached_picture: false,
        commentary: SnapshotFact::Missing,
        is_default: SnapshotFact::Value(false),
        is_forced: SnapshotFact::Value(false),
    };

    let matched = evaluate_filter(
        &TrackFilter::TitleContains(voom_policy::compiled::TitleContainsTrackFilter {
            value: "main".to_owned(),
        }),
        &stream,
    )
    .unwrap();

    assert!(!matched);
}

#[test]
fn remux_channels_filter_uses_comparison_op() {
    let stream = SnapshotStreamFact {
        snapshot_stream_id: "stream-0".to_owned(),
        provider_stream_index: 0,
        kind: TrackTarget::Audio,
        codec_name: Some("aac".to_owned()),
        language: SnapshotFact::Value("eng".to_owned()),
        channels: Some(6),
        title: None,
        mime_type: None,
        filename: None,
        attached_picture: false,
        commentary: SnapshotFact::Missing,
        is_default: SnapshotFact::Value(false),
        is_forced: SnapshotFact::Value(false),
    };

    let matched = evaluate_filter(
        &TrackFilter::Channels(voom_policy::compiled::ChannelsTrackFilter {
            op: ComparisonOp::Gte,
            value: 6,
        }),
        &stream,
    )
    .unwrap();

    assert!(matched);
}

#[test]
fn remux_font_filter_is_false_for_non_font_attachment() {
    let stream = SnapshotStreamFact {
        snapshot_stream_id: "stream-0".to_owned(),
        provider_stream_index: 0,
        kind: TrackTarget::Attachment,
        codec_name: None,
        language: SnapshotFact::Missing,
        channels: None,
        title: None,
        mime_type: Some("image/jpeg".to_owned()),
        filename: Some("cover.jpg".to_owned()),
        attached_picture: false,
        commentary: SnapshotFact::Missing,
        is_default: SnapshotFact::Value(false),
        is_forced: SnapshotFact::Value(false),
    };

    let matched = evaluate_filter(
        &TrackFilter::Font(voom_policy::compiled::FontTrackFilter {}),
        &stream,
    )
    .unwrap();

    assert!(!matched);
}

#[test]
fn remux_font_filter_accepts_only_published_matroska_font_media_types() {
    let media_types = [
        "font/sfnt",
        "font/ttf",
        "font/otf",
        "font/collection",
        "font/woff",
        "font/woff2",
        "application/x-truetype-font",
        "application/x-font-ttf",
        "application/vnd.ms-opentype",
        "application/font-sfnt",
        "application/font-woff",
    ];

    for media_type in media_types {
        let stream = attachment_stream(Some(media_type));
        assert_eq!(
            evaluate_filter(
                &TrackFilter::Font(voom_policy::compiled::FontTrackFilter {}),
                &stream
            ),
            Ok(true),
            "expected {media_type} to be classified as a font"
        );
    }

    let unpublished = attachment_stream(Some("application/font-awesome"));
    assert_eq!(
        evaluate_filter(
            &TrackFilter::Font(voom_policy::compiled::FontTrackFilter {}),
            &unpublished
        ),
        Ok(false)
    );
}

#[test]
fn remux_font_filter_blocks_when_attachment_mime_type_is_missing() {
    let stream = attachment_stream(None);

    assert_eq!(
        evaluate_filter(
            &TrackFilter::Font(voom_policy::compiled::FontTrackFilter {}),
            &stream
        ),
        Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn remux_commentary_filter_requires_a_boolean_disposition_fact() {
    let streams = json!([
        {
            "id": "commentary",
            "index": 1,
            "kind": "audio",
            "disposition": {"commentary": true}
        },
        {
            "id": "main",
            "index": 2,
            "kind": "audio",
            "disposition": {"commentary": false}
        },
        {
            "id": "unknown",
            "index": 3,
            "kind": "audio",
            "disposition": {}
        }
    ]);
    let facts = stream_facts(&snapshot_with_streams(&streams)).unwrap();

    assert_eq!(
        evaluate_filter(
            &TrackFilter::Commentary(voom_policy::compiled::CommentaryTrackFilter {}),
            &facts[0]
        ),
        Ok(true)
    );
    assert_eq!(
        evaluate_filter(
            &TrackFilter::Commentary(voom_policy::compiled::CommentaryTrackFilter {}),
            &facts[1]
        ),
        Ok(false)
    );
    assert_eq!(
        evaluate_filter(
            &TrackFilter::Commentary(voom_policy::compiled::CommentaryTrackFilter {}),
            &facts[2]
        ),
        Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
    );
}

#[test]
fn remux_commentary_filter_blocks_on_non_boolean_durable_value() {
    let streams = json!([{
        "id": "malformed",
        "index": 1,
        "kind": "audio",
        "disposition": {"commentary": 1}
    }]);
    let facts = stream_facts(&snapshot_with_streams(&streams)).unwrap();

    assert_eq!(
        evaluate_filter(
            &TrackFilter::Commentary(voom_policy::compiled::CommentaryTrackFilter {}),
            &facts[0]
        ),
        Err(RemuxPlanningBlock::InsufficientSnapshotFacts)
    );
}

fn attachment_stream(mime_type: Option<&str>) -> SnapshotStreamFact {
    SnapshotStreamFact {
        snapshot_stream_id: "stream-2".to_owned(),
        provider_stream_index: 2,
        kind: TrackTarget::Attachment,
        codec_name: Some("ttf".to_owned()),
        language: SnapshotFact::Missing,
        channels: None,
        title: None,
        mime_type: mime_type.map(str::to_owned),
        filename: Some("OpenSans.ttf".to_owned()),
        attached_picture: false,
        commentary: SnapshotFact::Missing,
        is_default: SnapshotFact::Value(false),
        is_forced: SnapshotFact::Value(false),
    }
}

fn audio_stream(language: Option<&str>) -> SnapshotStreamFact {
    SnapshotStreamFact {
        snapshot_stream_id: "stream-0".to_owned(),
        provider_stream_index: 0,
        kind: TrackTarget::Audio,
        codec_name: Some("aac".to_owned()),
        language: language.map_or(SnapshotFact::Missing, |language| {
            SnapshotFact::Value(language.to_owned())
        }),
        channels: Some(2),
        title: None,
        mime_type: None,
        filename: None,
        attached_picture: false,
        commentary: SnapshotFact::Missing,
        is_default: SnapshotFact::Value(false),
        is_forced: SnapshotFact::Value(false),
    }
}

fn snapshot_with_streams(streams: &serde_json::Value) -> MediaSnapshotInput {
    MediaSnapshotInput {
        ordinal: 1,
        target: TargetRef::Synthetic {
            key: "media".to_owned(),
            kind: TargetKind::FileVersion,
        },
        container: None,
        stream_summary: json!({ "streams": streams }),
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
fn a_title_that_says_commentary_counts_as_commentary() {
    let stream = |title: &serde_json::Value, disposition: &serde_json::Value| json!({"id": "a", "index": 1, "kind": "audio", "title": title, "disposition": disposition});
    let commentary = |title, disposition| {
        stream_facts(&snapshot_with_streams(&json!([stream(
            &title,
            &disposition
        )])))
        .unwrap()[0]
            .commentary
            .clone()
    };
    let unset = json!({"commentary": false});
    for title in ["Commentary", "Director's COMMENTARY (Stereo)"] {
        assert_eq!(
            commentary(json!(title), unset.clone()),
            SnapshotFact::Value(true)
        );
        assert_eq!(
            commentary(json!(title), json!({})),
            SnapshotFact::Value(true)
        );
    }
    assert_eq!(
        commentary(json!("Comments"), unset.clone()),
        SnapshotFact::Value(false)
    );
    assert_eq!(commentary(json!(null), unset), SnapshotFact::Value(false));
    assert_eq!(
        commentary(json!("Comments"), json!({})),
        SnapshotFact::Missing
    );
}
