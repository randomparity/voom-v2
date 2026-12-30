use super::*;

#[test]
fn transcode_video_request_serializes_stable_snake_case_shape() {
    let request = sample_request();

    let json = serde_json::to_value(&request).unwrap();

    assert_eq!(
        json,
        serde_json::json!({
            "input": {
                "path": "/library/input.mkv",
                "expected": {
                    "size_bytes": 1234,
                    "content_hash": "blake3:abc",
                    "modified_at": "2026-05-25T00:00:00Z",
                    "local_file_key": null
                },
                "video_codec": "hevc",
                "video_pixel_format": "yuv420p10le"
            },
            "output": {
                "staging_root": "/tmp/voom-stage",
                "path": "/tmp/voom-stage/ticket-1/lease-1/input.hevc.mkv",
                "container": "mkv",
                "video_codec": "hevc",
                "overwrite": false
            },
            "profile": {
                "name": "default-hevc",
                "target_codec": "hevc",
                "encoder": "libx265",
                "crf": 23,
                "preset": "medium"
            }
        })
    );
}

#[test]
fn transcode_video_result_status_serializes_as_transcoded() {
    let result = TranscodeVideoResult::Transcoded(TranscodedVideo {
        film: None,
        provider: "ffmpeg".to_owned(),
        provider_version: "ffmpeg version 7.0".to_owned(),
        input_pre: observed_facts("blake3:input-before"),
        input_post: observed_facts("blake3:input-after"),
        output: observed_facts("blake3:output"),
        output_container: "mkv".to_owned(),
        output_video_codec: "hevc".to_owned(),
        output_width: 1920,
        output_height: 1080,
        output_pixel_format: "yuv420p".to_owned(),
        hardware_assignment: None,
        quality: None,
        copied_video: false,
    });

    let json = serde_json::to_value(&result).unwrap();

    assert_eq!(json["status"], "transcoded");
    assert_eq!(json["input_pre"]["content_hash"], "blake3:input-before");
    assert_eq!(json["input_post"]["content_hash"], "blake3:input-after");
    assert_eq!(json["output"]["content_hash"], "blake3:output");
    assert_eq!(json["output_container"], "mkv");
    assert_eq!(json["output_video_codec"], "hevc");
    assert_eq!(json["output_width"], 1920);
    assert_eq!(json["output_height"], 1080);
    assert_eq!(json["output_pixel_format"], "yuv420p");
    // copied_video: false is omitted
    assert!(!json.as_object().unwrap().contains_key("copied_video"));
}

#[test]
fn transcode_video_payloads_reject_unknown_fields() {
    let request_err = serde_json::from_value::<TranscodeVideoRequest>(serde_json::json!({
        "input": {
            "path": "/library/input.mkv",
            "expected": {
                "size_bytes": 1234,
                "content_hash": "blake3:abc",
                "modified_at": null,
                "local_file_key": null
            }
        },
        "output": {
            "staging_root": "/tmp/voom-stage",
            "path": "/tmp/voom-stage/ticket-1/lease-1/input.hevc.mkv",
            "container": "mkv",
            "video_codec": "hevc",
            "overwrite": false
        },
        "profile": {
            "name": "default-hevc",
            "target_codec": "hevc",
            "encoder": "libx265",
            "crf": 23,
            "preset": "medium"
        },
        "unexpected": true
    }))
    .unwrap_err();
    assert!(request_err.to_string().contains("unknown field"));

    let result_err = serde_json::from_value::<TranscodeVideoResult>(serde_json::json!({
        "status": "transcoded",
        "provider": "ffmpeg",
        "provider_version": "ffmpeg version 7.0",
        "input_pre": { "size_bytes": 1234, "content_hash": "blake3:input-before" },
        "input_post": { "size_bytes": 1234, "content_hash": "blake3:input-after" },
        "output": { "size_bytes": 987, "content_hash": "blake3:output" },
        "output_container": "mkv",
        "output_video_codec": "hevc",
        "output_width": 1920,
        "output_height": 1080,
        "output_pixel_format": "yuv420p",
        "unexpected": true
    }))
    .unwrap_err();
    assert!(result_err.to_string().contains("unknown field"));
}

/// The request is the only channel that tells a worker which device to open, so
/// a VAAPI assignment has to survive the strict outer envelope intact — a
/// dropped `pci_address` would leave the worker guessing at a render node.
#[test]
fn transcode_video_request_carries_a_tagged_vaapi_assignment() {
    let mut request = sample_request();
    request.hardware_assignment = Some(VideoHardwareAssignment::vaapi(
        "vaapi:pci-0000:03:00.0",
        "0000:03:00.0",
    ));

    let json = serde_json::to_value(&request).unwrap();

    assert_eq!(
        json["hardware_assignment"],
        serde_json::json!({
            "backend": "vaapi",
            "hardware_token": "vaapi:pci-0000:03:00.0",
            "pci_address": "0000:03:00.0"
        })
    );
    assert_eq!(
        serde_json::from_value::<TranscodeVideoRequest>(json).unwrap(),
        request
    );
}

#[test]
fn transcode_video_contract_helpers_pin_canonical_values_and_aliases() {
    assert_eq!(TRANSCODE_VIDEO_CONTAINER, "mkv");
    assert_eq!(TRANSCODE_VIDEO_CODEC, "hevc");
    assert_eq!(TRANSCODE_VIDEO_PROFILE, "default-hevc");

    assert!(is_supported_transcode_video_container("mkv"));
    assert!(is_supported_transcode_video_container("mp4"));
    assert!(is_supported_transcode_video_codec("hevc"));
    assert!(is_supported_transcode_video_codec("h265"));
    assert!(is_supported_transcode_video_codec("HEVC"));
    assert!(is_supported_transcode_video_codec("H265"));
    assert!(!is_supported_transcode_video_container("avi"));
    assert!(is_supported_transcode_video_codec("h264"));
}

#[test]
fn normalize_codec_token_collapses_case_and_whitespace() {
    assert_eq!(normalize_codec_token("Main 10"), "main10");
    assert_eq!(normalize_codec_token("main10"), "main10");
    assert_eq!(normalize_codec_token("  HEVC  "), "hevc");
    assert_eq!(normalize_codec_token(""), "");
}

fn observed_facts(content_hash: &str) -> ObservedFileFacts {
    ObservedFileFacts {
        size_bytes: 1234,
        content_hash: content_hash.to_owned(),
        modified_at: None,
        local_file_key: None,
    }
}

fn sample_request() -> TranscodeVideoRequest {
    TranscodeVideoRequest {
        tag: None,
        input: TranscodeVideoInput {
            path: "/library/input.mkv".to_owned(),
            expected: TranscodeVideoExpectedFacts {
                size_bytes: 1234,
                content_hash: "blake3:abc".to_owned(),
                modified_at: Some("2026-05-25T00:00:00Z".to_owned()),
                local_file_key: None,
            },
            video_codec: Some("hevc".to_owned()),
            video_pixel_format: Some("yuv420p10le".to_owned()),
        },
        output: TranscodeVideoOutput {
            staging_root: "/tmp/voom-stage".to_owned(),
            path: "/tmp/voom-stage/ticket-1/lease-1/input.hevc.mkv".to_owned(),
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

#[test]
fn request_round_trip_preserves_expected_source_video_facts() {
    let request = sample_request();

    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(value["input"]["video_codec"], "hevc");
    assert_eq!(value["input"]["video_pixel_format"], "yuv420p10le");
    assert_eq!(
        serde_json::from_value::<TranscodeVideoRequest>(value).unwrap(),
        request
    );
}

#[test]
fn supported_codecs_and_containers_are_recognized() {
    assert!(is_supported_transcode_video_codec("hevc"));
    assert!(is_supported_transcode_video_codec("H265")); // alias, case-insensitive
    assert!(is_supported_transcode_video_codec("av1"));
    assert!(is_supported_transcode_video_codec("AV1"));
    assert!(is_supported_transcode_video_codec("h264"));
    assert!(is_supported_transcode_video_container("mkv"));
    assert!(is_supported_transcode_video_container("mp4"));
    assert!(!is_supported_transcode_video_container("avi"));
}

#[test]
fn default_hevc_profile_serializes_minimal_superset() {
    let profile = TranscodeVideoProfile::default_hevc();
    let value = serde_json::to_value(&profile).unwrap();
    // Required keys present.
    assert_eq!(value["name"], "default-hevc");
    assert_eq!(value["target_codec"], "hevc");
    assert_eq!(value["encoder"], "libx265");
    assert_eq!(value["crf"], 23);
    assert_eq!(value["preset"], "medium");
    // All optional keys omitted; copy_compatible (false) omitted.
    let obj = value.as_object().unwrap();
    assert!(!obj.contains_key("tune"));
    assert!(!obj.contains_key("codec_profile"));
    assert!(!obj.contains_key("codec_level"));
    assert!(!obj.contains_key("pixel_format"));
    assert!(!obj.contains_key("max_width"));
    assert!(!obj.contains_key("max_height"));
    assert!(!obj.contains_key("copy_compatible"));
    assert_eq!(obj.len(), 5);
}

#[test]
fn request_carries_copy_video_flag_skipped_when_false() {
    let req = sample_request(); // copy_video defaults false
    let value = serde_json::to_value(&req).unwrap();
    assert!(!value.as_object().unwrap().contains_key("copy_video"));

    let mut req_copy = sample_request();
    req_copy.copy_video = true;
    let value = serde_json::to_value(&req_copy).unwrap();
    assert_eq!(value["copy_video"], true);
}

#[test]
fn profile_validates_against_its_encoder_descriptor() {
    let ok = TranscodeVideoProfile::default_hevc();
    assert!(validate_profile_against_descriptor(&ok).is_ok());

    let mut bad_codec = TranscodeVideoProfile::default_hevc();
    bad_codec.target_codec = "av1".to_owned(); // libx265 is hevc-only
    assert!(validate_profile_against_descriptor(&bad_codec).is_err());

    let mut bad_crf = TranscodeVideoProfile::default_hevc();
    bad_crf.crf = Some(60); // > 51 for libx265
    assert!(validate_profile_against_descriptor(&bad_crf).is_err());

    let mut bad_combo = TranscodeVideoProfile::default_hevc();
    bad_combo.pixel_format = Some("yuv420p10le".to_owned());
    bad_combo.codec_profile = Some("main".to_owned()); // 10-bit under 8-bit profile
    assert!(validate_profile_against_descriptor(&bad_combo).is_err());

    let mut unknown_encoder = TranscodeVideoProfile::default_hevc();
    unknown_encoder.encoder = "libx264".to_owned(); // no descriptor
    assert!(validate_profile_against_descriptor(&unknown_encoder).is_err());

    let mut bad_preset = TranscodeVideoProfile::default_hevc();
    bad_preset.preset = Some("turbofast".to_owned()); // not an x265 preset
    assert!(validate_profile_against_descriptor(&bad_preset).is_err());

    let mut bad_tune = TranscodeVideoProfile::default_hevc();
    bad_tune.tune = Some("film".to_owned()); // not an x265 tune
    assert!(validate_profile_against_descriptor(&bad_tune).is_err());

    let mut bad_level = TranscodeVideoProfile::default_hevc();
    bad_level.codec_level = Some("2.0".to_owned()); // not an x265 level
    assert!(validate_profile_against_descriptor(&bad_level).is_err());

    let mut bad_pixel_format = TranscodeVideoProfile::default_hevc();
    bad_pixel_format.pixel_format = Some("rgb24".to_owned()); // not an x265 pixel format
    assert!(validate_profile_against_descriptor(&bad_pixel_format).is_err());
}

#[test]
fn result_carries_observed_output_dimensions_and_copied_flag() {
    let json = serde_json::json!({
        "status": "transcoded",
        "provider": "ffmpeg",
        "provider_version": "ffmpeg version 7.0",
        "input_pre": {"size_bytes": 1, "content_hash": "blake3:a"},
        "input_post": {"size_bytes": 1, "content_hash": "blake3:a"},
        "output": {"size_bytes": 2, "content_hash": "blake3:b"},
        "output_container": "mp4",
        "output_video_codec": "av1",
        "output_width": 1920,
        "output_height": 1080,
        "output_pixel_format": "yuv420p",
        "copied_video": false
    });
    let result: TranscodeVideoResult = serde_json::from_value(json).unwrap();
    let TranscodeVideoResult::Transcoded(result) = result else {
        unreachable!("the status is `transcoded`");
    };
    assert_eq!(result.output_width, 1920);
    assert_eq!(result.output_height, 1080);
    assert_eq!(result.output_pixel_format, "yuv420p");
    assert!(!result.copied_video);
}

#[test]
fn a_kept_original_states_its_reason_and_numbers_and_names_no_output() {
    let json = serde_json::json!({
        "status": "original_kept",
        "provider": "ffmpeg",
        "provider_version": "ffmpeg version 7.0",
        "input_pre": {"size_bytes": 1, "content_hash": "blake3:a"},
        "input_post": {"size_bytes": 1, "content_hash": "blake3:a"},
        "kept": {
            "reason": "over_size_limit",
            "source_bytes": 1000,
            "result_bytes": 1200,
            "max_size_percent": 100
        }
    });
    let result: TranscodeVideoResult = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&result).unwrap(), json);
    let TranscodeVideoResult::OriginalKept(kept) = result else {
        unreachable!("the status is `original_kept`");
    };
    assert_eq!(
        kept.kept.to_string(),
        "the new file had 1200 bytes and the original 1000; the limit is 100 %"
    );

    let mut with_output = json;
    with_output["output"] = serde_json::json!({"size_bytes": 2, "content_hash": "blake3:b"});
    let error = serde_json::from_value::<TranscodeVideoResult>(with_output).unwrap_err();
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[test]
fn each_reason_for_a_kept_original_states_its_numbers() {
    let missed = |wanted_worst_scenes| {
        OriginalKeptReason::MissedTarget(MissedTarget {
            average: Score(9012),
            wanted_average: 94,
            worst_scenes: Score(8001),
            wanted_worst_scenes,
        })
    };
    for (reason, text) in [
        (
            OriginalKeptReason::EstimateOverSizeLimit(EstimateOverSizeLimit {
                source_bytes: 1000,
                estimated_bytes: 990,
                max_size_percent: 80,
            }),
            "the new file would have had about 990 bytes and the original has 1000; the limit is \
             80 %",
        ),
        (
            OriginalKeptReason::TargetOutOfReach(TargetOutOfReach {
                best_average: Score(8731),
                wanted_average: 94,
            }),
            "no setting reached the wanted average of 94; the best was 87.31",
        ),
        (
            missed(Some(88)),
            "the new file scored 90.12 of the wanted 94 on average and 80.01 of the wanted 88 in \
             its worst scenes",
        ),
        (
            missed(None),
            "the new file scored 90.12 of the wanted 94 on average and 80.01 in its worst scenes",
        ),
        (
            OriginalKeptReason::NotFilm(FilmCheck {
                moving_groups: 143,
                film_groups: 2,
            }),
            "the video is not clearly film: of 143 groups of five frames with enough motion, 2 \
             have the repeated frame of film; film needs 75 % of at least 50",
        ),
    ] {
        assert_eq!(reason.to_string(), text);
        let json = serde_json::to_value(&reason).unwrap();
        assert_eq!(
            serde_json::from_value::<OriginalKeptReason>(json).unwrap(),
            reason
        );
    }
}

#[test]
fn film_needs_enough_motion_and_repeats_in_three_groups_of_four() {
    for (moving_groups, film_groups, film) in [
        (0, 0, false),
        (49, 49, false),
        (50, 50, true),
        (100, 75, true),
        (100, 74, false),
    ] {
        let check = FilmCheck {
            moving_groups,
            film_groups,
        };
        assert_eq!(check.is_film(), film, "{check:?}");
    }
}
