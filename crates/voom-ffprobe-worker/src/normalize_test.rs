#![expect(
    clippy::unwrap_used,
    reason = "tests use direct assertions and bounded fixture setup"
)]
use super::*;

fn compatibility_tag_probe(tags: &Value) -> Result<Value, WorkerError> {
    normalize_ffprobe_json(
        serde_json::json!({
            "format": {"format_name": "matroska,webm"},
            "streams": [{"index": 1, "codec_type": "audio", "codec_name": "aac", "tags": tags}]
        }),
        "8.0.1",
        "2026-10-28T00:00:00Z",
    )
}

fn compatibility_observed(tags: &Value) -> Value {
    let result = compatibility_tag_probe(tags);
    assert!(result.is_ok(), "valid observed tags: {result:?}");
    let Ok(snapshot) = result else {
        return Value::Null;
    };
    snapshot
}

#[test]
fn compatibility_tags_are_observed_strictly() {
    let snapshot = compatibility_observed(&serde_json::json!({
        "VOOM_COMPATIBILITY_STREAM_ID": "derived",
        "voom_compatibility_source_stream_id": "original"
    }));
    assert_eq!(snapshot["streams"][0]["id"], "derived");
    assert_eq!(
        snapshot["streams"][0]["compatibility_source_snapshot_stream_id"],
        "original"
    );
    for tags in [
        serde_json::json!({"VOOM_COMPATIBILITY_STREAM_ID": " "}),
        serde_json::json!({"VOOM_COMPATIBILITY_STREAM_ID": 42}),
        serde_json::json!({"VOOM_COMPATIBILITY_SOURCE_STREAM_ID": null}),
        serde_json::json!({"VOOM_COMPATIBILITY_STREAM_ID": "a", "voom_compatibility_stream_id": "b"}),
    ] {
        assert!(compatibility_tag_probe(&tags).is_err());
    }
}

#[test]
fn compatibility_normalization_leaves_ordinary_snapshot_tags_opaque() {
    let snapshot =
        compatibility_observed(&serde_json::json!({"SNAPSHOT_STREAM_ID": "old-operation"}));
    assert!(
        snapshot["streams"][0].get("id").is_none(),
        "ordinary existing remux uses its existing index fallback"
    );
}

#[test]
fn compatibility_language_marker_preserves_ordinary_semantics() {
    for language in [serde_json::json!(42), serde_json::json!("EN")] {
        let snapshot = compatibility_observed(&serde_json::json!({"language": language}));
        assert_eq!(
            snapshot["streams"][0]["compatibility_invalid_language"],
            true
        );
    }
    for language in [
        Value::Null,
        serde_json::json!(""),
        serde_json::json!("unknown"),
        serde_json::json!("N/A"),
    ] {
        let snapshot = compatibility_observed(&serde_json::json!({"language": language}));
        assert!(snapshot["streams"][0].get("language").is_none());
        assert!(
            snapshot["streams"][0]
                .get("compatibility_invalid_language")
                .is_none()
        );
    }
    let snapshot = compatibility_observed(&serde_json::json!({"language": "eng"}));
    assert_eq!(snapshot["streams"][0]["language"], "eng");
    assert!(
        snapshot["streams"][0]
            .get("compatibility_invalid_language")
            .is_none()
    );
}

#[test]
fn normalizes_ffprobe_json_into_sprint10_snapshot() {
    let raw_result = serde_json::from_str(include_str!("../fixtures/ffprobe/basic-mp4.json"));
    assert!(raw_result.is_ok());
    let Ok(mut raw) = raw_result else {
        return;
    };
    let raw: &mut serde_json::Value = &mut raw;
    raw["format"]["tags"]["VOOM_ENCODER"] = "libx265 crf=20".into();

    let snapshot_result = normalize_ffprobe_json(raw.clone(), "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert_eq!(snapshot["format"], "sprint10-v1");
    assert_eq!(snapshot["probe"]["provider"], "ffprobe");
    assert_eq!(snapshot["probe"]["provider_version"], "7.0");
    assert_eq!(snapshot["probe"]["command"], "ffprobe");
    assert_eq!(snapshot["probe"]["probed_at"], "2026-05-24T00:00:00Z");
    assert!(snapshot["probe"].get("observed_at").is_none());
    assert_eq!(snapshot["container"]["duration_seconds"], 1.0);
    assert_eq!(snapshot["container"]["bit_rate"], 128_000);
    assert_eq!(snapshot["container"]["voom_encoder"], "libx265 crf=20");
    assert_eq!(snapshot["streams"][0]["kind"], "video");
    assert_eq!(snapshot["streams"][0]["avg_frame_rate"], "30/1");
    assert_eq!(snapshot["streams"][1]["kind"], "audio");
    assert!(snapshot["raw"]["ffprobe_json"].is_object());
}

#[test]
fn normalizes_audio_channel_layout_and_role_tag() {
    // Channel layout ("5.1", "stereo") and the audio role tag are oracle facts in
    // Chaos Librarian probe comparison; omitting them reads as a probe mismatch.
    let raw = serde_json::json!({
        "format": { "format_name": "matroska,webm" },
        "streams": [
            {
                "index": 1,
                "codec_type": "audio",
                "codec_name": "aac",
                "channels": 6,
                "channel_layout": "5.1",
                "tags": { "language": "eng", "role": "main" }
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert_eq!(snapshot["streams"][0]["channel_layout"], "5.1");
    assert_eq!(snapshot["streams"][0]["role"], "main");
}

#[test]
fn omits_channel_layout_and_role_when_ffprobe_does_not_report_them() {
    let raw = serde_json::json!({
        "format": { "format_name": "mov,mp4" },
        "streams": [
            { "index": 0, "codec_type": "video", "codec_name": "h264" }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert!(snapshot["streams"][0].get("channel_layout").is_none());
    assert!(snapshot["streams"][0].get("role").is_none());
}

#[test]
fn matches_matroska_tag_keys_case_insensitively() {
    // Matroska tag names are case-insensitive by spec; ffprobe passes through
    // uppercase keys such as ROLE and HANDLER_NAME unchanged.
    let raw = serde_json::json!({
        "format": { "format_name": "matroska,webm" },
        "streams": [
            {
                "index": 1,
                "codec_type": "audio",
                "codec_name": "aac",
                "tags": {
                    "LANGUAGE": "eng",
                    "TITLE": "Main Audio",
                    "ROLE": "main",
                    "HANDLER_NAME": "Main Audio"
                }
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert_eq!(snapshot["streams"][0]["language"], "eng");
    assert_eq!(snapshot["streams"][0]["title"], "Main Audio");
    assert_eq!(snapshot["streams"][0]["role"], "main");
    assert_eq!(snapshot["streams"][0]["handler_name"], "Main Audio");
}

#[test]
fn captures_mp4_handler_name_without_synthesizing_title() {
    // MP4 has no stream-title atom; ffmpeg stores titles in the hdlr box, which
    // ffprobe reports as handler_name. The snapshot records the raw fact and
    // leaves title interpretation to consumers.
    let raw = serde_json::json!({
        "format": { "format_name": "mov,mp4" },
        "streams": [
            {
                "index": 1,
                "codec_type": "audio",
                "codec_name": "aac",
                "tags": { "language": "eng", "handler_name": "Main Audio" }
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert_eq!(snapshot["streams"][0]["handler_name"], "Main Audio");
    assert!(snapshot["streams"][0].get("title").is_none());
}

#[test]
fn the_name_of_an_mp4_track_is_its_title() {
    let title = |tags: serde_json::Value| {
        let raw = serde_json::json!({
            "format": { "format_name": "mov,mp4" },
            "streams": [
                { "index": 0, "codec_type": "audio", "codec_name": "aac", "tags": tags }
            ]
        });
        let snapshot = normalize_ffprobe_json(raw, "9.0", "2026-05-24T00:00:00Z").unwrap();
        snapshot["streams"][0].get("title").cloned()
    };
    assert_eq!(
        title(serde_json::json!({ "name": "Commentary", "handler_name": "SoundHandler" })),
        Some("Commentary".into())
    );
    assert_eq!(
        title(serde_json::json!({ "name": "Commentary", "title": "Main" })),
        Some("Main".into())
    );
    assert_eq!(title(serde_json::json!({ "name": "" })), None);
}

#[test]
fn normalizes_stream_language_and_disposition_for_mp4() {
    let raw = serde_json::json!({
        "format": { "format_name": "mov,mp4" },
        "streams": [
            {
                "index": 1,
                "codec_type": "audio",
                "codec_name": "aac",
                "tags": { "language": "und" },
                "disposition": { "default": 1, "forced": 0 }
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert_eq!(snapshot["streams"][0]["language"], "und");
    assert_eq!(snapshot["streams"][0]["disposition"]["default"], true);
    assert_eq!(snapshot["streams"][0]["disposition"]["forced"], false);
    // ffprobe reported no `title` tag and no `comment` disposition, so neither is
    // synthesized in the normalized snapshot.
    assert!(snapshot["streams"][0].get("title").is_none());
    assert!(
        snapshot["streams"][0]["disposition"]
            .get("commentary")
            .is_none()
    );
}

#[test]
fn normalizes_stream_title_and_commentary_disposition() {
    // The audio-transcode planner requires per-stream `title` and a `commentary`
    // disposition fact; ffprobe names them `tags.title` and `disposition.comment`,
    // so normalization lifts the title and renames the commentary flag.
    let raw = serde_json::json!({
        "format": { "format_name": "matroska,webm" },
        "streams": [
            {
                "index": 1,
                "codec_type": "audio",
                "codec_name": "aac",
                "channels": 2,
                "tags": { "language": "eng", "title": "Director Commentary" },
                "disposition": { "default": 0, "forced": 0, "comment": 1 }
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert_eq!(snapshot["streams"][0]["title"], "Director Commentary");
    assert_eq!(snapshot["streams"][0]["channels"], 2);
    assert_eq!(snapshot["streams"][0]["disposition"]["commentary"], true);
    assert_eq!(snapshot["streams"][0]["disposition"]["default"], false);
    // The raw ffprobe key `comment` is renamed, not passed through verbatim.
    assert!(
        snapshot["streams"][0]["disposition"]
            .get("comment")
            .is_none()
    );
}

/// #820: cover art reaches ffprobe as a `video` stream whose only attachment
/// signal in MP4 is `attached_pic`; remux planning needs it to classify the
/// stream as an attachment. Written only when true, so snapshots of files
/// without cover art keep their shape.
#[test]
fn records_attached_pic_only_when_true() {
    // Stream shapes captured from ffprobe 8.1.3 on an MP4 with a JPEG `covr`.
    let raw = serde_json::json!({
        "format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2" },
        "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264",
             "disposition": {"default": 1, "forced": 0, "comment": 0, "attached_pic": 0}},
            {"index": 2, "codec_type": "video", "codec_name": "mjpeg",
             "disposition": {"default": 0, "forced": 0, "comment": 0, "attached_pic": 1}}
        ]
    });

    let snapshot = normalize_ffprobe_json(raw, "8.1.3", "2026-10-30T00:00:00Z").unwrap();

    assert_eq!(
        snapshot["streams"][0]["disposition"],
        serde_json::json!({"default": true, "forced": false, "commentary": false})
    );
    assert_eq!(snapshot["streams"][1]["disposition"]["attached_pic"], true);
}

#[test]
fn rejects_malformed_attached_pic_disposition() {
    let raw = serde_json::json!({"streams": [{"index": 0, "codec_type": "video",
        "disposition": {"attached_pic": 2}}]});

    let error = normalize_ffprobe_json(raw, "8.1.3", "2026-10-30T00:00:00Z").unwrap_err();

    assert_eq!(error.failure_class(), FailureClass::MalformedMedia);
}

#[test]
fn normalizes_attachment_filename_and_mime_type_tags() {
    let raw = serde_json::json!({
        "format": { "format_name": "matroska,webm" },
        "streams": [
            {
                "index": 2,
                "codec_type": "attachment",
                "codec_name": "ttf",
                "tags": {
                    "FILENAME": "OpenSans.ttf",
                    "MIMETYPE": "application/x-truetype-font"
                }
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "8.1", "2026-07-26T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert_eq!(snapshot["streams"][0]["filename"], "OpenSans.ttf");
    assert_eq!(
        snapshot["streams"][0]["mime_type"],
        "application/x-truetype-font"
    );
}

#[test]
fn normalizes_stream_language_and_disposition_for_mkv_subtitles() {
    let raw = serde_json::json!({
        "format": { "format_name": "matroska,webm" },
        "streams": [
            {
                "index": 0,
                "codec_type": "audio",
                "codec_name": "flac",
                "tags": { "language": "eng" },
                "disposition": { "default": true }
            },
            {
                "index": 1,
                "codec_type": "subtitle",
                "codec_name": "subrip",
                "tags": { "language": "spa" },
                "disposition": { "forced": "1" }
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert_eq!(snapshot["streams"][0]["language"], "eng");
    assert_eq!(snapshot["streams"][0]["disposition"]["default"], true);
    assert!(
        snapshot["streams"][0]["disposition"]
            .get("forced")
            .is_none()
    );
    assert_eq!(snapshot["streams"][1]["kind"], "subtitle");
    assert_eq!(snapshot["streams"][1]["language"], "spa");
    assert_eq!(snapshot["streams"][1]["disposition"]["forced"], true);
}

#[test]
fn rejects_non_numeric_duration() {
    let raw = serde_json::json!({
        "format": { "duration": "not-a-number" },
        "streams": []
    });

    let result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");

    assert!(matches!(
        result.as_ref().map_err(WorkerError::failure_class),
        Err(voom_core::FailureClass::MalformedMedia)
    ));
}

#[test]
fn rejects_malformed_disposition_values() {
    let raw = serde_json::json!({
        "format": {},
        "streams": [
            {
                "index": 0,
                "codec_type": "audio",
                "disposition": { "default": "maybe" }
            }
        ]
    });

    let result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");

    assert!(matches!(
        result.as_ref().map_err(WorkerError::failure_class),
        Err(voom_core::FailureClass::MalformedMedia)
    ));
}

#[test]
fn omits_unknown_ffprobe_sentinel_values() {
    let raw = serde_json::json!({
        "format": {
            "format_name": "N/A",
            "duration": "N/A",
            "bit_rate": "N/A"
        },
        "streams": [
            {
                "index": 0,
                "codec_type": "unknown",
                "codec_name": "N/A",
                "width": "N/A"
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert!(snapshot["container"].get("format_name").is_none());
    assert!(snapshot["container"].get("duration_seconds").is_none());
    assert!(snapshot["container"].get("bit_rate").is_none());
    assert_eq!(snapshot["streams"][0]["index"], 0);
    assert!(snapshot["streams"][0].get("codec_name").is_none());
    assert!(snapshot["streams"][0].get("width").is_none());
}

#[test]
fn omits_unknown_ffprobe_sentinel_values_in_stream_tags() {
    // The unified tag loop must apply the same sentinel filter as the direct
    // stream fields: a sentinel `language`/`title`/`role` is omitted, not
    // written into the durable snapshot. Exporting a sentinel language into
    // observed-state can trip the exact probe mismatch this path guards against.
    let raw = serde_json::json!({
        "format": { "format_name": "matroska,webm" },
        "streams": [
            {
                "index": 1,
                "codec_type": "audio",
                "codec_name": "aac",
                "tags": { "language": "N/A", "title": "", "role": "unknown" }
            }
        ]
    });

    let snapshot_result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");
    assert!(snapshot_result.is_ok());
    let Ok(snapshot) = snapshot_result else {
        return;
    };

    assert!(snapshot["streams"][0].get("language").is_none());
    assert!(snapshot["streams"][0].get("title").is_none());
    assert!(snapshot["streams"][0].get("role").is_none());
}

#[test]
fn rejects_malformed_present_numeric_values() {
    let raw = serde_json::json!({
        "format": {},
        "streams": [
            {
                "width": -1
            }
        ]
    });

    let result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");

    assert!(matches!(
        result.as_ref().map_err(WorkerError::failure_class),
        Err(voom_core::FailureClass::MalformedMedia)
    ));
}

#[test]
fn captures_video_pixel_format_profile_and_level() {
    let raw = serde_json::json!({
        "format": {"format_name": "matroska,webm", "duration": "10.0"},
        "streams": [{
            "index": 0, "codec_type": "video", "codec_name": "hevc",
            "width": 1920, "height": 1080,
            "pix_fmt": "yuv420p10le", "profile": "Main 10", "level": 153
        }]
    });
    let result = normalize_ffprobe_json(raw, "ffprobe 7.0", "2026-05-28T00:00:00Z");
    assert!(result.is_ok());
    let Ok(snapshot) = result else { return };
    let stream = &snapshot["streams"][0];
    assert_eq!(stream["pixel_format"], "yuv420p10le");
    assert_eq!(stream["profile"], "Main 10");
    assert_eq!(stream["level"], "153");
}

#[test]
fn omits_absent_video_profile_fields() {
    let raw = serde_json::json!({
        "streams": [{"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 1, "height": 1}]
    });
    let result = normalize_ffprobe_json(raw, "v", "t");
    assert!(result.is_ok());
    let Ok(snapshot) = result else { return };
    let Some(stream) = snapshot["streams"][0].as_object() else {
        return;
    };
    assert!(!stream.contains_key("pixel_format"));
    assert!(!stream.contains_key("profile"));
    assert!(!stream.contains_key("level"));
}

#[test]
fn rejects_malformed_top_level_sections() {
    for raw in [
        serde_json::json!({
            "format": [],
            "streams": []
        }),
        serde_json::json!({
            "format": {},
            "streams": {}
        }),
    ] {
        let result = normalize_ffprobe_json(raw, "7.0", "2026-05-24T00:00:00Z");

        assert!(matches!(
            result.as_ref().map_err(WorkerError::failure_class),
            Err(voom_core::FailureClass::MalformedWorkerResult)
        ));
    }
}

#[test]
fn normalizes_audio_sample_evidence_without_guessing() {
    let raw = serde_json::json!({"streams":[
        {"index":0,"codec_type":"audio","sample_rate":"48000","sample_fmt":"s32",
         "bits_per_raw_sample":"24","bits_per_sample":0,"channels":2,"channel_layout":"stereo"},
        {"index":1,"codec_type":"audio","sample_fmt":"fltp","bits_per_sample":0}
    ]});
    let result = normalize_ffprobe_json(raw.clone(), "8", "2026-10-28T00:00:00Z");
    assert!(result.is_ok(), "{result:?}");
    let Ok(snapshot) = result else {
        return;
    };
    assert_eq!(snapshot["streams"][0]["sample_rate"], 48000);
    assert_eq!(snapshot["streams"][0]["sample_format"], "s32");
    assert_eq!(snapshot["streams"][0]["bits_per_sample"], 24);
    assert_eq!(snapshot["streams"][1]["sample_format"], "fltp");
    assert!(snapshot["streams"][1].get("bits_per_sample").is_none());
    assert_eq!(snapshot["raw"]["ffprobe_json"], raw);
    let mut malformed = raw;
    malformed["streams"][0]["bits_per_sample"] = serde_json::json!(40);
    assert!(normalize_ffprobe_json(malformed, "8", "now").is_err());
}

fn padded_probe(pad: usize) -> Value {
    serde_json::json!({"format": {"format_name": "matroska,webm", "x_pad": "p".repeat(pad)}})
}

fn snapshot_len(snapshot: &Value) -> usize {
    serde_json::to_vec(snapshot).unwrap().len()
}

/// The pad length that makes the full snapshot exactly `MAX_PROBE_SNAPSHOT_BYTES`.
fn exact_pad() -> usize {
    let base = normalize_ffprobe_json(padded_probe(0), "8.1.3", "2026-10-30T00:00:00Z").unwrap();
    voom_worker_protocol::MAX_PROBE_SNAPSHOT_BYTES - snapshot_len(&base)
}

/// ADR 0122: raw provider JSON is kept whenever the whole snapshot fits the bound.
#[test]
fn raw_kept_at_exact_bound() {
    let raw = padded_probe(exact_pad());
    let snapshot = normalize_ffprobe_json(raw.clone(), "8.1.3", "2026-10-30T00:00:00Z").unwrap();
    assert_eq!(
        snapshot_len(&snapshot),
        voom_worker_protocol::MAX_PROBE_SNAPSHOT_BYTES
    );
    assert_eq!(snapshot["raw"]["ffprobe_json"], raw);
}

/// ADR 0122: one byte over the bound, raw is replaced by its size marker.
#[test]
fn raw_omitted_one_byte_over_bound() {
    let raw = padded_probe(exact_pad() + 1);
    let raw_len = snapshot_len(&raw);
    let snapshot = normalize_ffprobe_json(raw, "8.1.3", "2026-10-30T00:00:00Z").unwrap();
    assert_eq!(
        snapshot["raw"],
        serde_json::json!({"ffprobe_json_omitted_bytes": raw_len})
    );
    assert_eq!(snapshot["container"]["format_name"], "matroska,webm");
}

/// #816: a densely subtitled file keeps every normalized stream fact, so its
/// scan still publishes identity evidence.
#[test]
fn dense_streams_keep_normalized_facts_without_raw() {
    let streams: Vec<Value> = (0..64)
        .map(|index| {
            serde_json::json!({"index": index, "codec_type": "subtitle",
                "codec_name": "subrip", "tags": {"language": "eng", "title": format!("t{index}"),
                "_STATISTICS_WRITING_APP": "w".repeat(1200)}})
        })
        .collect();
    let raw = serde_json::json!({"format": {"format_name": "matroska,webm"}, "streams": streams});
    let snapshot = normalize_ffprobe_json(raw, "8.1.3", "2026-10-30T00:00:00Z").unwrap();
    assert!(snapshot_len(&snapshot) <= voom_worker_protocol::MAX_PROBE_SNAPSHOT_BYTES);
    assert!(snapshot["raw"].get("ffprobe_json").is_none());
    let normalized = snapshot["streams"].as_array().unwrap();
    assert_eq!(normalized.len(), 64);
    assert_eq!(normalized[63]["title"], "t63");
    assert_eq!(normalized[63]["language"], "eng");
}

/// ADR 0122: normalized facts are never truncated; a snapshot that cannot fit
/// is refused as a permanent per-file failure.
#[test]
fn oversized_normalized_snapshot_is_malformed_media() {
    let title = "t".repeat(voom_worker_protocol::MAX_PROBE_SNAPSHOT_BYTES);
    let raw = serde_json::json!({"streams": [{"index": 0, "codec_type": "subtitle",
        "tags": {"title": title}}]});
    let error = normalize_ffprobe_json(raw, "8.1.3", "2026-10-30T00:00:00Z").unwrap_err();
    assert_eq!(error.failure_class(), FailureClass::MalformedMedia);
}

#[test]
fn normalization_rejects_content_tags_per_file() {
    for name in [
        "voom_compatibility_stream_id",
        "voom_compatibility_source_stream_id",
    ] {
        for tags in [
            serde_json::json!({name: " "}),
            serde_json::json!({name: "a", name.to_uppercase(): "b"}),
        ] {
            let error = compatibility_tag_probe(&tags).unwrap_err();
            assert_eq!(
                error.failure_class(),
                FailureClass::MalformedMedia,
                "{tags}"
            );
        }
    }
}

#[test]
fn normalization_rejects_content_dispositions_per_file() {
    for key in ["default", "forced", "comment", "attached_pic"] {
        for value in [
            serde_json::json!(2),
            serde_json::json!(-1),
            serde_json::json!(0.5),
            serde_json::json!("maybe"),
        ] {
            let raw = serde_json::json!({"streams": [{"disposition": {key: value}}]});
            let error = normalize_ffprobe_json(raw, "test", "now").unwrap_err();
            assert_eq!(
                error.failure_class(),
                FailureClass::MalformedMedia,
                "{key}={value}"
            );
        }
    }
}

#[test]
fn normalization_rejects_content_numbers_per_file() {
    for field in [
        "duration",
        "bit_rate",
        "index",
        "width",
        "height",
        "sample_rate",
        "channels",
    ] {
        let values = if field == "duration" {
            vec![
                serde_json::json!("bad"),
                serde_json::json!("NaN"),
                serde_json::json!("inf"),
                serde_json::json!("-inf"),
                serde_json::json!("1e999"),
            ]
        } else {
            vec![
                serde_json::json!("bad"),
                serde_json::json!("18446744073709551616"),
                serde_json::json!(-1),
                serde_json::json!(0.5),
                serde_json::json!(1e30),
            ]
        };
        for value in values {
            let mut raw = serde_json::json!({"streams": [{field: value}]});
            if field == "bit_rate" {
                raw = serde_json::json!({"format": {field: value}});
            }
            let error = normalize_ffprobe_json(raw, "test", "now").unwrap_err();
            assert_eq!(
                error.failure_class(),
                FailureClass::MalformedMedia,
                "{field}={value}"
            );
            if field == "duration" {
                let raw = serde_json::json!({"format": {field: value}});
                assert_eq!(
                    normalize_ffprobe_json(raw, "test", "now")
                        .unwrap_err()
                        .failure_class(),
                    FailureClass::MalformedMedia,
                    "container {value}"
                );
            }
        }
    }
}

#[test]
fn normalization_rejects_content_audio_facts_per_file() {
    for facts in [
        serde_json::json!({"sample_rate": "4294967296"}),
        serde_json::json!({"bits_per_raw_sample": 256}),
        serde_json::json!({"bits_per_sample": 256}),
        serde_json::json!({"bits_per_raw_sample": "bad"}),
        serde_json::json!({"bits_per_sample": "bad"}),
        serde_json::json!({"bits_per_raw_sample": -1}),
        serde_json::json!({"bits_per_sample": 0.5}),
        serde_json::json!({"bits_per_raw_sample": 24, "bits_per_sample": 16}),
        serde_json::json!({"sample_fmt": "s16", "bits_per_raw_sample": 24}),
        serde_json::json!({"sample_fmt": "s16p", "bits_per_sample": 24}),
        serde_json::json!({"sample_fmt": "s32", "bits_per_raw_sample": 40}),
        serde_json::json!({"sample_fmt": "s32p", "bits_per_sample": 40}),
    ] {
        let mut stream = facts.clone();
        stream["codec_type"] = serde_json::json!("audio");
        let error = normalize_ffprobe_json(serde_json::json!({"streams": [stream]}), "test", "now")
            .unwrap_err();
        assert_eq!(
            error.failure_class(),
            FailureClass::MalformedMedia,
            "{facts}"
        );
    }
}

#[test]
fn normalization_keeps_provider_contract_errors_fatal() {
    let mut cases = vec![
        serde_json::json!([]),
        serde_json::json!({"format": []}),
        serde_json::json!({"streams": {}}),
        serde_json::json!({"streams": [42]}),
        serde_json::json!({"streams": [{"disposition": []}]}),
        serde_json::json!({"format": {"duration": "bad"}, "streams": {}}),
        serde_json::json!({"streams": [{"codec_type":"audio", "sample_rate":"bad", "sample_fmt":[]}]}),
        serde_json::json!({"streams": [{"duration":"bad"}, {"disposition":[]}]}),
        serde_json::json!({"streams": [{"disposition":[]}, {"duration":"bad"}]}),
    ];
    for value in [
        serde_json::json!(null),
        serde_json::json!([]),
        serde_json::json!({}),
    ] {
        for field in [
            "index",
            "width",
            "height",
            "duration",
            "sample_rate",
            "channels",
            "bits_per_raw_sample",
            "bits_per_sample",
            "sample_fmt",
            "channel_layout",
        ] {
            cases.push(serde_json::json!({"streams": [{"codec_type":"audio", field: value}]}));
        }
        for field in ["duration", "bit_rate"] {
            cases.push(serde_json::json!({"format": {field: value}}));
        }
        for field in ["default", "forced", "comment", "attached_pic"] {
            cases.push(serde_json::json!({"streams": [{"disposition": {field: value}}]}));
        }
        for field in [
            "voom_compatibility_stream_id",
            "voom_compatibility_source_stream_id",
        ] {
            cases.push(serde_json::json!({"streams": [{"tags": {field: value}}]}));
        }
    }
    for raw in cases {
        let error = normalize_ffprobe_json(raw.clone(), "test", "now").unwrap_err();
        assert_eq!(
            error.failure_class(),
            FailureClass::MalformedWorkerResult,
            "{raw}"
        );
    }
}

#[test]
fn records_facts_about_primary_video_streams_only() {
    let raw = serde_json::json!({
        "format": {"format_name": "matroska,webm", "bit_rate": "9000000"},
        "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "mjpeg",
             "disposition": {"attached_pic": 1}},
            {"index": 1, "codec_type": "video", "codec_name": "hevc",
             "color_transfer": "smpte2084", "field_order": "progressive"},
            {"index": 2, "codec_type": "audio", "codec_name": "aac", "bit_rate": "128000"}
        ]
    });

    let snapshot =
        normalize_with_measured_bitrate(raw, "8.0.1", "2026-10-28T00:00:00Z", Some(7_000_000))
            .unwrap();

    let video = &snapshot["streams"][1];
    assert_eq!(video["hdr_format"], "hdr10");
    assert_eq!(video["interlaced"], false);
    assert_eq!(video["bit_rate"], 7_000_000);
    for other in [0, 2] {
        for key in ["hdr_format", "interlaced", "bit_rate"] {
            assert!(
                snapshot["streams"][other].get(key).is_none(),
                "{other} {key}"
            );
        }
    }
}

#[test]
fn omits_the_video_bitrate_when_nothing_states_or_measures_it() {
    let raw = serde_json::json!({
        "format": {"format_name": "matroska,webm"},
        "streams": [{"index": 0, "codec_type": "video", "codec_name": "h264"}]
    });

    let snapshot = normalize_ffprobe_json(raw, "8.0.1", "2026-10-28T00:00:00Z").unwrap();

    assert!(snapshot["streams"][0].get("bit_rate").is_none());
    assert_eq!(snapshot["streams"][0]["hdr_format"], "none");
}
