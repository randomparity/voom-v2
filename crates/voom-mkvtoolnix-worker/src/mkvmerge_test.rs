use voom_worker_protocol::{
    RemuxExpectedFacts, RemuxInput, RemuxOutput, RemuxRequest, RemuxSelection, RemuxStreamRef,
    RemuxTrackGroup,
};

use super::*;

#[test]
fn audio_head_reorders_only_audio_slots() {
    let mapping = track_mapping_from_identify(&serde_json::json!({"tracks": [
        {"id": 0, "type": "video", "properties": {"number": 1}},
        {"id": 1, "type": "audio", "properties": {"number": 2}},
        {"id": 2, "type": "subtitles", "properties": {"number": 3}},
        {"id": 3, "type": "audio", "properties": {"number": 4}}
    ]}))
    .unwrap();
    let mut selection = base_selection((0..4).map(stream).collect());
    selection.audio_head_stream = Some(stream(3));
    let order = ordered_keep_streams(&selection, &mapping).unwrap();
    assert_eq!(
        order
            .iter()
            .map(|s| s.provider_stream_index)
            .collect::<Vec<_>>(),
        [0, 3, 2, 1]
    );
    selection.head_streams = vec![stream(3)];
    assert!(
        ordered_keep_streams(&selection, &mapping).is_err(),
        "head modes cannot silently override each other"
    );
    selection.audio_head_stream = None;
    assert_eq!(
        ordered_keep_streams(&selection, &mapping).unwrap()[0].provider_stream_index,
        3,
        "global heads retain their ordinary behavior"
    );
    selection.head_streams.clear();
    selection.audio_head_stream = Some(stream(0));
    assert!(
        ordered_keep_streams(&selection, &mapping).is_err(),
        "audio placement cannot move a video track"
    );
}

#[test]
fn maps_snapshot_provider_indexes_to_mkvmerge_track_ids() {
    let identify = serde_json::json!({
        "tracks": [
            {"id": 7, "type": "video", "properties": {"number": 1}},
            {"id": 12, "type": "audio", "properties": {"number": 2}},
            {"id": 14, "type": "subtitles", "properties": {"number": 3}}
        ]
    });

    let mapping = track_mapping_from_identify(&identify).unwrap();

    assert_eq!(mapping.mkvmerge_track_id_for_provider_index(0), Some(7));
    assert_eq!(mapping.mkvmerge_track_id_for_provider_index(1), Some(12));
    assert_eq!(mapping.mkvmerge_track_id_for_provider_index(2), Some(14));
}

#[test]
fn maps_top_level_attachments_after_ordinary_tracks() {
    let identify = serde_json::json!({
        "tracks": [
            {"id": 7, "type": "video", "properties": {"number": 1}},
            {"id": 12, "type": "audio", "properties": {"number": 2}}
        ],
        "attachments": [
            {
                "id": 3,
                "file_name": "OpenSans.ttf",
                "content_type": "font/ttf",
                "size": 26
            }
        ]
    });

    let mapping = track_mapping_from_identify(&identify).unwrap();
    let attachment = mapping.track_for_provider_index(2).unwrap();

    assert_eq!(attachment.id, 3);
    assert_eq!(attachment.kind, MkvmergeTrackKind::Attachment);
}

#[test]
fn identify_rejects_attachment_without_structured_identity_facts() {
    let identify = serde_json::json!({
        "tracks": [{"id": 7, "type": "video", "properties": {"number": 1}}],
        "attachments": [{"id": 3, "file_name": "OpenSans.ttf"}]
    });

    let err = track_mapping_from_identify(&identify).unwrap_err();

    assert!(
        err.to_string().contains("attachment missing content_type"),
        "{err}"
    );
}

#[test]
fn identify_rejects_attachment_entries_inside_tracks() {
    let identify = serde_json::json!({
        "tracks": [{
            "id": 3,
            "type": "attachments",
            "properties": {"number": 1}
        }]
    });

    let err = track_mapping_from_identify(&identify).unwrap_err();

    assert!(
        err.to_string()
            .contains("attachments must use the top-level attachments array"),
        "{err}"
    );
}

#[test]
fn track_fingerprint_ignores_remux_changed_fields() {
    let before = serde_json::json!({
        "tracks": [
            {"id": 12, "type": "audio", "properties": {
                "default_track": false,
                "language": "eng",
                "number": 2
            }}
        ]
    });
    let after = serde_json::json!({
        "tracks": [
            {"id": 21, "type": "audio", "properties": {
                "default_track": true,
                "language": "eng",
                "number": 1
            }}
        ]
    });

    let before_mapping = track_mapping_from_identify(&before).unwrap();
    let before = before_mapping.track_for_provider_index(0).unwrap();
    let after_mapping = track_mapping_from_identify(&after).unwrap();
    let after = after_mapping.track_for_provider_index(0).unwrap();

    assert_eq!(before.fingerprint, after.fingerprint);
}

#[test]
fn track_fingerprint_treats_omitted_and_false_dispositions_as_equivalent() {
    let omitted = serde_json::json!({
        "id": 1,
        "type": "audio",
        "properties": {"language": "eng"}
    });
    let explicit = serde_json::json!({
        "id": 2,
        "type": "audio",
        "properties": {
            "language": "eng",
            "flag_commentary": false,
            "forced_track": false
        }
    });

    assert_eq!(
        MkvmergeTrackFingerprint::from_identify(&omitted),
        MkvmergeTrackFingerprint::from_identify(&explicit)
    );
}

#[test]
fn track_fingerprint_ignores_forced_disposition_mutations() {
    let unforced = serde_json::json!({
        "id": 1,
        "type": "subtitles",
        "properties": {"language": "eng", "forced_track": false}
    });
    let forced = serde_json::json!({
        "id": 2,
        "type": "subtitles",
        "properties": {"language": "eng", "forced_track": true}
    });

    assert_eq!(
        MkvmergeTrackFingerprint::from_identify(&unforced),
        MkvmergeTrackFingerprint::from_identify(&forced)
    );
}

#[test]
fn track_fingerprint_distinguishes_same_kind_languages() {
    let identify = serde_json::json!({
        "tracks": [
            {"id": 12, "type": "audio", "properties": {"language": "eng", "number": 2}},
            {"id": 13, "type": "audio", "properties": {"language": "spa", "number": 3}}
        ]
    });

    let mapping = track_mapping_from_identify(&identify).unwrap();
    let english = mapping.track_for_provider_index(0).unwrap();
    let spanish = mapping.track_for_provider_index(1).unwrap();

    assert_ne!(english.fingerprint, spanish.fingerprint);
}

#[test]
fn track_fingerprint_distinguishes_commentary_disposition() {
    let main = serde_json::json!({
        "id": 1,
        "type": "audio",
        "properties": {"language": "eng", "flag_commentary": false}
    });
    let commentary = serde_json::json!({
        "id": 2,
        "type": "audio",
        "properties": {"language": "eng", "flag_commentary": true}
    });

    assert_ne!(
        MkvmergeTrackFingerprint::from_identify(&main),
        MkvmergeTrackFingerprint::from_identify(&commentary)
    );
}

#[test]
fn attachment_fingerprint_accepts_font_mime_canonicalization() {
    let legacy = serde_json::json!({
        "file_name": "OpenSans.ttf",
        "content_type": "application/x-truetype-font",
        "size": 26
    });
    let registered = serde_json::json!({
        "file_name": "OpenSans.ttf",
        "content_type": "font/ttf",
        "size": 26
    });

    assert_eq!(
        MkvmergeTrackFingerprint::from_attachment(&legacy).unwrap(),
        MkvmergeTrackFingerprint::from_attachment(&registered).unwrap()
    );
}

#[test]
fn attachment_fingerprint_distinguishes_non_font_mime_types() {
    let binary = serde_json::json!({
        "file_name": "payload.bin",
        "content_type": "application/octet-stream",
        "size": 26
    });
    let image = serde_json::json!({
        "file_name": "payload.bin",
        "content_type": "image/png",
        "size": 26
    });

    assert_ne!(
        MkvmergeTrackFingerprint::from_attachment(&binary).unwrap(),
        MkvmergeTrackFingerprint::from_attachment(&image).unwrap()
    );
}

#[test]
fn reads_real_mkvmerge_container_type_string() {
    let identify = serde_json::json!({
        "container": {
            "properties": {
                "container_type": 17
            },
            "type": "Matroska"
        },
        "tracks": []
    });

    assert_eq!(identify_container_type(&identify), "Matroska");
}

#[test]
fn build_args_rejects_missing_track_mapping() {
    let request = RemuxRequest {
        tag: None,
        input: RemuxInput {
            path: "/tmp/input.mp4".to_owned(),
            expected: RemuxExpectedFacts {
                size_bytes: 1,
                content_hash: "blake3:abc".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
        },
        output: RemuxOutput {
            staging_root: "/tmp/stage".to_owned(),
            path: "/tmp/stage/out.mkv".to_owned(),
            container: "mkv".to_owned(),
            overwrite: false,
        },
        selection: RemuxSelection {
            source_streams: vec![],
            audio_head_stream: None,
            keep_streams: vec![RemuxStreamRef {
                snapshot_stream_id: "stream-0".to_owned(),
                provider_stream_index: 0,
            }],
            default_streams: vec![],
            clear_default_streams: vec![],
            track_order: vec![RemuxTrackGroup::Video],
            head_streams: vec![],
            forced_streams: vec![],
            clear_forced_streams: vec![],
        },
    };
    let mapping = MkvmergeTrackMapping::from_pairs([(1, 7)]);

    let err = build_mkvmerge_args(&request, &mapping, None).unwrap_err();

    assert!(err.to_string().contains("missing mkvmerge track id"));
}

#[test]
fn build_args_disable_unselected_audio_subtitles_and_attachments() {
    let request = RemuxRequest {
        tag: None,
        input: RemuxInput {
            path: "/tmp/input.mp4".to_owned(),
            expected: RemuxExpectedFacts {
                size_bytes: 1,
                content_hash: "blake3:abc".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
        },
        output: RemuxOutput {
            staging_root: "/tmp/stage".to_owned(),
            path: "/tmp/stage/out.mkv".to_owned(),
            container: "mkv".to_owned(),
            overwrite: false,
        },
        selection: RemuxSelection {
            source_streams: vec![],
            audio_head_stream: None,
            keep_streams: vec![RemuxStreamRef {
                snapshot_stream_id: "stream-0".to_owned(),
                provider_stream_index: 0,
            }],
            default_streams: vec![],
            clear_default_streams: vec![],
            track_order: vec![RemuxTrackGroup::Video],
            head_streams: vec![],
            forced_streams: vec![],
            clear_forced_streams: vec![],
        },
    };
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7)]);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    assert!(args.contains(&"--no-audio".to_owned()));
    assert!(args.contains(&"--no-subtitles".to_owned()));
    assert!(args.contains(&"--no-attachments".to_owned()));
}

#[test]
fn build_args_selects_attachments_without_putting_them_in_track_order() {
    let identify = serde_json::json!({
        "tracks": [
            {"id": 7, "type": "video", "properties": {"number": 1}},
            {"id": 12, "type": "audio", "properties": {"number": 2}}
        ],
        "attachments": [
            {
                "id": 3,
                "file_name": "OpenSans.ttf",
                "content_type": "font/ttf",
                "size": 26
            },
            {
                "id": 5,
                "file_name": "cover.jpg",
                "content_type": "image/jpeg",
                "size": 42
            }
        ]
    });
    let mapping = track_mapping_from_identify(&identify).unwrap();
    let mut selection = base_selection(vec![stream(0), stream(1), stream(2)]);
    selection.track_order = vec![RemuxTrackGroup::Video, RemuxTrackGroup::Audio];
    let request = remux_request(selection);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    assert_eq!(first_arg_value(&args, "--attachments"), Some("3"));
    assert!(!args.contains(&"--no-attachments".to_owned()));
    assert_eq!(first_arg_value(&args, "--track-order"), Some("0:7,0:12"));
}

#[test]
fn build_args_rejects_attachment_in_track_only_selection_fields() {
    let identify = serde_json::json!({
        "tracks": [
            {"id": 7, "type": "video", "properties": {"number": 1}},
            {"id": 12, "type": "audio", "properties": {"number": 2}}
        ],
        "attachments": [{
            "id": 3,
            "file_name": "OpenSans.ttf",
            "content_type": "font/ttf",
            "size": 26
        }]
    });
    let mapping = track_mapping_from_identify(&identify).unwrap();
    let mut selection = base_selection(vec![stream(0), stream(1), stream(2)]);
    selection.default_streams = vec![stream(2)];
    let request = remux_request(selection);

    let err = build_mkvmerge_args(&request, &mapping, None).unwrap_err();

    assert!(
        err.to_string()
            .contains("default_streams cannot contain attachments"),
        "{err}"
    );
}

#[test]
fn build_args_omits_attachment_from_provider_track_order() {
    let request = remux_request(base_selection(vec![stream(0)]));
    let mut request = request;
    request.selection.track_order = vec![RemuxTrackGroup::Video, RemuxTrackGroup::Attachment];
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7)]);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    assert_eq!(first_arg_value(&args, "--track-order"), Some("0:7"));
}

#[test]
fn build_args_pins_source_order_when_no_reorder_was_requested() {
    let identify = serde_json::json!({
        "tracks": [
            {"id": 12, "type": "audio", "properties": {"number": 1}},
            {"id": 7, "type": "video", "properties": {"number": 2}}
        ]
    });
    let mapping = track_mapping_from_identify(&identify).unwrap();
    let request = remux_request(base_selection(vec![stream(0), stream(1)]));

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    assert_eq!(first_arg_value(&args, "--track-order"), Some("0:12,0:7"));
}

fn track_name_args(audio_names: [Option<&str>; 2], keep: &[u32]) -> Vec<String> {
    let audio = |id: u64, name: Option<&str>| {
        let mut track = serde_json::json!({"id": id, "type": "audio", "properties": {}});
        if let Some(name) = name {
            track["properties"]["track_name"] = name.into();
        }
        track
    };
    let mapping = track_mapping_from_identify(&serde_json::json!({
        "tracks": [
            {"id": 0, "type": "video", "properties": {}},
            audio(1, audio_names[0]),
            audio(2, audio_names[1])
        ],
        "attachments": [
            {"id": 1, "file_name": "a.ttf", "content_type": "font/ttf", "size": 26}
        ]
    }))
    .unwrap();
    let request = remux_request(base_selection(keep.iter().copied().map(stream).collect()));
    build_mkvmerge_args(&request, &mapping, None)
        .unwrap()
        .windows(2)
        .filter(|pair| pair[0] == "--track-name")
        .map(|pair| pair[1].clone())
        .collect()
}

#[test]
fn an_unnamed_track_beside_a_named_one_gets_an_empty_name() {
    assert_eq!(
        track_name_args([Some("Main"), None], &[0, 1, 2, 3]),
        ["0:", "2:"]
    );
    assert_eq!(
        track_name_args([Some("Main"), None], &[0, 2]),
        ["0:", "2:"],
        "a name of a track that is left out must not move either"
    );
}

#[test]
fn a_named_track_keeps_its_name_and_a_source_without_names_needs_nothing() {
    assert!(track_name_args([None, None], &[0, 1, 2, 3]).is_empty());
    assert_eq!(
        track_name_args([Some("Main"), Some("Other")], &[0, 1, 2]),
        ["0:"]
    );
}

fn stream(provider_stream_index: u32) -> RemuxStreamRef {
    RemuxStreamRef {
        snapshot_stream_id: format!("stream-{provider_stream_index}"),
        provider_stream_index,
    }
}

fn remux_request(selection: RemuxSelection) -> RemuxRequest {
    RemuxRequest {
        tag: None,
        input: RemuxInput {
            path: "/tmp/input.mkv".to_owned(),
            expected: RemuxExpectedFacts {
                size_bytes: 1,
                content_hash: "blake3:abc".to_owned(),
                modified_at: None,
                local_file_key: None,
            },
        },
        output: RemuxOutput {
            staging_root: "/tmp/stage".to_owned(),
            path: "/tmp/stage/out.mkv".to_owned(),
            container: "mkv".to_owned(),
            overwrite: false,
        },
        selection,
    }
}

fn base_selection(keep: Vec<RemuxStreamRef>) -> RemuxSelection {
    RemuxSelection {
        source_streams: vec![],
        audio_head_stream: None,
        keep_streams: keep,
        default_streams: vec![],
        clear_default_streams: vec![],
        track_order: vec![],
        head_streams: vec![],
        forced_streams: vec![],
        clear_forced_streams: vec![],
    }
}

fn flag_pair(args: &[String], flag: &str, value: &str) -> bool {
    args.windows(2).any(|w| w[0] == flag && w[1] == value)
}

fn first_arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

#[test]
fn build_args_emits_forced_track_flags_for_set_and_clear() {
    let mut selection = base_selection(vec![stream(0), stream(1), stream(2)]);
    selection.forced_streams = vec![stream(1)];
    selection.clear_forced_streams = vec![stream(2)];
    let request = remux_request(selection);
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7), (1, 12), (2, 14)]);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    assert!(
        flag_pair(&args, "--forced-display-flag", "12:1"),
        "forced set flag missing: {args:?}"
    );
    assert!(
        flag_pair(&args, "--forced-display-flag", "14:0"),
        "forced clear flag missing: {args:?}"
    );
}

#[test]
fn build_args_emits_only_explicit_default_set_and_clear_flags() {
    let mut selection = base_selection(vec![stream(0), stream(1), stream(2)]);
    selection.default_streams = vec![stream(1)];
    selection.clear_default_streams = vec![stream(0)];
    let request = remux_request(selection);
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7), (1, 12), (2, 14)]);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    assert!(flag_pair(&args, "--default-track-flag", "7:0"));
    assert!(flag_pair(&args, "--default-track-flag", "12:1"));
    assert!(
        !args
            .windows(2)
            .any(|pair| { pair[0] == "--default-track-flag" && pair[1].starts_with("14:") })
    );
}

#[test]
fn build_args_forced_set_wins_over_clear_on_collision() {
    let mut selection = base_selection(vec![stream(0), stream(1)]);
    selection.forced_streams = vec![stream(1)];
    selection.clear_forced_streams = vec![stream(1)];
    let request = remux_request(selection);
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7), (1, 12)]);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    assert!(flag_pair(&args, "--forced-display-flag", "12:1"));
    assert!(
        !flag_pair(&args, "--forced-display-flag", "12:0"),
        "clear must not fire when the same id is set forced: {args:?}"
    );
}

#[test]
fn build_args_missing_forced_stream_mapping_errors() {
    let mut selection = base_selection(vec![stream(0)]);
    selection.forced_streams = vec![stream(9)];
    let request = remux_request(selection);
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7)]);

    let err = build_mkvmerge_args(&request, &mapping, None).unwrap_err();

    assert!(err.to_string().contains("missing mkvmerge track id"));
}

#[test]
fn build_args_pins_head_stream_first_in_track_order() {
    let mut selection = base_selection(vec![stream(0), stream(1), stream(2)]);
    selection.head_streams = vec![stream(2)];
    let request = remux_request(selection);
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7), (1, 12), (2, 14)]);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    let order = first_arg_value(&args, "--track-order").unwrap();
    assert!(
        order.starts_with("0:14"),
        "head stream not pinned first: {order}"
    );
}

#[test]
fn build_args_head_stream_precedes_group_order() {
    let mut selection = base_selection(vec![stream(0), stream(1), stream(2)]);
    selection.head_streams = vec![stream(2)];
    selection.track_order = vec![RemuxTrackGroup::Video];
    let request = remux_request(selection);
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7), (1, 12), (2, 14)]);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    let order = first_arg_value(&args, "--track-order").unwrap();
    assert_eq!(order, "0:14,0:7,0:12");
}

#[test]
fn build_args_rejects_head_stream_not_kept() {
    let mut selection = base_selection(vec![stream(0)]);
    selection.head_streams = vec![stream(1)];
    let request = remux_request(selection);
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 7), (1, 12)]);

    let err = build_mkvmerge_args(&request, &mapping, None).unwrap_err();

    assert!(err.to_string().contains("head_streams must be a subset"));
}

#[test]
fn build_args_uses_provider_index_order_for_group_remainder() {
    let identify = serde_json::json!({
        "tracks": [
            {"id": 7, "type": "video", "properties": {"number": 1}},
            {"id": 12, "type": "audio", "properties": {"number": 2}},
            {"id": 14, "type": "subtitles", "properties": {"number": 3}}
        ]
    });
    let mapping = track_mapping_from_identify(&identify).unwrap();
    let mut selection = base_selection(vec![stream(2), stream(0), stream(1)]);
    selection.track_order = vec![RemuxTrackGroup::Video];
    let request = remux_request(selection);

    let args = build_mkvmerge_args(&request, &mapping, None).unwrap();

    assert_eq!(
        first_arg_value(&args, "--track-order"),
        Some("0:7,0:12,0:14")
    );
}

const NON_ASCII_CHILD_ROOT: &str = "VOOM_TEST_NON_ASCII_CHILD_ROOT";
const NON_ASCII_CHILD_MKVMERGE: &str = "VOOM_TEST_NON_ASCII_CHILD_MKVMERGE";
const NON_ASCII_TRACK_NAME: &str = "Director’s cut";

/// The node agent starts workers with a cleared environment. mkvmerge without a UTF-8 locale
/// truncates identify JSON at the first non-ASCII character (still exiting 0) and cannot open
/// non-ASCII paths, so this test re-runs itself with `env_clear()` against the real mkvmerge.
#[test]
fn non_ascii_track_name_and_paths_survive_cleared_environment() {
    if let Some(root) = std::env::var_os(NON_ASCII_CHILD_ROOT) {
        let mkvmerge = std::env::var_os(NON_ASCII_CHILD_MKVMERGE).unwrap();
        identify_and_remux_non_ascii_fixture(Path::new(&root), Path::new(&mkvmerge));
        return;
    }
    let mkvmerge = mkvmerge_on_path();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    write_non_ascii_fixture(&root, &mkvmerge);

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mkvmerge::tests::non_ascii_track_name_and_paths_survive_cleared_environment",
            "--nocapture",
        ])
        .env_clear()
        // Coverage runs need the profile path; it carries no locale.
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|value| ("LLVM_PROFILE_FILE", value)))
        .env(NON_ASCII_CHILD_ROOT, &root)
        .env(NON_ASCII_CHILD_MKVMERGE, &mkvmerge)
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stdout.contains("1 passed"), "child ran no test: {stdout}");
}

fn identify_and_remux_non_ascii_fixture(root: &Path, mkvmerge: &Path) {
    let config = MkvmergeConfig::new(
        mkvmerge.to_owned(),
        "mkvmerge (real)".to_owned(),
        Duration::from_mins(1),
    );
    let non_ascii_dir = root.join("dír é");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for input in [root.join("ascii.mkv"), non_ascii_dir.join("ïnput.mkv")] {
            let identify = identify_json(&config, &input).await.unwrap();
            assert_eq!(subtitle_track_name(&identify), NON_ASCII_TRACK_NAME);
        }
        let input = non_ascii_dir.join("ïnput.mkv");
        let output = non_ascii_dir.join("öutput.mkv");
        let identify = identify_json(&config, &input).await.unwrap();
        let mapping = track_mapping_from_identify(&identify).unwrap();
        let mut request = remux_request(base_selection(vec![stream(0)]));
        request.input.path = input.to_string_lossy().into_owned();
        request.output.path = output.to_string_lossy().into_owned();
        request.output.staging_root = non_ascii_dir.to_string_lossy().into_owned();
        request.tag = Some(ConversionTag {
            policy: Some("movies v3".to_owned()),
            record: 7,
            source_encoder: Some("a <b> & c".to_owned()),
        });
        run_mkvmerge_remux(&config, &request, &mapping)
            .await
            .unwrap();
        let remuxed = identify_json(&config, &output).await.unwrap();
        assert_eq!(subtitle_track_name(&remuxed), NON_ASCII_TRACK_NAME);
        assert_eq!(
            remuxed["global_tags"],
            serde_json::json!([{"num_entries": 4}])
        );
        let left = std::fs::read_dir(&non_ascii_dir).unwrap();
        assert!(
            left.filter_map(Result::ok)
                .all(|entry| !entry.file_name().to_string_lossy().contains("voom-tag")),
            "the tag file must be gone"
        );
    });
}

fn subtitle_track_name(identify: &Value) -> &str {
    identify
        .pointer("/tracks/0/properties/track_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Builds the fixture through a JSON option file, which mkvmerge always reads as UTF-8, so the
/// fixture does not depend on the test host's locale.
fn write_non_ascii_fixture(root: &Path, mkvmerge: &Path) {
    let subtitle = root.join("subtitle.srt");
    std::fs::write(&subtitle, "1\n00:00:00,000 --> 00:00:00,400\nfixture\n").unwrap();
    let fixture = root.join("ascii.mkv");
    let options = serde_json::json!([
        "--output",
        fixture,
        "--track-name",
        format!("0:{NON_ASCII_TRACK_NAME}"),
        subtitle,
    ]);
    let options_path = root.join("options.json");
    std::fs::write(&options_path, options.to_string()).unwrap();
    let status = std::process::Command::new(mkvmerge)
        .arg(format!("@{}", options_path.display()))
        .status()
        .unwrap();
    assert!(status.success(), "mkvmerge could not build the fixture");
    let non_ascii_dir = root.join("dír é");
    std::fs::create_dir(&non_ascii_dir).unwrap();
    std::fs::copy(&fixture, non_ascii_dir.join("ïnput.mkv")).unwrap();
}

fn mkvmerge_on_path() -> std::path::PathBuf {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&paths)
        .map(|dir| dir.join("mkvmerge"))
        .find(|path| path.is_file());
    assert!(
        found.is_some(),
        "required test dependency mkvmerge is missing from PATH"
    );
    found.unwrap()
}

#[tokio::test]
async fn identify_names_locale_cause_and_action_for_truncated_json() {
    let temp = tempfile::tempdir().unwrap();
    let command = temp.path().join("mkvmerge");
    voom_test_support::executable::write_executable(
        &command,
        "#!/bin/sh\nprintf '%s' '{\"tracks\": [{\"properties\": {\"track_name\": \"Director'\n",
    )
    .unwrap();
    let config = MkvmergeConfig::new(
        command.clone(),
        "mkvmerge (stub)".to_owned(),
        Duration::from_secs(5),
    );

    let err = identify_tracks(&config, Path::new("input.mkv"))
        .await
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("invalid identify JSON (51 bytes, exit 0)"),
        "{err}"
    );
    assert!(err.contains("LC_ALL=C.UTF-8"), "{err}");
    assert!(
        err.contains(&format!(
            "make a UTF-8 locale usable by {}",
            command.display()
        )),
        "{err}"
    );
}

#[tokio::test]
async fn remux_runs_mkvmerge_with_utf8_locale() {
    let temp = tempfile::tempdir().unwrap();
    let command = temp.path().join("mkvmerge");
    voom_test_support::executable::write_executable(
        &command,
        "#!/bin/sh\n[ \"$LC_ALL\" = C.UTF-8 ] || { echo \"LC_ALL=$LC_ALL\" >&2; exit 3; }\n",
    )
    .unwrap();
    let config = MkvmergeConfig::new(
        command,
        "mkvmerge (stub)".to_owned(),
        Duration::from_secs(5),
    );
    let mapping = track_mapping_from_identify(&serde_json::json!({"tracks": [
        {"id": 0, "type": "subtitles", "properties": {}}
    ]}))
    .unwrap();
    let request = remux_request(base_selection(vec![stream(0)]));

    run_mkvmerge_remux(&config, &request, &mapping)
        .await
        .unwrap();
}

#[tokio::test]
async fn option_like_identify_path_is_rejected_before_spawn() {
    let temp = tempfile::tempdir().unwrap();
    let config = MkvmergeConfig::new(
        temp.path().join("missing-mkvmerge"),
        "test".to_owned(),
        Duration::from_secs(5),
    );
    for path in ["-clip.mkv", "-"] {
        let err = identify_tracks(&config, Path::new(path)).await.unwrap_err();
        assert!(matches!(err, MkvtoolnixError::ConfigInvalid(_)), "{err}");
    }
    for path in ["clip.mkv", "./-clip.mkv", "/media/-clip.mkv"] {
        let err = identify_tracks(&config, Path::new(path)).await.unwrap_err();
        assert!(matches!(err, MkvtoolnixError::IdentifyFailed(_)), "{err}");
    }
}

#[tokio::test]
async fn option_like_remux_paths_are_rejected_before_spawn() {
    let temp = tempfile::tempdir().unwrap();
    let config = MkvmergeConfig::new(
        temp.path().join("missing-mkvmerge"),
        "test".to_owned(),
        Duration::from_secs(5),
    );
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 0)]);
    for field in ["input_path", "output_path"] {
        let mut request = remux_request(base_selection(vec![stream(0)]));
        if field == "input_path" {
            request.input.path = "-clip.mkv".to_owned();
        } else {
            request.output.path = "-clip.mkv".to_owned();
        }
        let err = run_mkvmerge_remux(&config, &request, &mapping)
            .await
            .unwrap_err();
        assert!(matches!(err, MkvtoolnixError::ConfigInvalid(_)), "{err}");
        assert!(err.to_string().contains(field), "{err}");
    }
}

#[test]
fn non_option_like_remux_paths_preserve_arguments() {
    let mapping = MkvmergeTrackMapping::from_pairs([(0, 0)]);
    for (input, output) in [
        ("input.mkv", "output.mkv"),
        ("./-input.mkv", "./-output.mkv"),
        ("/media/-input.mkv", "/media/-output.mkv"),
    ] {
        let mut request = remux_request(base_selection(vec![stream(0)]));
        request.input.path = input.to_owned();
        request.output.path = output.to_owned();
        let args = build_mkvmerge_args(&request, &mapping, None).unwrap();
        assert_eq!(args.last().map(String::as_str), Some(input));
        assert_eq!(args[1], output);
    }
}

/// Issue #1413: the indexes of the scan could mean another track of the same kind.
#[test]
fn only_a_program_stream_with_tracks_of_one_kind_has_an_uncertain_order() {
    let uncertain = |container: u64, kinds: &[&str]| {
        let tracks: Vec<_> = kinds
            .iter()
            .enumerate()
            .map(|(id, kind)| serde_json::json!({"id": id, "type": kind}))
            .collect();
        let identify = serde_json::json!({
            "container": {"properties": {"container_type": container}},
            "tracks": tracks,
        });
        track_mapping_from_identify(&identify)
            .unwrap()
            .has_uncertain_order()
    };
    let two = ["video", "audio", "subtitles", "audio"];
    assert!(uncertain(21, &two));
    assert!(!uncertain(21, &two[..3]));
    let transport_stream = 22;
    assert!(!uncertain(transport_stream, &two));
}
