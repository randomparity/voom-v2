use std::collections::BTreeMap;

use voom_core::MediaSnapshotId;
use voom_policy::{
    ComparisonOp, CompiledCondition, CompiledOperation, CompiledPhase, CompiledPolicy,
    CompiledRule, CompiledRunIf, CompiledValue, DefaultStrategy, DiagnosticCode, DiagnosticStage,
    MediaSnapshotInput, PolicyDiagnostic, PolicyInputSetDraft, PolicyInputSourceKind,
    RuleMatchMode, RunIfTrigger, SourceLocation, SourceSpan, TargetKind, TargetRef, TrackFilter,
    TrackTarget,
};

use crate::{
    DependencyKind, NodeStatus, PlanGenerationError, PlanOperationKind, PlanningContext,
    PlanningDiagnosticCode, PlanningDiagnosticSeverity, PlanningRequest, generate_plan, plan_phase,
};

use super::{ConditionEval, evaluate_condition};

fn compatibility_snapshot() -> MediaSnapshotInput {
    let mut source = audio_stream(2, "flac", "eng", Some(false));
    source["channels"] = serde_json::json!(2);
    source["channel_layout"] = serde_json::json!("stereo");
    let mut snapshot = snapshot_with_audio_streams(Some("mkv"), &[source]);
    snapshot.existing_media_snapshot_id = Some(MediaSnapshotId(77));
    snapshot
}

#[test]
fn ensure_compatibility_plans_one_companion() {
    let op = CompiledOperation::EnsureAudioCompatibility(
        voom_policy::compiled::CompiledEnsureAudioCompatibilityOperation {},
    );
    let plan = generate_plan(request(policy(op.clone()), compatibility_snapshot())).unwrap();
    let node = &plan.nodes[0];
    assert_eq!(node.status, NodeStatus::Planned);
    assert_eq!(node.operation_payload["type"], "ensure_audio_compatibility");
    assert_eq!(node.operation_payload["target_channels"], 2);
    assert_eq!(
        node.operation_payload["compatibility"]["retained_streams"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        node.operation_payload["companions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        crate::planner::audio::AudioOperationPayload::try_from_execution_value(
            &node.operation_payload
        )
        .is_ok()
    );
    let mut compatible = compatibility_snapshot();
    compatible.stream_summary["streams"][1]["codec_name"] = serde_json::json!("aac");
    assert_eq!(
        generate_plan(request(policy(op), compatible))
            .unwrap()
            .nodes[0]
            .status,
        NodeStatus::NoOp
    );
}

#[test]
fn place_compatibility_requires_and_places_resolved_identity() {
    let op = CompiledOperation::PlaceAudioCompatibility(
        voom_policy::compiled::CompiledPlaceAudioCompatibilityOperation {},
    );
    let missing = generate_plan(request(policy(op.clone()), compatibility_snapshot())).unwrap();
    assert_eq!(missing.nodes[0].status, NodeStatus::Blocked);
    let mut snapshot = compatibility_snapshot();
    let source_id = snapshot.stream_summary["streams"][1]["id"].clone();
    snapshot.stream_summary["streams"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "derived", "index": 3, "kind": "audio", "codec_name": "aac",
            "language": "eng", "channels": 2, "channel_layout": "stereo",
            "compatibility_source_snapshot_stream_id": source_id,
            "disposition": {"commentary": false, "default": false, "forced": false}
        }));
    let plan = generate_plan(request(policy(op.clone()), snapshot.clone())).unwrap();
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    let payload = &plan.nodes[0].operation_payload;
    assert_eq!(payload["audio_head_snapshot_stream_id"], "derived");
    assert!(payload.get("head_snapshot_stream_id").is_none());
    assert_eq!(payload["track_order"], serde_json::json!([]));
    snapshot.stream_summary["streams"][1]["index"] = serde_json::json!(3);
    snapshot.stream_summary["streams"][2]["index"] = serde_json::json!(2);
    snapshot.stream_summary["streams"][2]["disposition"]["default"] = serde_json::json!(true);
    assert_eq!(
        generate_plan(request(policy(op), snapshot)).unwrap().nodes[0].status,
        NodeStatus::NoOp
    );
}

fn policy(operation: CompiledOperation) -> CompiledPolicy {
    compiled_policy_with_ops(vec![operation])
}

fn compiled_policy_with_ops(operations: Vec<CompiledOperation>) -> CompiledPolicy {
    CompiledPolicy {
        policy_name: "container metadata".to_owned(),
        slug: "container-metadata".to_owned(),
        source_hash: "source-hash".to_owned(),
        schema_version: 2,
        metadata: BTreeMap::new(),
        config: voom_policy::CompiledConfig::default(),
        phases: vec![CompiledPhase {
            name: "normalize".to_owned(),
            depends_on: Vec::new(),
            run_if: None,
            skip_if: None,
            on_error: None,
            operations,
        }],
        phase_order: vec!["normalize".to_owned()],
        warnings: Vec::new(),
        provenance: voom_policy::PolicyProvenance::default(),
    }
}

fn compiled_policy_with_languages_and_ops(
    languages: &[&str],
    operations: Vec<CompiledOperation>,
) -> CompiledPolicy {
    let mut policy = compiled_policy_with_ops(operations);
    policy.config.languages = languages
        .iter()
        .map(|language| (*language).to_owned())
        .collect();
    policy
}

fn compiled_policy_with_phases(phases: &[(&str, Vec<CompiledOperation>)]) -> CompiledPolicy {
    CompiledPolicy {
        policy_name: "container metadata".to_owned(),
        slug: "container-metadata".to_owned(),
        source_hash: "source-hash".to_owned(),
        schema_version: 2,
        metadata: BTreeMap::new(),
        config: voom_policy::CompiledConfig::default(),
        phases: phases
            .iter()
            .enumerate()
            .map(|(index, (name, operations))| CompiledPhase {
                name: (*name).to_owned(),
                depends_on: index
                    .checked_sub(1)
                    .map(|previous| phases[previous].0.to_owned())
                    .into_iter()
                    .collect(),
                run_if: None,
                skip_if: None,
                on_error: None,
                operations: operations.clone(),
            })
            .collect(),
        phase_order: phases
            .iter()
            .map(|(name, _operations)| (*name).to_owned())
            .collect(),
        warnings: Vec::new(),
        provenance: voom_policy::PolicyProvenance::default(),
    }
}

fn input(container: Option<&str>) -> PolicyInputSetDraft {
    input_with_snapshot(snapshot_with(container, None, None))
}

fn input_with_snapshot(snapshot: MediaSnapshotInput) -> PolicyInputSetDraft {
    PolicyInputSetDraft {
        slug: "synthetic-input".to_owned(),
        display_name: "Synthetic Input".to_owned(),
        schema_version: 1,
        source_kind: PolicyInputSourceKind::Fixture,
        created_at: time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap(),
        description: None,
        fixture_labels: vec!["synthetic_input".to_owned()],
        synthetic_targets: vec![voom_policy::PolicySyntheticTarget {
            synthetic_key: "variant-1".to_owned(),
            target_kind: TargetKind::MediaVariant,
            display_name: None,
        }],
        media_snapshots: vec![snapshot],
        identity_evidence: Vec::new(),
        bundle_targets: Vec::new(),
        quality_profiles: Vec::new(),
        issues: Vec::new(),
    }
}

fn empty_scan_input() -> PolicyInputSetDraft {
    let mut input = input(None);
    input.source_kind = PolicyInputSourceKind::Imported;
    input.synthetic_targets.clear();
    input.media_snapshots.clear();
    input
}

#[test]
fn imported_empty_scan_plans_as_zero_work_but_generic_empty_input_remains_invalid() {
    let policy = policy(CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    ));
    let plan = generate_plan(PlanningRequest {
        policy: policy.clone(),
        input: empty_scan_input(),
        context: PlanningContext::default(),
    })
    .unwrap();
    assert_eq!(plan.summary, crate::PlanSummary::default());
    assert!(plan.nodes.is_empty());

    let mut generic_empty = empty_scan_input();
    generic_empty.source_kind = PolicyInputSourceKind::Manual;
    let error = generate_plan(PlanningRequest {
        policy,
        input: generic_empty,
        context: PlanningContext::default(),
    })
    .unwrap_err();
    assert_eq!(
        error.diagnostics[0].code,
        PlanningDiagnosticCode::EmptyInputSet
    );
}

fn snapshot_with(
    container: Option<&str>,
    video_codec: Option<&str>,
    video_stream_count: Option<u64>,
) -> MediaSnapshotInput {
    MediaSnapshotInput {
        ordinal: 0,
        target: TargetRef::Synthetic {
            key: "variant-1".to_owned(),
            kind: TargetKind::MediaVariant,
        },
        container: container.map(str::to_owned),
        stream_summary: video_stream_count.map_or_else(
            || serde_json::json!({}),
            |count| serde_json::json!({"video_stream_count": count}),
        ),
        video_codec: video_codec.map(str::to_owned),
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

fn snapshot_with_streams(container: Option<&str>) -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(container, None, Some(1));
    snapshot.stream_summary = serde_json::json!({
        "video_stream_count": 1,
        "streams": [
            {
                "id": "stream-0",
                "index": 0,
                "kind": "video",
                "codec_name": "h264",
                "disposition": {"default": false, "forced": false, "commentary": false}
            },
            {
                "id": "stream-1",
                "index": 1,
                "kind": "audio",
                "codec_name": "aac",
                "language": "eng",
                "disposition": {"default": false, "forced": false, "commentary": false}
            },
            {
                "id": "stream-2",
                "index": 2,
                "kind": "audio",
                "codec_name": "aac",
                "language": "und",
                "disposition": {"default": false, "forced": false, "commentary": false}
            },
            {
                "id": "stream-3",
                "index": 3,
                "kind": "subtitle",
                "codec_name": "subrip",
                "language": "spa",
                "disposition": {"default": false, "forced": false, "commentary": false}
            }
        ]
    });
    snapshot
}

fn snapshot_with_attachment_stream(container: Option<&str>) -> MediaSnapshotInput {
    let mut snapshot = snapshot_with_streams(container);
    let streams = snapshot
        .stream_summary
        .get_mut("streams")
        .and_then(serde_json::Value::as_array_mut)
        .unwrap();
    streams.push(serde_json::json!({
        "id": "stream-4",
        "index": 4,
        "kind": "attachment",
        "codec_name": "mjpeg",
        "filename": "cover.jpg",
        "mime_type": "image/jpeg"
    }));
    snapshot
}

fn snapshot_mkv_with_audio_languages_and_defaults(
    languages_and_defaults: &[(&str, bool)],
) -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(Some("mkv"), None, Some(1));
    let audio_streams = languages_and_defaults
        .iter()
        .enumerate()
        .map(|(offset, (language, is_default))| {
            let index = offset + 1;
            serde_json::json!({
                "id": format!("stream-{index}"),
                "index": index,
                "kind": "audio",
                "codec_name": "aac",
                "language": language,
                "disposition": {
                    "default": is_default
                }
            })
        })
        .collect::<Vec<_>>();
    let mut streams = vec![serde_json::json!({
        "id": "stream-0",
        "index": 0,
        "kind": "video",
        "codec_name": "h264"
    })];
    streams.extend(audio_streams);
    snapshot.stream_summary = serde_json::json!({
        "video_stream_count": 1,
        "streams": streams
    });
    snapshot
}

fn snapshot_mkv_with_untagged_audio() -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(Some("mkv"), None, Some(1));
    snapshot.stream_summary = serde_json::json!({
        "video_stream_count": 1,
        "streams": [
            {"id": "stream-0", "index": 0, "kind": "video", "codec_name": "h264"},
            {"id": "stream-1", "index": 1, "kind": "audio", "codec_name": "aac"},
            {"id": "stream-2", "index": 2, "kind": "audio", "codec_name": "aac", "language": "eng"}
        ]
    });
    snapshot
}

fn snapshot_mp4_with_untagged_audio() -> MediaSnapshotInput {
    let mut snapshot = snapshot_mkv_with_untagged_audio();
    snapshot.container = Some("mp4".to_owned());
    snapshot
}

fn snapshot_mp4_with_audio_only_stream_facts() -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(Some("mp4"), None, Some(0));
    snapshot.stream_summary = serde_json::json!({
        "video_stream_count": 0,
        "streams": [
            {
                "id": "stream-0",
                "index": 0,
                "kind": "audio",
                "codec_name": "aac",
                "language": "eng"
            }
        ]
    });
    snapshot
}

fn snapshot_mp4_with_video_audio_subtitle() -> MediaSnapshotInput {
    snapshot_with_streams(Some("mp4"))
}

fn snapshot_mkv_with_video_audio_subtitle() -> MediaSnapshotInput {
    snapshot_with_streams(Some("mkv"))
}

fn request(policy: CompiledPolicy, snapshot: MediaSnapshotInput) -> PlanningRequest {
    PlanningRequest {
        policy,
        input: input_with_snapshot(snapshot),
        context: PlanningContext::default(),
    }
}

fn default_hevc_operation() -> voom_policy::compiled::CompiledTranscodeVideoOperation {
    voom_policy::compiled::CompiledTranscodeVideoOperation {
        target_codec: "hevc".to_owned(),
        container: "mkv".to_owned(),
        profile: voom_policy::VideoProfileRef::Named("default-hevc".to_owned()),
        resolved_profile: Some(voom_core::TranscodeVideoProfile::default_hevc()),
    }
}

fn request_with_transcode(snapshot: MediaSnapshotInput) -> PlanningRequest {
    PlanningRequest {
        policy: policy(CompiledOperation::TranscodeVideo(default_hevc_operation())),
        input: input_with_snapshot(snapshot),
        context: PlanningContext::default(),
    }
}

fn request_with_transcode_audio(snapshot: MediaSnapshotInput) -> PlanningRequest {
    PlanningRequest {
        policy: policy(CompiledOperation::TranscodeAudio(
            voom_policy::compiled::CompiledTranscodeAudioOperation {
                target_codec: "opus".to_owned(),
                container: "mkv".to_owned(),
                filter: Some(TrackFilter::LanguageIn(
                    voom_policy::compiled::LanguageInTrackFilter {
                        values: vec!["eng".to_owned()],
                    },
                )),
            },
        )),
        input: input_with_snapshot(snapshot),
        context: PlanningContext::default(),
    }
}

fn request_with_extract_audio(snapshot: MediaSnapshotInput) -> PlanningRequest {
    PlanningRequest {
        policy: policy(CompiledOperation::ExtractAudio(
            voom_policy::compiled::CompiledExtractAudioOperation {
                target_codec: "opus".to_owned(),
                container: "ogg".to_owned(),
                filter: Some(TrackFilter::Commentary(
                    voom_policy::compiled::CommentaryTrackFilter {},
                )),
            },
        )),
        input: input_with_snapshot(snapshot),
        context: PlanningContext::default(),
    }
}

fn request_with_synthesize_audio(snapshot: MediaSnapshotInput) -> PlanningRequest {
    PlanningRequest {
        policy: policy(CompiledOperation::SynthesizeAudio(
            voom_policy::compiled::CompiledSynthesizeAudioOperation {
                target_codec: "aac".to_owned(),
                container: "mkv".to_owned(),
                target_channels: 2,
                filter: None,
            },
        )),
        input: input_with_snapshot(snapshot),
        context: PlanningContext::default(),
    }
}

#[test]
fn groups_container_and_track_operations_into_one_remux_node() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::SetContainer(voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        }),
        CompiledOperation::KeepTracks(voom_policy::compiled::CompiledKeepTracksOperation {
            target: TrackTarget::Audio,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned(), "und".to_owned()],
                },
            )),
        }),
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::First,
            filter: None,
        }),
    ]);

    let plan = generate_plan(request(policy, snapshot_mp4_with_video_audio_subtitle())).unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(plan.nodes[0].operation_payload["type"], "remux");
    assert_eq!(plan.nodes[0].operation_payload["container"], "mkv");
    assert_eq!(
        plan.nodes[0].operation_payload["track_actions"],
        serde_json::json!([
            {
                "type": "keep_tracks",
                "target": "audio",
                "filter": {
                    "type": "language_in",
                    "values": ["eng", "und"]
                }
            }
        ])
    );
    assert_eq!(
        plan.nodes[0].operation_payload["track_order"],
        serde_json::json!(["video", "audio", "subtitle"])
    );
    assert_eq!(
        plan.nodes[0].operation_payload["defaults"],
        serde_json::json!([
            {
                "target": "audio",
                "strategy": "first"
            }
        ])
    );
}

#[test]
fn transcode_audio_untagged_language_emits_per_file_warning() {
    // A language filter over a file with an untagged audio track must surface a
    // per-file warning that the untagged track was defaulted to `und` (ADR 0021),
    // without blocking the node.
    let plan = generate_plan(request_with_transcode_audio(
        snapshot_mkv_with_untagged_audio(),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    let warnings = plan
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.code == PlanningDiagnosticCode::UntaggedTrackLanguageDefaulted
        })
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1, "{:?}", plan.diagnostics);
    assert_eq!(warnings[0].severity, PlanningDiagnosticSeverity::Warning);
    // The filter asks for `eng`, so the untagged track did not match it (#1192).
    assert_eq!(
        warnings[0].message,
        "an untagged audio track was evaluated as language und by this filter"
    );
}

#[test]
fn remux_keep_untagged_language_emits_per_file_warning() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::KeepTracks(
        voom_policy::compiled::CompiledKeepTracksOperation {
            target: TrackTarget::Audio,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mkv_with_untagged_audio())).unwrap();

    assert!(
        plan.diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code
                == PlanningDiagnosticCode::UntaggedTrackLanguageDefaulted),
        "{:?}",
        plan.diagnostics
    );
}

#[test]
fn remux_filter_addressed_operations_emit_untagged_language_warning() {
    let mut snapshot =
        snapshot_mkv_with_audio_languages_and_defaults(&[("und", false), ("eng", true)]);
    snapshot.stream_summary["streams"][1]
        .as_object_mut()
        .unwrap()
        .remove("language");
    let language_filter = TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter {
        values: vec!["eng".to_owned()],
    });

    for operation in [
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(language_filter.clone()),
        }),
        CompiledOperation::ReorderTracks(voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![TrackTarget::Video, TrackTarget::Audio],
            head_filter: Some(language_filter.clone()),
        }),
    ] {
        let plan = generate_plan(request(policy(operation), snapshot.clone())).unwrap();

        assert!(
            plan.diagnostics.iter().any(|diagnostic| diagnostic.code
                == PlanningDiagnosticCode::UntaggedTrackLanguageDefaulted),
            "{:?}",
            plan.diagnostics
        );
    }
}

#[test]
fn language_filter_over_fully_tagged_audio_emits_no_untagged_warning() {
    let plan = generate_plan(request_with_transcode_audio(
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]),
    ))
    .unwrap();

    assert!(
        plan.diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code
                != PlanningDiagnosticCode::UntaggedTrackLanguageDefaulted),
        "{:?}",
        plan.diagnostics
    );
}

#[test]
fn remux_payload_includes_existing_media_snapshot_id_when_available() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    )]);
    let mut snapshot = snapshot_with_streams(Some("mp4"));
    snapshot.existing_media_snapshot_id = Some(MediaSnapshotId(99));

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(
        plan.nodes[0].operation_payload["source_media_snapshot_id"],
        99
    );
}

#[test]
fn container_mkv_alone_is_no_op_when_snapshot_is_already_mkv() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mkv_with_video_audio_subtitle())).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
}

#[test]
fn container_mkv_alone_plans_when_snapshot_container_is_not_mkv() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mp4_with_video_audio_subtitle())).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container mp4 will be changed to mkv"
    );
}

#[test]
fn container_mkv_alone_blocks_when_snapshot_container_is_unknown() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    )]);
    let mut snapshot = snapshot_mp4_with_video_audio_subtitle();
    snapshot.container = None;

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::InsufficientSnapshotFacts
    );
}

#[test]
fn container_mkv_alone_blocks_when_stream_summary_has_zero_video_and_no_streams_array() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    )]);
    // mp4 container with a video_stream_count: 0 summary and NO streams array.
    // A SetContainer-only remux must still enforce video presence and block —
    // not silently bypass the check and emit a Planned remux for a video-less
    // asset.
    let snapshot = snapshot_with(Some("mp4"), Some("h264"), Some(0));

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::UnsupportedMediaShape
    );
}

#[test]
fn intervening_non_remux_operation_does_not_split_same_phase_remux_group() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::SetContainer(voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        }),
        CompiledOperation::SetTag(voom_policy::compiled::CompiledSetTagOperation {
            key: "title".to_owned(),
            value: CompiledValue::String(voom_policy::compiled::CompiledStringValue {
                value: "Movie".to_owned(),
            }),
        }),
        CompiledOperation::KeepTracks(voom_policy::compiled::CompiledKeepTracksOperation {
            target: TrackTarget::Audio,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        }),
    ]);

    let plan = generate_plan(request(policy, snapshot_mp4_with_video_audio_subtitle())).unwrap();

    let remux_nodes = plan
        .nodes
        .iter()
        .filter(|node| node.operation_kind == PlanOperationKind::Remux)
        .collect::<Vec<_>>();
    assert_eq!(remux_nodes.len(), 1);
    assert_eq!(
        remux_nodes[0].operation_payload["track_actions"][0]["type"],
        "keep_tracks"
    );
    assert!(
        plan.nodes
            .iter()
            .any(|node| node.operation_kind == PlanOperationKind::SetTag
                && node.status == NodeStatus::Blocked)
    );
}

#[test]
fn remux_operations_in_different_phases_remain_separate_nodes() {
    let policy = compiled_policy_with_phases(&[
        (
            "normalize",
            vec![CompiledOperation::SetContainer(
                voom_policy::compiled::CompiledSetContainerOperation {
                    container: "mkv".to_owned(),
                },
            )],
        ),
        (
            "tracks",
            vec![CompiledOperation::KeepTracks(
                voom_policy::compiled::CompiledKeepTracksOperation {
                    target: TrackTarget::Audio,
                    filter: Some(TrackFilter::LanguageIn(
                        voom_policy::compiled::LanguageInTrackFilter {
                            values: vec!["eng".to_owned()],
                        },
                    )),
                },
            )],
        ),
    ]);

    let plan = generate_plan(request(policy, snapshot_mp4_with_video_audio_subtitle())).unwrap();

    let remux_nodes = plan
        .nodes
        .iter()
        .filter(|node| node.operation_kind == PlanOperationKind::Remux)
        .collect::<Vec<_>>();
    assert_eq!(remux_nodes.len(), 2);
    assert_eq!(remux_nodes[0].phase_name, "normalize");
    assert_eq!(remux_nodes[1].phase_name, "tracks");
    assert!(plan.edges.iter().any(|edge| {
        edge.from_node_id == remux_nodes[0].node_id && edge.to_node_id == remux_nodes[1].node_id
    }));
}

#[test]
fn defaults_best_prefers_configured_language_before_source_order() {
    let policy = compiled_policy_with_languages_and_ops(
        &["spa", "eng"],
        vec![CompiledOperation::SetDefaults(
            voom_policy::compiled::CompiledSetDefaultsOperation {
                target: TrackTarget::Audio,
                strategy: DefaultStrategy::Best,
                filter: None,
            },
        )],
    );

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        plan.nodes[0].operation_payload["defaults"],
        serde_json::json!([{
            "target": "audio",
            "strategy": "best",
            "selected_snapshot_stream_id": "stream-2"
        }])
    );
}

#[test]
fn defaults_best_uses_canonical_source_order_and_detects_compliance() {
    let policy = compiled_policy_with_languages_and_ops(
        &["eng"],
        vec![CompiledOperation::SetDefaults(
            voom_policy::compiled::CompiledSetDefaultsOperation {
                target: TrackTarget::Audio,
                strategy: DefaultStrategy::Best,
                filter: None,
            },
        )],
    );
    let mut snapshot =
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("eng", false)]);
    snapshot.stream_summary["streams"]
        .as_array_mut()
        .unwrap()
        .swap(1, 2);

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].operation_payload["defaults"][0]["selected_snapshot_stream_id"],
        "stream-1"
    );
}

#[test]
fn defaults_best_fallbacks_and_duplicate_preferences_are_deterministic() {
    for (languages, snapshot_languages, selected_id) in [
        (
            vec!["jpn"],
            vec![("eng", false), ("spa", false)],
            "stream-1",
        ),
        (Vec::new(), vec![("eng", false), ("spa", false)], "stream-1"),
        (
            vec!["eng", "spa", "eng"],
            vec![("spa", false), ("eng", false)],
            "stream-2",
        ),
    ] {
        let policy = compiled_policy_with_languages_and_ops(
            &languages,
            vec![CompiledOperation::SetDefaults(
                voom_policy::compiled::CompiledSetDefaultsOperation {
                    target: TrackTarget::Audio,
                    strategy: DefaultStrategy::Best,
                    filter: None,
                },
            )],
        );

        let plan = generate_plan(request(
            policy,
            snapshot_mkv_with_audio_languages_and_defaults(&snapshot_languages),
        ))
        .unwrap();

        assert_eq!(
            plan.nodes[0].operation_payload["defaults"][0]["selected_snapshot_stream_id"],
            selected_id
        );
    }
}

#[test]
fn defaults_best_supports_subtitle_selection_and_an_empty_subtitle_set() {
    let operation =
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Subtitle,
            strategy: DefaultStrategy::Best,
            filter: None,
        });
    let selected = generate_plan(request(
        compiled_policy_with_languages_and_ops(&["spa"], vec![operation.clone()]),
        snapshot_mkv_with_video_audio_subtitle(),
    ))
    .unwrap();

    assert_eq!(selected.nodes.len(), 1);
    assert_eq!(
        selected.nodes[0].operation_payload["defaults"][0]["selected_snapshot_stream_id"],
        "stream-3"
    );

    let empty = generate_plan(request(
        compiled_policy_with_languages_and_ops(&["spa"], vec![operation]),
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true)]),
    ))
    .unwrap();

    assert_eq!(empty.nodes.len(), 1);
    assert_eq!(empty.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        empty.nodes[0].operation_payload["defaults"],
        serde_json::json!([])
    );
}

#[test]
fn defaults_best_validates_every_candidate_language() {
    let policy = compiled_policy_with_languages_and_ops(
        &["eng"],
        vec![CompiledOperation::SetDefaults(
            voom_policy::compiled::CompiledSetDefaultsOperation {
                target: TrackTarget::Audio,
                strategy: DefaultStrategy::Best,
                filter: None,
            },
        )],
    );
    let mut snapshot =
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]);
    snapshot.stream_summary["streams"][2]["language"] = serde_json::json!(17);

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::InsufficientSnapshotFacts
    );
}

#[test]
fn defaults_best_warns_when_nonempty_preferences_consume_untagged_language() {
    let policy = compiled_policy_with_languages_and_ops(
        &["eng"],
        vec![CompiledOperation::SetDefaults(
            voom_policy::compiled::CompiledSetDefaultsOperation {
                target: TrackTarget::Audio,
                strategy: DefaultStrategy::Best,
                filter: None,
            },
        )],
    );
    let mut snapshot =
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]);
    snapshot.stream_summary["streams"][2]
        .as_object_mut()
        .unwrap()
        .remove("language");

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        plan.diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == PlanningDiagnosticCode::UntaggedTrackLanguageDefaulted
            })
            .count(),
        1
    );
}

#[test]
fn defaults_best_empty_preferences_do_not_read_or_warn_on_language_facts() {
    let policy = compiled_policy_with_languages_and_ops(
        &[],
        vec![CompiledOperation::SetDefaults(
            voom_policy::compiled::CompiledSetDefaultsOperation {
                target: TrackTarget::Audio,
                strategy: DefaultStrategy::Best,
                filter: None,
            },
        )],
    );
    let mut snapshot =
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]);
    snapshot.stream_summary["streams"][1]
        .as_object_mut()
        .unwrap()
        .remove("language");
    snapshot.stream_summary["streams"][2]["language"] = serde_json::json!(17);

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        plan.nodes[0].operation_payload["defaults"][0]["selected_snapshot_stream_id"],
        "stream-1"
    );
    assert!(plan.diagnostics.iter().all(|diagnostic| {
        diagnostic.code != PlanningDiagnosticCode::UntaggedTrackLanguageDefaulted
    }));
}

#[test]
fn defaults_best_shadowed_by_explicit_does_not_read_or_warn_on_languages() {
    let explicit =
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(TrackFilter::Commentary(
                voom_policy::compiled::CommentaryTrackFilter {},
            )),
        });
    let best =
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Best,
            filter: None,
        });
    for operations in [
        vec![explicit.clone(), best.clone()],
        vec![best.clone(), explicit.clone()],
    ] {
        let policy = compiled_policy_with_languages_and_ops(&["eng"], operations);
        let mut snapshot =
            snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]);
        snapshot.stream_summary["streams"][1]
            .as_object_mut()
            .unwrap()
            .remove("language");
        snapshot.stream_summary["streams"][1]["disposition"]["commentary"] =
            serde_json::json!(true);
        snapshot.stream_summary["streams"][2]["language"] = serde_json::json!(17);
        snapshot.stream_summary["streams"][2]["disposition"]["commentary"] =
            serde_json::json!(false);

        let plan = generate_plan(request(policy, snapshot)).unwrap();

        assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
        assert_eq!(
            plan.nodes[0].operation_payload["defaults"],
            serde_json::json!([{
                "target": "audio",
                "strategy": "preserve",
                "selected_snapshot_stream_id": "stream-1"
            }])
        );
        assert!(plan.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != PlanningDiagnosticCode::UntaggedTrackLanguageDefaulted
        }));
    }
}

#[test]
fn defaults_best_conflicts_with_other_same_target_strategies() {
    let best =
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Best,
            filter: None,
        });
    let none =
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::None,
            filter: None,
        });
    for operations in [
        vec![best.clone(), none.clone()],
        vec![none, best.clone()],
        vec![best.clone(), best],
    ] {
        let policy = compiled_policy_with_languages_and_ops(&["eng"], operations);
        let snapshot =
            snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]);

        let plan = generate_plan(request(policy, snapshot)).unwrap();

        assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
        assert_eq!(
            plan.diagnostics[0].code,
            PlanningDiagnosticCode::UnsupportedMediaShape
        );
        assert!(
            plan.nodes[0]
                .status_reason
                .contains("defaults strategy operations target audio and include best")
        );
    }
}

#[test]
fn defaults_best_preserves_legacy_non_best_strategy_composition() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::None,
            filter: None,
        }),
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: None,
        }),
    ]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true)]),
    ))
    .unwrap();

    assert_ne!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.nodes[0].operation_payload["defaults"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn attachment_target_track_selection_is_plannable() {
    for operation in [
        CompiledOperation::KeepTracks(voom_policy::compiled::CompiledKeepTracksOperation {
            target: TrackTarget::Attachment,
            filter: Some(TrackFilter::Font(voom_policy::compiled::FontTrackFilter {})),
        }),
        CompiledOperation::RemoveTracks(voom_policy::compiled::CompiledRemoveTracksOperation {
            target: TrackTarget::Attachment,
            filter: Some(TrackFilter::Font(voom_policy::compiled::FontTrackFilter {})),
        }),
    ] {
        let plan = generate_plan(request(
            compiled_policy_with_ops(vec![operation]),
            snapshot_with_attachment_stream(Some("mkv")),
        ))
        .unwrap();

        assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
        assert_ne!(plan.nodes[0].status, NodeStatus::Blocked);
    }
}

#[test]
fn container_remux_preserves_source_attachment_streams() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    )]);

    let plan = generate_plan(request(
        policy,
        snapshot_with_attachment_stream(Some("mp4")),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
}

#[test]
fn commentary_removal_plans_from_structured_disposition_facts() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::RemoveTracks(
        voom_policy::compiled::CompiledRemoveTracksOperation {
            target: TrackTarget::Audio,
            filter: Some(TrackFilter::Commentary(
                voom_policy::compiled::CommentaryTrackFilter {},
            )),
        },
    )]);
    let mut snapshot = snapshot_with_streams(Some("mkv"));
    snapshot.stream_summary["streams"][1]["disposition"]["commentary"] =
        serde_json::Value::Bool(true);
    snapshot.stream_summary["streams"][2]["disposition"]["commentary"] =
        serde_json::Value::Bool(false);

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
}

#[test]
fn counteracting_audio_track_actions_no_op_after_ordered_resolution() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::RemoveTracks(voom_policy::compiled::CompiledRemoveTracksOperation {
            target: TrackTarget::Audio,
            filter: Some(TrackFilter::Commentary(
                voom_policy::compiled::CommentaryTrackFilter {},
            )),
        }),
        CompiledOperation::KeepTracks(voom_policy::compiled::CompiledKeepTracksOperation {
            target: TrackTarget::Audio,
            filter: None,
        }),
    ]);
    let mut snapshot = snapshot_with_streams(Some("mkv"));
    snapshot.stream_summary["streams"][1]["disposition"]["commentary"] =
        serde_json::Value::Bool(true);
    snapshot.stream_summary["streams"][2]["disposition"]["commentary"] =
        serde_json::Value::Bool(false);

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
}

#[test]
fn counteracting_attachment_track_actions_no_op_after_ordered_resolution() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::RemoveTracks(voom_policy::compiled::CompiledRemoveTracksOperation {
            target: TrackTarget::Attachment,
            filter: None,
        }),
        CompiledOperation::KeepTracks(voom_policy::compiled::CompiledKeepTracksOperation {
            target: TrackTarget::Attachment,
            filter: None,
        }),
    ]);

    let plan = generate_plan(request(
        policy,
        snapshot_with_attachment_stream(Some("mkv")),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
}

#[test]
fn track_remux_keep_audio_language_selection_no_ops_when_output_matches_snapshot() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::KeepTracks(
        voom_policy::compiled::CompiledKeepTracksOperation {
            target: TrackTarget::Audio,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned(), "spa".to_owned()],
                },
            )),
        },
    )]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
}

#[test]
fn track_remux_set_default_first_no_ops_when_first_audio_is_only_default() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetDefaults(
        voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::First,
            filter: None,
        },
    )]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
}

#[test]
fn track_remux_filter_default_carries_the_unique_retained_stream() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetDefaults(
        voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        },
    )]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", true)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        plan.nodes[0].operation_payload["defaults"],
        serde_json::json!([{
            "target": "audio",
            "strategy": "preserve",
            "selected_snapshot_stream_id": "stream-1"
        }])
    );
}

#[test]
fn track_remux_filter_default_no_ops_when_unique_stream_is_already_default() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetDefaults(
        voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        },
    )]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].operation_payload["defaults"][0]["selected_snapshot_stream_id"],
        "stream-1"
    );
}

#[test]
fn track_remux_filter_default_reports_empty_and_ambiguous_retained_matches() {
    let plan_for = |languages: &[(&str, bool)]| {
        generate_plan(request(
            compiled_policy_with_ops(vec![CompiledOperation::SetDefaults(
                voom_policy::compiled::CompiledSetDefaultsOperation {
                    target: TrackTarget::Audio,
                    strategy: DefaultStrategy::Preserve,
                    filter: Some(TrackFilter::LanguageIn(
                        voom_policy::compiled::LanguageInTrackFilter {
                            values: vec!["eng".to_owned()],
                        },
                    )),
                },
            )]),
            snapshot_mkv_with_audio_languages_and_defaults(languages),
        ))
        .unwrap()
    };

    let empty = plan_for(&[("spa", false)]);
    assert_eq!(empty.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        empty.diagnostics[0].code,
        PlanningDiagnosticCode::EmptyTrackFilterSelection
    );
    assert!(empty.nodes[0].status_reason.contains("defaults audio"));
    assert!(empty.nodes[0].status_reason.contains("0 retained streams"));

    let ambiguous = plan_for(&[("eng", false), ("eng", true)]);
    assert_eq!(ambiguous.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        ambiguous.diagnostics[0].code,
        PlanningDiagnosticCode::AmbiguousTrackFilterSelection
    );
    assert!(ambiguous.nodes[0].status_reason.contains("defaults audio"));
    assert!(
        ambiguous.nodes[0]
            .status_reason
            .contains("2 retained streams")
    );
}

#[test]
fn track_remux_filter_default_does_not_match_a_removed_stream() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::RemoveTracks(voom_policy::compiled::CompiledRemoveTracksOperation {
            target: TrackTarget::Audio,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        }),
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        }),
    ]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::EmptyTrackFilterSelection
    );
}

#[test]
fn track_remux_explicit_default_overrides_strategy_in_both_source_orders() {
    let explicit =
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        });
    for strategy in [DefaultStrategy::None, DefaultStrategy::Best] {
        let strategy =
            CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
                target: TrackTarget::Audio,
                strategy,
                filter: None,
            });
        for operations in [
            vec![explicit.clone(), strategy.clone()],
            vec![strategy.clone(), explicit.clone()],
        ] {
            let plan = generate_plan(request(
                compiled_policy_with_ops(operations),
                snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]),
            ))
            .unwrap();

            assert_eq!(plan.nodes.len(), 1);
            assert_eq!(
                plan.nodes[0].operation_payload["defaults"],
                serde_json::json!([{
                    "target": "audio",
                    "strategy": "preserve",
                    "selected_snapshot_stream_id": "stream-1"
                }])
            );
            assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
        }
    }
}

#[test]
fn track_remux_multiple_explicit_defaults_for_one_target_block() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        }),
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["spa".to_owned()],
                },
            )),
        }),
    ]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::UnsupportedMediaShape
    );
    assert!(
        plan.nodes[0]
            .status_reason
            .contains("multiple explicit defaults operations target audio")
    );
}

#[test]
fn track_remux_reorder_no_ops_when_group_order_already_matches_snapshot() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
        voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![
                TrackTarget::Video,
                TrackTarget::Audio,
                TrackTarget::Subtitle,
            ],
            head_filter: None,
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mkv_with_video_audio_subtitle())).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
}

#[test]
fn track_remux_order_filter_carries_head_and_detects_compliance() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
        voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![
                TrackTarget::Video,
                TrackTarget::Audio,
                TrackTarget::Subtitle,
            ],
            head_filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        },
    )]);

    let changed = generate_plan(request(
        policy.clone(),
        snapshot_mkv_with_video_audio_subtitle(),
    ))
    .unwrap();
    assert_eq!(changed.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        changed.nodes[0].operation_payload["head_snapshot_stream_id"],
        "stream-1"
    );

    let mut compliant = snapshot_mkv_with_video_audio_subtitle();
    compliant.stream_summary["streams"] = serde_json::json!([
        {"id": "stream-1", "index": 0, "kind": "audio", "codec_name": "aac", "language": "eng"},
        {"id": "stream-0", "index": 1, "kind": "video", "codec_name": "h264"},
        {"id": "stream-2", "index": 2, "kind": "audio", "codec_name": "aac", "language": "und"},
        {"id": "stream-3", "index": 3, "kind": "subtitle", "codec_name": "subrip", "language": "spa"}
    ]);
    let unchanged = generate_plan(request(policy, compliant)).unwrap();
    assert_eq!(unchanged.nodes[0].status, NodeStatus::NoOp);
}

#[test]
fn track_remux_order_filter_reports_empty_and_ambiguous_retained_matches() {
    let plan_for = |values: &[&str]| {
        generate_plan(request(
            compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
                voom_policy::compiled::CompiledReorderTracksOperation {
                    targets: vec![TrackTarget::Video, TrackTarget::Audio],
                    head_filter: Some(TrackFilter::LanguageIn(
                        voom_policy::compiled::LanguageInTrackFilter {
                            values: values.iter().map(|value| (*value).to_owned()).collect(),
                        },
                    )),
                },
            )]),
            snapshot_mkv_with_video_audio_subtitle(),
        ))
        .unwrap()
    };

    let empty = plan_for(&["jpn"]);
    assert_eq!(empty.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        empty.diagnostics[0].code,
        PlanningDiagnosticCode::EmptyTrackFilterSelection
    );
    assert!(empty.nodes[0].status_reason.contains("order tracks"));
    assert!(empty.nodes[0].status_reason.contains("0 retained streams"));

    let ambiguous = plan_for(&["eng", "spa"]);
    assert_eq!(ambiguous.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        ambiguous.diagnostics[0].code,
        PlanningDiagnosticCode::AmbiguousTrackFilterSelection
    );
    assert!(
        ambiguous.nodes[0]
            .status_reason
            .contains("2 retained streams")
    );
}

#[test]
fn track_remux_order_filter_excludes_attachments_from_candidates() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
        voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![TrackTarget::Video, TrackTarget::Audio],
            head_filter: Some(TrackFilter::Font(voom_policy::compiled::FontTrackFilter {})),
        },
    )]);
    let mut snapshot = snapshot_with_attachment_stream(Some("mkv"));
    snapshot.stream_summary["streams"][4]["codec_name"] = serde_json::json!("ttf");
    snapshot.stream_summary["streams"][4]["filename"] = serde_json::json!("font.ttf");
    snapshot.stream_summary["streams"][4]["mime_type"] = serde_json::json!("font/ttf");

    let plan = generate_plan(request(policy, snapshot)).unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::EmptyTrackFilterSelection
    );
}

#[test]
fn track_remux_bare_order_filter_preserves_remaining_source_order() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
        voom_policy::compiled::CompiledReorderTracksOperation {
            targets: Vec::new(),
            head_filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["spa".to_owned()],
                },
            )),
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mkv_with_video_audio_subtitle())).unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        plan.nodes[0].operation_payload["track_order"],
        serde_json::json!([])
    );
    assert_eq!(
        plan.nodes[0].operation_payload["head_snapshot_stream_id"],
        "stream-3"
    );
}

#[test]
fn track_remux_resolution_ignores_stream_summary_array_order() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::SetDefaults(voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                },
            )),
        }),
        CompiledOperation::ReorderTracks(voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![
                TrackTarget::Video,
                TrackTarget::Audio,
                TrackTarget::Subtitle,
            ],
            head_filter: Some(TrackFilter::LanguageIn(
                voom_policy::compiled::LanguageInTrackFilter {
                    values: vec!["spa".to_owned()],
                },
            )),
        }),
    ]);
    let canonical_snapshot =
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]);
    let mut shuffled_snapshot = canonical_snapshot.clone();
    shuffled_snapshot
        .stream_summary
        .get_mut("streams")
        .and_then(serde_json::Value::as_array_mut)
        .unwrap()
        .swap(0, 2);

    let canonical = generate_plan(request(policy.clone(), canonical_snapshot)).unwrap();
    let shuffled = generate_plan(request(policy, shuffled_snapshot)).unwrap();

    assert_eq!(canonical.nodes[0].status, shuffled.nodes[0].status);
    assert_eq!(
        canonical.nodes[0].operation_payload,
        shuffled.nodes[0].operation_payload
    );
}

#[test]
fn track_remux_rejects_duplicate_provider_indexes_before_ordering() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
        voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![TrackTarget::Video, TrackTarget::Audio],
            head_filter: None,
        },
    )]);
    let mut snapshot =
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", true), ("spa", false)]);
    snapshot.stream_summary["streams"][2]["index"] = serde_json::json!(1);

    for should_shuffle in [false, true] {
        let mut snapshot = snapshot.clone();
        if should_shuffle {
            snapshot.stream_summary["streams"]
                .as_array_mut()
                .unwrap()
                .swap(1, 2);
        }
        let plan = generate_plan(request(policy.clone(), snapshot)).unwrap();

        assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
        assert_eq!(
            plan.diagnostics[0].code,
            PlanningDiagnosticCode::InsufficientSnapshotFacts
        );
    }
}

#[test]
fn track_remux_reorder_no_ops_when_absent_groups_are_in_canonical_order() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
        voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![
                TrackTarget::Video,
                TrackTarget::Audio,
                TrackTarget::Subtitle,
            ],
            head_filter: None,
        },
    )]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
}

#[test]
fn track_remux_preserve_defaults_no_ops_when_no_other_shape_change() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetDefaults(
        voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Audio,
            strategy: DefaultStrategy::Preserve,
            filter: None,
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mkv_with_video_audio_subtitle())).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
}

#[test]
fn track_remux_defaults_none_no_ops_when_target_track_kind_is_absent() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetDefaults(
        voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Subtitle,
            strategy: DefaultStrategy::None,
            filter: None,
        },
    )]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
}

#[test]
fn track_remux_defaults_preserve_no_ops_when_target_track_kind_is_absent() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetDefaults(
        voom_policy::compiled::CompiledSetDefaultsOperation {
            target: TrackTarget::Subtitle,
            strategy: DefaultStrategy::Preserve,
            filter: None,
        },
    )]);

    let plan = generate_plan(request(
        policy,
        snapshot_mkv_with_audio_languages_and_defaults(&[("eng", false), ("spa", false)]),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
}

#[test]
fn track_remux_reorder_plans_when_group_order_differs_from_snapshot() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
        voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![
                TrackTarget::Audio,
                TrackTarget::Video,
                TrackTarget::Subtitle,
            ],
            head_filter: None,
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mkv_with_video_audio_subtitle())).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        plan.nodes[0].status_reason,
        "track selection will be changed"
    );
}

#[test]
fn track_remux_multiple_reorders_in_same_group_blocks_as_ambiguous() {
    let policy = compiled_policy_with_ops(vec![
        CompiledOperation::ReorderTracks(voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![
                TrackTarget::Audio,
                TrackTarget::Video,
                TrackTarget::Subtitle,
            ],
            head_filter: None,
        }),
        CompiledOperation::ReorderTracks(voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![
                TrackTarget::Video,
                TrackTarget::Audio,
                TrackTarget::Subtitle,
            ],
            head_filter: None,
        }),
    ]);

    let plan = generate_plan(request(policy, snapshot_mkv_with_video_audio_subtitle())).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::UnsupportedMediaShape
    );
}

#[test]
fn track_remux_reorder_with_duplicate_group_blocks_as_unsupported_shape() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::ReorderTracks(
        voom_policy::compiled::CompiledReorderTracksOperation {
            targets: vec![TrackTarget::Video, TrackTarget::Audio, TrackTarget::Audio],
            head_filter: None,
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mkv_with_video_audio_subtitle())).unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::ReorderTracks
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::UnsupportedMediaShape
    );
}

#[test]
fn track_remux_container_only_blocks_when_stream_facts_have_no_video() {
    let policy = compiled_policy_with_ops(vec![CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    )]);

    let plan = generate_plan(request(policy, snapshot_mp4_with_audio_only_stream_facts())).unwrap();

    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::UnsupportedMediaShape
    );
}

#[test]
fn set_container_plans_non_mkv_snapshot() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )),
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container mp4 will be changed to mkv"
    );
    assert_eq!(
        plan.nodes[0]
            .capability_hints
            .operation_capability
            .as_deref(),
        Some("remux_container")
    );
    assert_eq!(
        plan.nodes[0].operation_payload,
        serde_json::json!({
            "type": "remux",
            "container": "mkv",
            "track_actions": [],
            "track_order": ["video", "audio", "subtitle"],
            "defaults": []
        })
    );
    assert_eq!(plan.summary.executable_node_count, 1);
    assert_eq!(
        plan.summary.operation_counts_by_kind[&PlanOperationKind::Remux],
        1
    );
}

#[test]
fn set_container_plan_nodes_carry_structured_observed_container_when_known() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )),
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();
    let node = plan
        .nodes
        .iter()
        .find(|node| node.operation_kind == PlanOperationKind::Remux)
        .unwrap();

    assert_eq!(
        node.observed_state,
        Some(serde_json::json!({"container": "mp4"}))
    );
}

#[test]
fn set_container_plan_nodes_leave_observed_state_absent_when_unknown() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )),
        input: input(None),
        context: PlanningContext::default(),
    })
    .unwrap();
    let node = plan
        .nodes
        .iter()
        .find(|node| node.operation_kind == PlanOperationKind::Remux)
        .unwrap();

    assert_eq!(node.status, NodeStatus::Blocked);
    assert_eq!(node.observed_state, None);
}

#[test]
fn set_container_no_ops_already_mkv_snapshot() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )),
        input: input(Some("mkv")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "container is already mkv and track selection is unchanged"
    );
    assert_eq!(plan.summary.no_op_node_count, 1);
}

#[test]
fn set_container_blocks_unknown_container_snapshot() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )),
        input: input(None),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(plan.nodes[0].status_reason, "snapshot container is unknown");
    assert_eq!(plan.summary.blocked_node_count, 1);
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
    assert_eq!(plan.diagnostics[0].message, "snapshot container is unknown");
}

#[test]
fn transcode_video_plans_non_hevc_or_non_mkv_single_video_snapshot() {
    let plan = generate_plan(request_with_transcode(snapshot_with(
        Some("mp4"),
        Some("h264"),
        Some(1),
    )))
    .unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeVideo
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(plan.nodes[0].operation_payload["target_codec"], "hevc");
    assert_eq!(plan.nodes[0].operation_payload["container"], "mkv");
    assert_eq!(
        plan.nodes[0].observed_state,
        Some(serde_json::json!({
            "container": "mp4",
            "video_codec": "h264",
            "video_stream_count": 1
        }))
    );
}

#[test]
fn transcode_video_no_ops_hevc_mkv_single_video_snapshot() {
    let plan = generate_plan(request_with_transcode(snapshot_with(
        Some("mkv"),
        Some("hevc"),
        Some(1),
    )))
    .unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeVideo
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
}

#[test]
fn transcode_video_no_ops_h265_mkv_single_video_snapshot() {
    let plan = generate_plan(request_with_transcode(snapshot_with(
        Some("mkv"),
        Some("h265"),
        Some(1),
    )))
    .unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeVideo
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
}

#[test]
fn transcode_video_blocks_unknown_or_multi_video_snapshots() {
    assert_transcode_blocked(snapshot_with(None, Some("h264"), Some(1)));
    assert_transcode_blocked(snapshot_with(Some("mkv"), None, Some(1)));
    assert_transcode_blocked(snapshot_with(Some("mkv"), Some("h264"), None));
    assert_transcode_blocked(snapshot_with(Some("mkv"), Some("h264"), Some(0)));
    assert_transcode_blocked(snapshot_with(Some("mkv"), Some("h264"), Some(2)));
}

#[test]
fn transcode_video_blocks_unsupported_nvidia_decode_source_codec() {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.name = "hevc-nvenc".to_owned();
    profile.encoder = "hevc_nvenc".to_owned();
    profile.crf = None;
    profile.cq = Some(22);
    profile.preset = Some("p5".to_owned());
    profile.decode = voom_core::VideoDecodeMode::nvidia();
    let plan = plan_transcode_with_container(
        profile,
        snapshot_with(Some("mkv"), Some("vp9"), Some(1)),
        "mkv",
    );

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        blocked_reason(&plan),
        "NVIDIA decode does not support source video codec `vp9`"
    );
}

/// A one-video-stream `mkv` source of a named codec carrying the `yuv420p` pixel
/// format a software decode produces. A VAAPI profile targets the hardware surface
/// format `nv12`, so this source always needs a transcode whatever its codec — the
/// shape that lets a decode-codec gate be observed instead of masked by a compliant
/// no-op.
fn vaapi_decode_source(codec: &str) -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(Some("mkv"), Some(codec), Some(1));
    snapshot.width = Some(1280);
    snapshot.height = Some(720);
    snapshot.stream_summary = serde_json::json!({
        "video_stream_count": 1,
        "streams": [{
            "id": "stream-0",
            "index": 0,
            "kind": "video",
            "codec_name": codec,
            "width": 1280,
            "height": 720,
            "pixel_format": "yuv420p"
        }],
    });
    snapshot
}

/// `hevc_vaapi` is the qp domain with no speed knob: `preset` is `None` and `qp` is
/// the only quality field the descriptor accepts (ADR 0052 §4).
fn profile_hevc_vaapi() -> voom_core::TranscodeVideoProfile {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.name = "hevc-vaapi".to_owned();
    profile.encoder = "hevc_vaapi".to_owned();
    profile.crf = None;
    profile.qp = Some(24);
    profile.preset = None;
    profile.pixel_format = Some("nv12".to_owned());
    profile
}

/// The 10-bit variant. A `p010` surface writes `yuv420p10le`, which an 8-bit source does
/// not carry, so the node needs a transcode — the shape a test needs to observe resource
/// notes or a decode-codec gate at all. `codec_profile` is deliberately left unset:
/// constraining it would block on the snapshot's missing `profile` field instead.
fn profile_hevc_vaapi_p010() -> voom_core::TranscodeVideoProfile {
    let mut profile = profile_hevc_vaapi();
    profile.pixel_format = Some("p010".to_owned());
    profile
}

/// A source codec VAAPI cannot decode is a per-file fact, so it blocks that file at
/// planning with an actionable reason rather than becoming a ticket that no device
/// can ever satisfy. Mirrors the NVIDIA split (ADR 0049 §5), which this slice reuses
/// unchanged.
#[test]
fn transcode_video_blocks_unsupported_vaapi_decode_source_codec() {
    let mut profile = profile_hevc_vaapi();
    profile.decode = voom_core::VideoDecodeMode::vaapi();
    let plan = plan_transcode_with_container(profile, vaapi_decode_source("vp9"), "mkv");

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        blocked_reason(&plan),
        "VAAPI decode does not support source video codec `vp9`"
    );
}

/// The three codecs the acceptance host probed stay plannable, so the block above is
/// a codec gate and not a blanket refusal of VAAPI decode.
///
/// The profile targets 10-bit so every codec — including an `hevc` source that already
/// matches the target codec — genuinely needs a transcode. An earlier revision relied on
/// the surface-vs-file confusion to force that, which stopped being true once a
/// conforming output became compliant.
#[test]
fn transcode_video_plans_every_vaapi_decodable_source_codec() {
    for codec in ["h264", "hevc", "av1"] {
        // An 8-bit surface against the 8-bit source, because that is the only
        // pairing the device accepts under hardware decode — the `p010` profile
        // this once used forced a transcode by disagreeing about depth, which is
        // a combination `hevc_vaapi` refuses with "No usable encoding profile
        // found". The container difference is what needs the transcode instead.
        let mut profile = profile_hevc_vaapi();
        profile.decode = voom_core::VideoDecodeMode::vaapi();
        let mut source = vaapi_decode_source(codec);
        source.container = Some("avi".to_owned());
        let plan = plan_transcode_with_container(profile, source, "mkv");

        assert_eq!(node_status(&plan), NodeStatus::Planned, "codec {codec}");
    }
}

/// A VAAPI-decoded source reaches the encoder at the depth the decoder chose,
/// because the command carries no filter to convert it. Both directions of a
/// mismatch fail on real hardware, so the planner blocks the file rather than
/// emitting a ticket the worker can only refuse.
#[test]
fn vaapi_decode_blocks_either_direction_of_a_bit_depth_mismatch() {
    let mut ten_bit_profile = profile_hevc_vaapi_p010();
    ten_bit_profile.decode = voom_core::VideoDecodeMode::vaapi();
    let plan = plan_transcode_with_container(ten_bit_profile, vaapi_decode_source("h264"), "mkv");

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        blocked_reason(&plan),
        "VAAPI decode source pixel format `yuv420p` is incompatible with profile surface \
         format `p010`"
    );

    let mut eight_bit_profile = profile_hevc_vaapi();
    eight_bit_profile.decode = voom_core::VideoDecodeMode::vaapi();
    let mut ten_bit_source = vaapi_decode_source("hevc");
    ten_bit_source.stream_summary = serde_json::json!({
        "video_stream_count": 1,
        "streams": [{
            "id": "stream-0",
            "index": 0,
            "kind": "video",
            "codec_name": "hevc",
            "width": 1280,
            "height": 720,
            "pixel_format": "yuv420p10le",
            "hdr_format": "none"
        }],
    });
    let plan = plan_transcode_with_container(eight_bit_profile, ten_bit_source, "mkv");

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        blocked_reason(&plan),
        "VAAPI decode source pixel format `yuv420p10le` is incompatible with profile surface \
         format `nv12`"
    );
}

#[test]
fn videotoolbox_decode_blocks_source_output_bit_depth_mismatch() {
    let profile = profile_videotoolbox_main10();
    let plan = plan_transcode_with_container(profile, source_hevc_8bit(), "mkv");

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        blocked_reason(&plan),
        "VideoToolbox decode source pixel format `yuv420p` is incompatible with output \
         pixel format `yuv420p10le`"
    );
}

#[test]
fn videotoolbox_decode_plans_matching_ten_bit_downscale() {
    let mut profile = profile_videotoolbox_main10();
    profile.max_width = Some(1920);
    profile.max_height = Some(1080);
    let mut source = source_hevc_2160_mkv();
    source.stream_summary["streams"][0]["pixel_format"] = serde_json::json!("yuv420p10le");
    source.stream_summary["streams"][0]["profile"] = serde_json::json!("Main 10");
    source.stream_summary["streams"][0]["hdr_format"] = serde_json::json!("none");

    let plan = plan_transcode_with_container(profile, source, "mkv");

    assert_eq!(node_status(&plan), NodeStatus::Planned);
}

fn profile_hevc_1080p_mkv() -> voom_core::TranscodeVideoProfile {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.pixel_format = Some("yuv420p".to_owned());
    profile.max_width = Some(1920);
    profile.max_height = Some(1080);
    profile
}

fn profile_videotoolbox_main10() -> voom_core::TranscodeVideoProfile {
    voom_core::TranscodeVideoProfile {
        name: "hevc-videotoolbox-main10".to_owned(),
        target_codec: "hevc".to_owned(),
        encoder: "hevc_videotoolbox".to_owned(),
        crf: None,
        cq: None,
        qp: None,
        bitrate_kbps: Some(8_000),
        preset: Some("default".to_owned()),
        tune: None,
        codec_profile: Some("main10".to_owned()),
        codec_level: None,
        pixel_format: Some("yuv420p10le".to_owned()),
        max_width: None,
        max_height: None,
        copy_compatible: false,
        decode: voom_core::VideoDecodeMode::video_toolbox(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        quality_target: None,
    }
}

fn profile_hevc_mp4() -> voom_core::TranscodeVideoProfile {
    voom_core::TranscodeVideoProfile::default_hevc()
}

fn profile_hevc_10bit() -> voom_core::TranscodeVideoProfile {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.codec_profile = Some("main10".to_owned());
    profile.pixel_format = Some("yuv420p10le".to_owned());
    profile
}

fn video_snapshot(
    container: &str,
    width: u32,
    height: u32,
    extra: &serde_json::Map<String, serde_json::Value>,
    non_video: &[serde_json::Value],
) -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(Some(container), Some("hevc"), Some(1));
    snapshot.width = Some(width);
    snapshot.height = Some(height);
    let mut video = serde_json::Map::new();
    video.insert("id".to_owned(), serde_json::json!("stream-0"));
    video.insert("index".to_owned(), serde_json::json!(0));
    video.insert("kind".to_owned(), serde_json::json!("video"));
    video.insert("codec_name".to_owned(), serde_json::json!("hevc"));
    video.insert("width".to_owned(), serde_json::json!(width));
    video.insert("height".to_owned(), serde_json::json!(height));
    for (key, value) in extra {
        video.insert(key.clone(), value.clone());
    }
    let mut streams = vec![serde_json::Value::Object(video)];
    streams.extend(non_video.iter().cloned());
    snapshot.stream_summary = serde_json::json!({
        "video_stream_count": 1,
        "streams": streams,
    });
    snapshot
}

fn video_extra(pairs: &[(&str, serde_json::Value)]) -> serde_json::Map<String, serde_json::Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn source_hevc_720_mkv() -> MediaSnapshotInput {
    video_snapshot(
        "mkv",
        1280,
        720,
        &video_extra(&[("pixel_format", serde_json::json!("yuv420p"))]),
        &[],
    )
}

fn source_hevc_2160_mkv() -> MediaSnapshotInput {
    video_snapshot(
        "mkv",
        3840,
        2160,
        &video_extra(&[("pixel_format", serde_json::json!("yuv420p"))]),
        &[],
    )
}

fn source_hevc_8bit() -> MediaSnapshotInput {
    video_snapshot(
        "mkv",
        1280,
        720,
        &video_extra(&[
            ("pixel_format", serde_json::json!("yuv420p")),
            ("profile", serde_json::json!("Main")),
        ]),
        &[],
    )
}

fn source_without_pixel_format() -> MediaSnapshotInput {
    video_snapshot("mkv", 1280, 720, &video_extra(&[]), &[])
}

fn source_two_video_streams() -> MediaSnapshotInput {
    let mut snapshot = source_hevc_720_mkv();
    let streams = snapshot
        .stream_summary
        .get_mut("streams")
        .and_then(serde_json::Value::as_array_mut)
        .unwrap();
    streams.push(serde_json::json!({
        "id": "stream-1", "index": 1, "kind": "video", "codec_name": "hevc"
    }));
    snapshot.stream_summary["video_stream_count"] = serde_json::json!(2);
    snapshot
}

fn source_with_ass_subtitle() -> MediaSnapshotInput {
    video_snapshot(
        "mkv",
        1280,
        720,
        &video_extra(&[("pixel_format", serde_json::json!("yuv420p"))]),
        &[serde_json::json!({
            "id": "stream-1", "index": 1, "kind": "subtitle", "codec_name": "ass"
        })],
    )
}

fn source_stream_missing_codec() -> MediaSnapshotInput {
    video_snapshot(
        "mkv",
        1280,
        720,
        &video_extra(&[("pixel_format", serde_json::json!("yuv420p"))]),
        &[serde_json::json!({"id": "stream-1", "index": 1, "kind": "audio"})],
    )
}

fn plan_transcode_with_container(
    profile: voom_core::TranscodeVideoProfile,
    snapshot: MediaSnapshotInput,
    container: &str,
) -> crate::ExecutionPlan {
    let policy = policy(CompiledOperation::TranscodeVideo(
        voom_policy::compiled::CompiledTranscodeVideoOperation {
            target_codec: profile.target_codec.clone(),
            container: container.to_owned(),
            profile: voom_policy::VideoProfileRef::Named(profile.name.clone()),
            resolved_profile: Some(profile),
        },
    ));
    generate_plan(request(policy, snapshot)).unwrap()
}

fn node_status(plan: &crate::ExecutionPlan) -> NodeStatus {
    plan.nodes[0].status
}

fn blocked_reason(plan: &crate::ExecutionPlan) -> &str {
    plan.nodes[0].status_reason.as_str()
}

fn resource_notes(plan: &crate::ExecutionPlan) -> Vec<String> {
    plan.nodes[0].resource_estimates.notes.clone()
}

#[test]
fn no_op_when_all_observable_constraints_satisfied() {
    let plan =
        plan_transcode_with_container(profile_hevc_1080p_mkv(), source_hevc_720_mkv(), "mkv");
    assert_eq!(node_status(&plan), NodeStatus::NoOp);
}

#[test]
fn planned_when_too_wide() {
    let plan =
        plan_transcode_with_container(profile_hevc_1080p_mkv(), source_hevc_2160_mkv(), "mkv");
    assert_eq!(node_status(&plan), NodeStatus::Planned);
}

#[test]
fn planned_on_container_change() {
    let plan = plan_transcode_with_container(profile_hevc_mp4(), source_hevc_720_mkv(), "mp4");
    assert_eq!(node_status(&plan), NodeStatus::Planned);
}

#[test]
fn planned_on_wrong_pixel_format_or_profile_level() {
    let plan = plan_transcode_with_container(profile_hevc_10bit(), source_hevc_8bit(), "mkv");
    assert_eq!(node_status(&plan), NodeStatus::Planned);
}

#[test]
fn blocked_insufficient_when_constrained_pixel_format_unknown() {
    let plan =
        plan_transcode_with_container(profile_hevc_10bit(), source_without_pixel_format(), "mkv");
    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
}

#[test]
fn blocked_unsupported_when_not_exactly_one_video_stream() {
    let plan = plan_transcode_with_container(profile_hevc_mp4(), source_two_video_streams(), "mp4");
    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(plan.diagnostics[0].code.as_str(), "unsupported_media_shape");
}

#[test]
fn blocked_when_mp4_target_has_incompatible_subtitle() {
    let plan = plan_transcode_with_container(profile_hevc_mp4(), source_with_ass_subtitle(), "mp4");
    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert!(blocked_reason(&plan).contains("ass"));
}

#[test]
fn blocked_insufficient_when_mp4_stream_inventory_underdescribed() {
    let plan =
        plan_transcode_with_container(profile_hevc_mp4(), source_stream_missing_codec(), "mp4");
    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
}

#[test]
fn blocked_insufficient_when_mp4_target_and_streams_array_absent() {
    // A snapshot with video_stream_count but no "streams" array is under-described
    // for an mp4 target — the gate must block rather than pass through.
    let mut snapshot = snapshot_with(Some("mkv"), Some("h264"), Some(1));
    snapshot.stream_summary = serde_json::json!({ "video_stream_count": 1 });
    let plan = plan_transcode_with_container(profile_hevc_mp4(), snapshot, "mp4");
    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
}

#[test]
fn resource_notes_are_format_stable() {
    let plan =
        plan_transcode_with_container(profile_hevc_1080p_mkv(), source_hevc_2160_mkv(), "mkv");
    let notes = resource_notes(&plan);
    assert!(notes.contains(&"encoder=libx265".to_owned()));
    assert!(notes.contains(&"speed=medium".to_owned()));
    assert!(notes.contains(&"cpu_cost=medium".to_owned()));
    assert!(notes.contains(&"crf=23".to_owned()));
    assert!(notes.contains(&"downscale=3840x2160->1920x1080".to_owned()));
}

/// Resource notes are operator-facing plan and compliance-report output, so a note
/// must state the quality parameter the profile actually carries. Deriving it as
/// `crf` else `cq.unwrap_or_default()` printed `cq=0` for a qp-domain profile — a
/// false statement about the profile, and one that names a knob `hevc_vaapi` has no
/// flag for. An absent value is never a stand-in for a present one.
#[test]
fn a_qp_domain_profile_notes_its_qp_and_never_a_zero_cq() {
    let plan = plan_transcode_with_container(
        profile_hevc_vaapi_p010(),
        vaapi_decode_source("hevc"),
        "mkv",
    );
    let notes = resource_notes(&plan);

    assert!(notes.contains(&"encoder=hevc_vaapi".to_owned()));
    assert!(notes.contains(&"qp=24".to_owned()), "notes: {notes:?}");
    assert!(
        !notes.iter().any(|note| note.starts_with("cq=")),
        "a qp-domain profile has no cq to report: {notes:?}"
    );
    assert!(
        !notes.iter().any(|note| note.starts_with("crf=")),
        "a qp-domain profile has no crf to report: {notes:?}"
    );
}

/// A cq-domain profile keeps reporting its own `cq`, so the exhaustive quality note
/// did not just move the defect to the NVIDIA backend.
#[test]
fn a_cq_domain_profile_notes_its_cq() {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.name = "hevc-nvenc".to_owned();
    profile.encoder = "hevc_nvenc".to_owned();
    profile.crf = None;
    profile.cq = Some(22);
    profile.preset = Some("p5".to_owned());
    profile.pixel_format = Some("yuv420p10le".to_owned());
    let plan = plan_transcode_with_container(profile, source_hevc_720_mkv(), "mkv");
    let notes = resource_notes(&plan);

    assert!(notes.contains(&"cq=22".to_owned()), "notes: {notes:?}");
    assert!(!notes.iter().any(|note| note.starts_with("crf=")));
    assert!(!notes.iter().any(|note| note.starts_with("qp=")));
}

/// The bitrate domain arrived with a fourth backend and the tuple match did not
/// grow an arm for it, so every `VideoToolbox` plan reported no quality parameter at
/// all. Driving the note off the descriptor's `QualityDomain` is what makes the
/// next domain a compile error instead of a silently empty note.
#[test]
fn a_bitrate_domain_profile_notes_its_bitrate() {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.name = "hevc-videotoolbox".to_owned();
    profile.encoder = "hevc_videotoolbox".to_owned();
    profile.crf = None;
    profile.bitrate_kbps = Some(8000);
    profile.preset = Some("default".to_owned());
    // Differs from the source, so a transcode is actually planned and there are
    // notes to assert on at all.
    profile.pixel_format = Some("yuv420p10le".to_owned());
    let plan = plan_transcode_with_container(profile, source_hevc_720_mkv(), "mkv");
    let notes = resource_notes(&plan);

    assert!(
        notes.contains(&"bitrate_kbps=8000".to_owned()),
        "notes: {notes:?}"
    );
    assert!(!notes.iter().any(|note| note.starts_with("crf=")));
    assert!(!notes.iter().any(|note| note.starts_with("cq=")));
    assert!(!notes.iter().any(|note| note.starts_with("qp=")));
}

/// `hevc_vaapi` has no verified scale filter, so a dimension cap on a VAAPI profile
/// is refused by the worker on every oversized source. Both are ordinary policy
/// fields, so without a plan-time gate the file became a ticket per attempt that no
/// device could satisfy — and the plan annotated it with a `downscale=` note
/// promising the very work the worker refuses.
#[test]
fn vaapi_blocks_a_dimension_cap_and_never_notes_a_downscale() {
    let mut profile = profile_hevc_vaapi();
    profile.max_width = Some(1280);
    profile.max_height = Some(720);
    let mut source = vaapi_decode_source("h264");
    source.width = Some(1920);
    source.height = Some(1080);

    let plan = plan_transcode_with_container(profile, source, "mkv");

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert!(
        blocked_reason(&plan).contains("no verified scale filter"),
        "{}",
        blocked_reason(&plan)
    );
    assert!(
        !resource_notes(&plan)
            .iter()
            .any(|note| note.starts_with("downscale=")),
        "a blocked VAAPI node must not promise a downscale: {:?}",
        resource_notes(&plan)
    );
}

/// The gate is VAAPI-only: a software profile still downscales and still says so.
#[test]
fn a_software_profile_keeps_its_downscale_note() {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.encoder = "libx265".to_owned();
    profile.crf = Some(23);
    profile.preset = Some("medium".to_owned());
    profile.max_width = Some(1280);
    profile.max_height = Some(720);
    let mut source = vaapi_decode_source("h264");
    source.width = Some(1920);
    source.height = Some(1080);

    let plan = plan_transcode_with_container(profile, source, "mkv");

    assert_eq!(node_status(&plan), NodeStatus::Planned);
    assert!(
        resource_notes(&plan).contains(&"downscale=1920x1080->1280x720".to_owned()),
        "notes: {:?}",
        resource_notes(&plan)
    );
}

/// PROBE — expected to fail if the surface-vs-file confusion reaches the planner.
#[test]
fn probe_conforming_vaapi_output_is_compliant() {
    let plan =
        plan_transcode_with_container(profile_hevc_vaapi(), vaapi_decode_source("hevc"), "mkv");
    assert_eq!(
        node_status(&plan),
        NodeStatus::NoOp,
        "reason: {}",
        plan.nodes[0].status_reason
    );
}

#[test]
fn downscale_note_emits_when_only_width_is_constrained() {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.pixel_format = Some("yuv420p".to_owned());
    profile.max_width = Some(1920);
    let plan = plan_transcode_with_container(profile, source_hevc_2160_mkv(), "mkv");
    let notes = resource_notes(&plan);
    assert!(notes.contains(&"downscale=3840x2160->1920x2160".to_owned()));
}

#[test]
fn transcode_video_node_payload_carries_profile_and_resolved_profile() {
    let plan = plan_transcode_with_container(profile_hevc_mp4(), source_hevc_720_mkv(), "mp4");
    let payload = &plan.nodes[0].operation_payload;
    assert_eq!(payload["profile"], "default-hevc");
    assert_eq!(payload["source_video_codec"], "hevc");
    assert_eq!(payload["source_video_pixel_format"], "yuv420p");
    assert!(payload["resolved_profile"].is_object());
    assert_eq!(payload["resolved_profile"]["encoder"], "libx265");
    assert_eq!(payload["resolved_profile"]["crf"], 23);
}

#[test]
fn transcode_video_blocks_when_profile_unresolved() {
    let policy = policy(CompiledOperation::TranscodeVideo(
        voom_policy::compiled::CompiledTranscodeVideoOperation {
            target_codec: "hevc".to_owned(),
            container: "mkv".to_owned(),
            profile: voom_policy::VideoProfileRef::Named("default-hevc".to_owned()),
            resolved_profile: None,
        },
    ));
    let result = generate_plan(request(policy, source_hevc_720_mkv()));
    let error = result.unwrap_err();
    assert_eq!(
        error.diagnostics[0].code,
        PlanningDiagnosticCode::InvalidPlanningRequest
    );
}

#[test]
fn unresolved_profile_reports_every_missing_snapshot() {
    let policy = policy(CompiledOperation::TranscodeVideo(
        voom_policy::compiled::CompiledTranscodeVideoOperation {
            target_codec: "hevc".to_owned(),
            container: "mkv".to_owned(),
            profile: voom_policy::VideoProfileRef::Named("default-hevc".to_owned()),
            resolved_profile: None,
        },
    ));
    let mut input = input_with_snapshot(source_hevc_720_mkv());
    input.media_snapshots.push(source_hevc_2160_mkv());

    let error = generate_plan(PlanningRequest {
        policy,
        input,
        context: PlanningContext::default(),
    })
    .unwrap_err();

    assert_eq!(error.diagnostics.len(), 2);
    assert!(
        error
            .diagnostics
            .iter()
            .all(|d| d.code == PlanningDiagnosticCode::InvalidPlanningRequest)
    );
}

#[test]
fn transcode_audio_plans_selected_aac_audio_to_opus() {
    let plan = generate_plan(request_with_transcode_audio(snapshot_with_audio_streams(
        Some("mp4"),
        &[
            audio_stream(1, "aac", "eng", Some(false)),
            audio_stream(2, "aac", "jpn", Some(false)),
        ],
    )))
    .unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeAudio
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(plan.nodes[0].operation_payload["type"], "transcode_audio");
    assert_eq!(plan.nodes[0].operation_payload["target_codec"], "opus");
    assert_eq!(plan.nodes[0].operation_payload["container"], "mkv");
    assert_eq!(
        plan.nodes[0].operation_payload["source_media_snapshot_id"],
        42
    );
    assert_eq!(
        plan.nodes[0]
            .capability_hints
            .operation_capability
            .as_deref(),
        Some("transcode_audio")
    );
}

#[test]
fn transcode_audio_no_ops_selected_opus_audio_in_mkv() {
    let plan = generate_plan(request_with_transcode_audio(snapshot_with_audio_streams(
        Some("mkv"),
        &[audio_stream(1, "opus", "eng", Some(false))],
    )))
    .unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeAudio
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
}

#[test]
fn transcode_audio_blocks_when_selector_matches_zero_audio_streams() {
    let plan = generate_plan(request_with_transcode_audio(snapshot_with_audio_streams(
        Some("mkv"),
        &[audio_stream(1, "aac", "jpn", Some(false))],
    )))
    .unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeAudio
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].operation_kind.as_deref(),
        Some("transcode_audio")
    );
}

#[test]
fn synthesize_audio_plans_stable_companions_in_source_stream_order() {
    let mut late = audio_stream(3, "eac3", "spa", Some(false));
    late["channels"] = serde_json::json!(6);
    let mut early = audio_stream(1, "eac3", "eng", Some(false));
    early["channels"] = serde_json::json!(6);
    let request =
        request_with_synthesize_audio(snapshot_with_audio_streams(Some("mkv"), &[late, early]));

    let first = generate_plan(request.clone()).unwrap();
    let second = generate_plan(request).unwrap();
    let payload = &first.nodes[0].operation_payload;

    assert_eq!(first.nodes[0].status, NodeStatus::Planned);
    assert_eq!(payload["type"], "synthesize_audio");
    assert_eq!(payload["operation_id"], first.nodes[0].node_id);
    let companions = payload["companions"].as_array().unwrap();
    assert_eq!(
        companions
            .iter()
            .map(|companion| companion["source_provider_stream_index"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
    for companion in companions {
        let id = companion["companion_id"].as_str().unwrap();
        assert!(id.starts_with("synth_companion_"));
        assert_eq!(companion["result_snapshot_stream_id"], id);
    }
    assert_eq!(payload, &second.nodes[0].operation_payload);
}

#[test]
fn synthesize_audio_says_that_the_track_already_exists() {
    let mut source = audio_stream(1, "eac3", "eng", Some(false));
    source["channels"] = serde_json::json!(6);
    let mut existing = audio_stream(2, "aac", "eng", Some(false));
    existing["channels"] = serde_json::json!(2);
    let plan = generate_plan(request_with_synthesize_audio(snapshot_with_audio_streams(
        Some("mkv"),
        &[source, existing],
    )))
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "every selected audio track already has a 2-channel aac track"
    );
    assert!(plan.diagnostics.is_empty());
}

#[test]
fn synthesize_audio_without_a_matching_source_is_a_no_op_without_an_error() {
    let mut stereo = audio_stream(1, "eac3", "eng", Some(false));
    stereo["channels"] = serde_json::json!(2);
    let mut request =
        request_with_synthesize_audio(snapshot_with_audio_streams(Some("mkv"), &[stereo]));
    request.policy = policy(CompiledOperation::SynthesizeAudio(
        voom_policy::compiled::CompiledSynthesizeAudioOperation {
            target_codec: "aac".to_owned(),
            container: "mkv".to_owned(),
            target_channels: 2,
            filter: Some(TrackFilter::Channels(
                voom_policy::compiled::ChannelsTrackFilter {
                    op: voom_policy::ComparisonOp::Gte,
                    value: 6,
                },
            )),
        },
    ));

    let plan = generate_plan(request).unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "no audio stream matches the synthesize source selector"
    );
    assert!(plan.diagnostics.is_empty(), "{:?}", plan.diagnostics);
}

#[test]
fn extract_audio_where_commentary_plans_for_exactly_one_known_commentary_stream() {
    let plan = generate_plan(request_with_extract_audio(snapshot_with_audio_streams(
        Some("mkv"),
        &[
            audio_stream(1, "aac", "eng", Some(false)),
            audio_stream(2, "aac", "eng", Some(true)),
        ],
    )))
    .unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::ExtractAudio
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(plan.nodes[0].operation_payload["type"], "extract_audio");
    assert_eq!(plan.nodes[0].operation_payload["target_codec"], "opus");
    assert_eq!(plan.nodes[0].operation_payload["container"], "ogg");
    assert_eq!(
        plan.nodes[0].operation_payload["operation_id"],
        plan.nodes[0].node_id
    );
    assert_eq!(
        plan.nodes[0].operation_payload["outputs"],
        serde_json::json!([{
            "output_id": plan.nodes[0].operation_payload["outputs"][0]["output_id"],
            "source_snapshot_stream_id": "stream-2",
            "source_provider_stream_index": 2,
            "name_suffix": "stream-2.opus.ogg",
            "bundle_role": "commentary_audio"
        }])
    );
    assert_eq!(
        plan.nodes[0]
            .capability_hints
            .operation_capability
            .as_deref(),
        Some("extract_audio")
    );
}

#[test]
fn bare_extract_audio_plans_all_matches_in_provider_stream_order() {
    let snapshot = snapshot_with_audio_streams(
        Some("mkv"),
        &[
            audio_stream(3, "aac", "spa", Some(false)),
            audio_stream(1, "aac", "eng", Some(false)),
            audio_stream(2, "aac", "jpn", Some(true)),
        ],
    );
    let request = request(
        policy(CompiledOperation::ExtractAudio(
            voom_policy::compiled::CompiledExtractAudioOperation {
                target_codec: "opus".to_owned(),
                container: "ogg".to_owned(),
                filter: None,
            },
        )),
        snapshot,
    );

    let first = generate_plan(request.clone()).unwrap();
    let second = generate_plan(request).unwrap();

    assert_eq!(first.nodes[0].status, NodeStatus::Planned);
    assert_eq!(
        first.nodes[0].operation_payload["operation_id"],
        first.nodes[0].node_id
    );
    assert_eq!(
        first.nodes[0].operation_payload["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|output| output["source_provider_stream_index"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        first.nodes[0].operation_payload["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|output| output["source_snapshot_stream_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["stream-1", "stream-2", "stream-3"]
    );
    assert!(
        first.nodes[0].operation_payload["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|output| output["name_suffix"].as_str().unwrap())
            .eq([
                "stream-1.opus.ogg",
                "stream-2.opus.ogg",
                "stream-3.opus.ogg"
            ])
    );
    assert_eq!(
        first.nodes[0].operation_payload,
        second.nodes[0].operation_payload
    );
}

#[test]
fn plural_extract_audio_names_are_unique_after_sanitization_and_case_folding() {
    let streams = [
        named_audio_stream("Audio/1", 1),
        named_audio_stream("audio:1", 2),
    ];
    let plan = generate_plan(request(
        policy(CompiledOperation::ExtractAudio(
            voom_policy::compiled::CompiledExtractAudioOperation {
                target_codec: "opus".to_owned(),
                container: "ogg".to_owned(),
                filter: None,
            },
        )),
        snapshot_with_audio_streams(Some("mkv"), &streams),
    ))
    .unwrap();
    let names = plan.nodes[0].operation_payload["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|output| output["name_suffix"].as_str().unwrap().to_ascii_lowercase())
        .collect::<std::collections::BTreeSet<_>>();

    assert_eq!(names.len(), 2);
    assert!(names.iter().all(|name| name.ends_with(".opus.ogg")));
}

#[test]
fn extract_audio_blocks_on_zero_unknown_role_or_duplicate_provider_index() {
    assert_extract_audio_blocked(snapshot_with_audio_streams(
        Some("mkv"),
        &[audio_stream(1, "aac", "eng", Some(false))],
    ));
    assert_extract_audio_blocked(snapshot_with_audio_streams(
        Some("mkv"),
        &[audio_stream(1, "aac", "eng", None)],
    ));
    let mut duplicate_index = audio_stream(2, "aac", "eng", Some(true));
    duplicate_index["index"] = serde_json::json!(1);
    assert_extract_audio_blocked(snapshot_with_audio_streams(
        Some("mkv"),
        &[audio_stream(1, "aac", "eng", Some(true)), duplicate_index],
    ));
}

fn assert_extract_audio_blocked(snapshot: MediaSnapshotInput) {
    let plan = generate_plan(request_with_extract_audio(snapshot)).unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::ExtractAudio
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(plan.summary.blocked_node_count, 1);
}

// ---- #273: verify artifact ------------------------------------------------

#[test]
fn verify_artifact_plans_a_worker_node_routed_to_verify_capability() {
    let plan = generate_plan(request(
        policy(CompiledOperation::VerifyArtifact(
            voom_policy::compiled::CompiledVerifyArtifactOperation {},
        )),
        snapshot_mkv_with_video_audio_subtitle(),
    ))
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::VerifyArtifact
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(plan.nodes[0].operation_payload["type"], "verify_artifact");
    assert_eq!(
        plan.nodes[0]
            .capability_hints
            .operation_capability
            .as_deref(),
        Some("verify_artifact")
    );
    assert_eq!(plan.summary.executable_node_count, 1);
}

#[test]
fn verify_artifact_payload_carries_source_media_snapshot_id_when_available() {
    let mut snapshot = snapshot_mkv_with_video_audio_subtitle();
    snapshot.existing_media_snapshot_id = Some(MediaSnapshotId(77));

    let plan = generate_plan(request(
        policy(CompiledOperation::VerifyArtifact(
            voom_policy::compiled::CompiledVerifyArtifactOperation {},
        )),
        snapshot,
    ))
    .unwrap();

    assert_eq!(
        plan.nodes[0].operation_payload["source_media_snapshot_id"],
        77
    );
}

#[test]
fn verify_artifact_plans_even_without_stream_facts() {
    // Verification targets the produced artifact, not the source snapshot's
    // streams, so a fact-poor snapshot still yields a planned node rather than a
    // blocked one.
    let plan = generate_plan(request(
        policy(CompiledOperation::VerifyArtifact(
            voom_policy::compiled::CompiledVerifyArtifactOperation {},
        )),
        snapshot_with(None, None, None),
    ))
    .unwrap();

    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert!(plan.diagnostics.is_empty());
}

#[test]
fn verify_phase_after_normalize_links_a_dependency_edge() {
    let policy = compiled_policy_with_phases(&[
        (
            "normalize",
            vec![CompiledOperation::SetContainer(
                voom_policy::compiled::CompiledSetContainerOperation {
                    container: "mkv".to_owned(),
                },
            )],
        ),
        (
            "verify",
            vec![CompiledOperation::VerifyArtifact(
                voom_policy::compiled::CompiledVerifyArtifactOperation {},
            )],
        ),
    ]);

    let plan = generate_plan(request(policy, snapshot_with_streams(Some("mp4")))).unwrap();

    let verify = plan
        .nodes
        .iter()
        .find(|node| node.operation_kind == PlanOperationKind::VerifyArtifact)
        .unwrap();
    assert_eq!(verify.phase_name, "verify");
    assert_eq!(verify.status, NodeStatus::Planned);
    assert!(
        plan.edges
            .iter()
            .any(|edge| edge.to_node_id == verify.node_id),
        "verify node should depend on the normalize node"
    );
}

fn assert_transcode_blocked(snapshot: MediaSnapshotInput) {
    let plan = generate_plan(request_with_transcode(snapshot)).unwrap();

    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeVideo
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(plan.summary.blocked_node_count, 1);
    assert_eq!(plan.diagnostics.len(), 1);
}

fn snapshot_with_audio_streams(
    container: Option<&str>,
    audio_streams: &[serde_json::Value],
) -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(container, Some("h264"), Some(1));
    let mut streams = vec![serde_json::json!({
        "id": "stream-0",
        "index": 0,
        "kind": "video",
        "codec_name": "h264"
    })];
    streams.extend_from_slice(audio_streams);
    snapshot.stream_summary = serde_json::json!({
        "video_stream_count": 1,
        "streams": streams
    });
    snapshot.existing_media_snapshot_id = Some(MediaSnapshotId(42));
    snapshot
}

fn audio_stream(
    index: u32,
    codec: &str,
    language: &str,
    commentary: Option<bool>,
) -> serde_json::Value {
    let mut stream = serde_json::json!({
        "id": format!("stream-{index}"),
        "index": index,
        "kind": "audio",
        "codec_name": codec,
        "language": language,
        "title": format!("Audio {index}"),
        "channels": 2
    });
    if let Some(commentary) = commentary {
        stream["disposition"] = serde_json::json!({
            "default": false,
            "forced": false,
            "commentary": commentary
        });
    }
    stream
}

fn named_audio_stream(id: &str, index: u32) -> serde_json::Value {
    let mut stream = audio_stream(index, "aac", "eng", Some(false));
    stream["id"] = serde_json::json!(id);
    stream
}

#[test]
fn policy_warnings_are_visible_in_plan_output() {
    let mut compiled = policy(CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    ));
    compiled.warnings.push(PolicyDiagnostic::warning(
        DiagnosticCode::UnknownExtensionNamespace,
        DiagnosticStage::Validate,
        SourceSpan::new(7, 21),
        SourceLocation { line: 1, column: 8 },
        "plugin namespace is not registered",
    ));

    let plan = generate_plan(PlanningRequest {
        policy: compiled,
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(
        plan.warnings,
        vec!["policy:unknown_extension_namespace:plugin namespace is not registered".to_owned()]
    );
}

#[test]
fn phase_skip_if_true_suppresses_phase_operations() {
    let mut compiled = policy(CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    ));
    compiled.phases[0].skip_if = Some(CompiledCondition::FieldComparison(
        voom_policy::compiled::CompiledFieldComparisonCondition {
            path: vec!["container".to_owned(), "name".to_owned()],
            op: ComparisonOp::Eq,
            value: CompiledValue::String(voom_policy::compiled::CompiledStringValue {
                value: "mp4".to_owned(),
            }),
        },
    ));

    let skipped = generate_plan(PlanningRequest {
        policy: compiled.clone(),
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();
    assert!(skipped.nodes.is_empty());
    assert!(skipped.diagnostics.is_empty());

    let not_skipped = generate_plan(PlanningRequest {
        policy: compiled,
        input: input(Some("avi")),
        context: PlanningContext::default(),
    })
    .unwrap();
    assert_eq!(not_skipped.nodes.len(), 1);
    assert_eq!(not_skipped.nodes[0].status, NodeStatus::Planned);
}

#[test]
fn unresolved_phase_run_if_blocks_phase_operations() {
    let mut compiled = policy(CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    ));
    compiled.phases[0].run_if = Some(CompiledRunIf {
        trigger: RunIfTrigger::Modified,
        phase: "inspect".to_owned(),
    });

    let plan = generate_plan(PlanningRequest {
        policy: compiled,
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::SetContainer
    );
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
}

#[test]
fn plan_id_includes_schema_version_identity() {
    let request = |schema_version| PlanningRequest {
        policy: policy(CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )),
        input: input(Some("mp4")),
        context: PlanningContext {
            schema_version,
            ..PlanningContext::default()
        },
    };

    let schema_one = generate_plan(request(1)).unwrap();
    let schema_two = generate_plan(request(2)).unwrap();

    assert_ne!(schema_one.plan_id, schema_two.plan_id);
    assert_ne!(schema_one.plan_hash, schema_two.plan_hash);
}

#[test]
fn unresolved_condition_emits_blocked_node_for_nested_operation() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::Conditional(
            voom_policy::compiled::CompiledConditionalOperation {
                condition: CompiledCondition::Predicate(
                    voom_policy::compiled::CompiledPredicateCondition {
                        name: "external_host_state".to_owned(),
                    },
                ),
                operations: vec![CompiledOperation::SetContainer(
                    voom_policy::compiled::CompiledSetContainerOperation {
                        container: "mkv".to_owned(),
                    },
                )],
            },
        )),
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::SetContainer
    );
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
}

#[test]
fn published_exists_condition_uses_known_stream_inventory() {
    let snapshot = snapshot_mkv_with_untagged_audio();

    assert_eq!(
        evaluate_condition(&exists_condition(TrackTarget::Audio), &snapshot),
        ConditionEval::Matched
    );
    assert_eq!(
        evaluate_condition(&exists_condition(TrackTarget::Subtitle), &snapshot),
        ConditionEval::NotMatched
    );
}

#[test]
fn published_count_condition_covers_zero_and_every_numeric_boundary() {
    let snapshot = snapshot_mkv_with_untagged_audio();
    let cases = [
        (ComparisonOp::Eq, 2, ConditionEval::Matched),
        (ComparisonOp::Eq, 1, ConditionEval::NotMatched),
        (ComparisonOp::Ne, 1, ConditionEval::Matched),
        (ComparisonOp::Ne, 2, ConditionEval::NotMatched),
        (ComparisonOp::Lt, 3, ConditionEval::Matched),
        (ComparisonOp::Lt, 2, ConditionEval::NotMatched),
        (ComparisonOp::Lte, 2, ConditionEval::Matched),
        (ComparisonOp::Lte, 1, ConditionEval::NotMatched),
        (ComparisonOp::Gt, 1, ConditionEval::Matched),
        (ComparisonOp::Gt, 2, ConditionEval::NotMatched),
        (ComparisonOp::Gte, 2, ConditionEval::Matched),
        (ComparisonOp::Gte, 3, ConditionEval::NotMatched),
    ];

    for (op, value, expected) in cases {
        assert_eq!(
            evaluate_condition(&count_condition(TrackTarget::Audio, op, value), &snapshot),
            expected,
            "audio count comparison {op:?} {value}"
        );
    }

    let empty = snapshot_with_stream_inventory(&serde_json::json!([]));
    assert_eq!(
        evaluate_condition(
            &count_condition(TrackTarget::Subtitle, ComparisonOp::Eq, 0),
            &empty
        ),
        ConditionEval::Matched
    );
}

#[test]
fn published_stream_conditions_distinguish_empty_from_unavailable_inventory() {
    let empty = snapshot_with_stream_inventory(&serde_json::json!([]));
    assert_eq!(
        evaluate_condition(&exists_condition(TrackTarget::Audio), &empty),
        ConditionEval::NotMatched
    );

    let unavailable = [
        serde_json::json!({}),
        serde_json::json!({"streams": null}),
        serde_json::json!({"streams": "not-an-array"}),
        serde_json::json!({"streams": [{}]}),
        serde_json::json!({
            "streams": [
                {"id": "duplicate", "index": 0, "kind": "audio"},
                {"id": "duplicate", "index": 1, "kind": "subtitle"}
            ]
        }),
    ];
    for stream_summary in unavailable {
        let mut snapshot = snapshot_with(Some("mkv"), None, None);
        snapshot.stream_summary = stream_summary;
        assert_eq!(
            evaluate_condition(&exists_condition(TrackTarget::Audio), &snapshot),
            ConditionEval::Unknown
        );
        assert_eq!(
            evaluate_condition(
                &count_condition(TrackTarget::Subtitle, ComparisonOp::Eq, 0),
                &snapshot
            ),
            ConditionEval::Unknown
        );
    }
}

#[test]
fn published_stream_conditions_preserve_three_valued_boolean_composition() {
    let unavailable = snapshot_with(Some("mkv"), None, None);
    let unknown = exists_condition(TrackTarget::Audio);

    assert_eq!(
        evaluate_condition(
            &CompiledCondition::Not(voom_policy::compiled::CompiledNotCondition {
                inner: Box::new(unknown.clone()),
            }),
            &unavailable
        ),
        ConditionEval::Unknown
    );
    assert_eq!(
        evaluate_condition(
            &CompiledCondition::And(voom_policy::compiled::CompiledAndCondition {
                conditions: vec![container_is("mp4"), unknown.clone()],
            }),
            &unavailable
        ),
        ConditionEval::NotMatched
    );
    assert_eq!(
        evaluate_condition(
            &CompiledCondition::And(voom_policy::compiled::CompiledAndCondition {
                conditions: vec![container_is("mkv"), unknown.clone()],
            }),
            &unavailable
        ),
        ConditionEval::Unknown
    );
    assert_eq!(
        evaluate_condition(
            &CompiledCondition::Or(voom_policy::compiled::CompiledOrCondition {
                conditions: vec![container_is("mkv"), unknown.clone()],
            }),
            &unavailable
        ),
        ConditionEval::Matched
    );
    assert_eq!(
        evaluate_condition(
            &CompiledCondition::Or(voom_policy::compiled::CompiledOrCondition {
                conditions: vec![container_is("mp4"), unknown],
            }),
            &unavailable
        ),
        ConditionEval::Unknown
    );
}

#[test]
fn published_stream_condition_outcomes_propagate_through_when_and_skip() {
    let snapshot = snapshot_mp4_with_untagged_audio();
    let operation =
        CompiledOperation::SetContainer(voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        });
    let when_true = generate_plan(request(
        policy(CompiledOperation::Conditional(
            voom_policy::compiled::CompiledConditionalOperation {
                condition: exists_condition(TrackTarget::Audio),
                operations: vec![operation.clone()],
            },
        )),
        snapshot.clone(),
    ))
    .unwrap();
    let when_false = generate_plan(request(
        policy(CompiledOperation::Conditional(
            voom_policy::compiled::CompiledConditionalOperation {
                condition: exists_condition(TrackTarget::Subtitle),
                operations: vec![operation.clone()],
            },
        )),
        snapshot.clone(),
    ))
    .unwrap();

    assert_eq!(when_true.nodes.len(), 1);
    assert_eq!(when_true.nodes[0].status, NodeStatus::Planned);
    assert!(when_false.nodes.is_empty());

    let mut skip_true = policy(operation.clone());
    skip_true.phases[0].skip_if = Some(count_condition(TrackTarget::Audio, ComparisonOp::Eq, 2));
    let mut skip_false = policy(operation);
    skip_false.phases[0].skip_if =
        Some(count_condition(TrackTarget::Subtitle, ComparisonOp::Gt, 0));

    assert!(
        generate_plan(request(skip_true, snapshot.clone()))
            .unwrap()
            .nodes
            .is_empty()
    );
    let planned = generate_plan(request(skip_false, snapshot)).unwrap();
    assert_eq!(planned.nodes.len(), 1);
    assert_eq!(planned.nodes[0].status, NodeStatus::Planned);
}

#[test]
fn published_stream_condition_outcomes_propagate_through_both_rule_modes() {
    let snapshot = snapshot_mp4_with_untagged_audio();
    let set_container =
        CompiledOperation::SetContainer(voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        });
    let first = policy(CompiledOperation::Rules(
        voom_policy::compiled::CompiledRulesOperation {
            mode: RuleMatchMode::First,
            rules: vec![
                rule(
                    "no-subtitles",
                    Some(count_condition(TrackTarget::Subtitle, ComparisonOp::Gt, 0)),
                    vec![CompiledOperation::ClearTags(
                        voom_policy::compiled::CompiledClearTagsOperation {},
                    )],
                ),
                rule(
                    "has-audio",
                    Some(exists_condition(TrackTarget::Audio)),
                    vec![set_container.clone()],
                ),
                rule(
                    "not-reached",
                    None,
                    vec![CompiledOperation::ClearTags(
                        voom_policy::compiled::CompiledClearTagsOperation {},
                    )],
                ),
            ],
        },
    ));
    let all = policy(CompiledOperation::Rules(
        voom_policy::compiled::CompiledRulesOperation {
            mode: RuleMatchMode::All,
            rules: vec![
                rule(
                    "has-audio",
                    Some(exists_condition(TrackTarget::Audio)),
                    vec![set_container],
                ),
                rule(
                    "has-subtitles",
                    Some(exists_condition(TrackTarget::Subtitle)),
                    vec![CompiledOperation::ClearTags(
                        voom_policy::compiled::CompiledClearTagsOperation {},
                    )],
                ),
            ],
        },
    ));

    for plan in [
        generate_plan(request(first, snapshot.clone())).unwrap(),
        generate_plan(request(all, snapshot)).unwrap(),
    ] {
        assert_eq!(plan.nodes.len(), 1);
        assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
        assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    }
}

#[test]
fn track_operations_block_when_snapshot_stream_facts_are_missing() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::KeepTracks(
            voom_policy::compiled::CompiledKeepTracksOperation {
                target: TrackTarget::Audio,
                filter: None,
            },
        )),
        input: input(Some("mkv")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::Remux);
    assert_eq!(plan.summary.blocked_node_count, 1);
    assert_eq!(plan.diagnostics.len(), 1);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::InsufficientSnapshotFacts
    );
}

#[test]
fn tag_operations_emit_blocked_nodes_instead_of_disappearing() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::ClearTags(
            voom_policy::compiled::CompiledClearTagsOperation {},
        )),
        input: input(Some("mkv")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(plan.nodes[0].operation_kind, PlanOperationKind::ClearTags);
    assert_eq!(plan.summary.blocked_node_count, 1);
    assert_eq!(plan.diagnostics.len(), 1);
}

#[test]
fn phase_depends_on_creates_stable_edges() {
    let mut compiled = policy(CompiledOperation::SetContainer(
        voom_policy::compiled::CompiledSetContainerOperation {
            container: "mkv".to_owned(),
        },
    ));
    compiled.phases.push(CompiledPhase {
        name: "verify".to_owned(),
        depends_on: vec!["normalize".to_owned()],
        run_if: None,
        skip_if: None,
        on_error: None,
        operations: vec![CompiledOperation::ClearTags(
            voom_policy::compiled::CompiledClearTagsOperation {},
        )],
    });
    compiled.phase_order = vec!["normalize".to_owned(), "verify".to_owned()];

    let plan = generate_plan(PlanningRequest {
        policy: compiled,
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 2);
    assert_eq!(plan.edges.len(), 1);
    assert_eq!(
        plan.edges[0].dependency_kind,
        DependencyKind::PhaseDependsOn
    );
    assert_eq!(plan.edges[0].from_node_id, plan.nodes[0].node_id);
    assert_eq!(plan.edges[0].to_node_id, plan.nodes[1].node_id);
}

#[test]
fn container_name_condition_selects_resolved_branch() {
    let plan_for = |container| {
        generate_plan(PlanningRequest {
            policy: policy(CompiledOperation::Conditional(
                voom_policy::compiled::CompiledConditionalOperation {
                    condition: CompiledCondition::FieldComparison(
                        voom_policy::compiled::CompiledFieldComparisonCondition {
                            path: vec!["container".to_owned(), "name".to_owned()],
                            op: ComparisonOp::Eq,
                            value: CompiledValue::String(
                                voom_policy::compiled::CompiledStringValue {
                                    value: "mp4".to_owned(),
                                },
                            ),
                        },
                    ),
                    operations: vec![CompiledOperation::SetContainer(
                        voom_policy::compiled::CompiledSetContainerOperation {
                            container: "mkv".to_owned(),
                        },
                    )],
                },
            )),
            input: input(Some(container)),
            context: PlanningContext::default(),
        })
        .unwrap()
    };

    let matching = plan_for("mp4");
    assert_eq!(matching.nodes.len(), 1);
    assert_eq!(matching.nodes[0].status, NodeStatus::Planned);

    let non_matching = plan_for("mkv");
    assert!(non_matching.nodes.is_empty());
    assert!(non_matching.diagnostics.is_empty());
}

#[test]
fn missing_condition_field_blocks_nested_operation() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::Conditional(
            voom_policy::compiled::CompiledConditionalOperation {
                condition: CompiledCondition::FieldComparison(
                    voom_policy::compiled::CompiledFieldComparisonCondition {
                        path: vec!["video".to_owned(), "codec".to_owned()],
                        op: ComparisonOp::Eq,
                        value: CompiledValue::String(voom_policy::compiled::CompiledStringValue {
                            value: "hevc".to_owned(),
                        }),
                    },
                ),
                operations: vec![CompiledOperation::SetContainer(
                    voom_policy::compiled::CompiledSetContainerOperation {
                        container: "mkv".to_owned(),
                    },
                )],
            },
        )),
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::SetContainer
    );
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
}

#[test]
fn unsupported_condition_comparison_blocks_nested_operation() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::Conditional(
            voom_policy::compiled::CompiledConditionalOperation {
                condition: CompiledCondition::FieldComparison(
                    voom_policy::compiled::CompiledFieldComparisonCondition {
                        path: vec!["container".to_owned(), "name".to_owned()],
                        op: ComparisonOp::Lt,
                        value: CompiledValue::String(voom_policy::compiled::CompiledStringValue {
                            value: "mkv".to_owned(),
                        }),
                    },
                ),
                operations: vec![CompiledOperation::SetContainer(
                    voom_policy::compiled::CompiledSetContainerOperation {
                        container: "mkv".to_owned(),
                    },
                )],
            },
        )),
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::SetContainer
    );
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
}

#[test]
fn rules_first_uses_first_matching_rule_only() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::Rules(
            voom_policy::compiled::CompiledRulesOperation {
                mode: RuleMatchMode::First,
                rules: vec![
                    rule(
                        "wrong-container",
                        Some(container_is("avi")),
                        vec![CompiledOperation::ClearTags(
                            voom_policy::compiled::CompiledClearTagsOperation {},
                        )],
                    ),
                    rule(
                        "matching-container",
                        Some(container_is("mp4")),
                        vec![transcode_video()],
                    ),
                    rule(
                        "not-reached",
                        None,
                        vec![CompiledOperation::ClearTags(
                            voom_policy::compiled::CompiledClearTagsOperation {},
                        )],
                    ),
                ],
            },
        )),
        input: transcodable_input("mp4"),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeVideo
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
}

#[test]
fn rules_all_preserves_matching_rule_order() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::Rules(
            voom_policy::compiled::CompiledRulesOperation {
                mode: RuleMatchMode::All,
                rules: vec![
                    rule(
                        "transcode",
                        Some(container_is("mp4")),
                        vec![transcode_video()],
                    ),
                    rule(
                        "clear-tags",
                        Some(container_is("mp4")),
                        vec![CompiledOperation::ClearTags(
                            voom_policy::compiled::CompiledClearTagsOperation {},
                        )],
                    ),
                ],
            },
        )),
        input: transcodable_input("mp4"),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 2);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeVideo
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Planned);
    assert_eq!(plan.nodes[1].operation_kind, PlanOperationKind::ClearTags);
    assert_eq!(plan.nodes[1].status, NodeStatus::Blocked);
}

#[test]
fn rules_unknown_condition_blocks_nested_leaf_operation() {
    let plan = generate_plan(PlanningRequest {
        policy: policy(CompiledOperation::Rules(
            voom_policy::compiled::CompiledRulesOperation {
                mode: RuleMatchMode::First,
                rules: vec![rule(
                    "host-state",
                    Some(CompiledCondition::Predicate(
                        voom_policy::compiled::CompiledPredicateCondition {
                            name: "external_host_state".to_owned(),
                        },
                    )),
                    vec![transcode_video()],
                )],
            },
        )),
        input: input(Some("mp4")),
        context: PlanningContext::default(),
    })
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::TranscodeVideo
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );
}

#[test]
fn plan_phase_plans_only_the_named_phase() {
    let policy = compiled_policy_with_phases(&[
        (
            "normalize",
            vec![CompiledOperation::SetContainer(
                voom_policy::compiled::CompiledSetContainerOperation {
                    container: "mkv".to_owned(),
                },
            )],
        ),
        (
            "tracks",
            vec![CompiledOperation::KeepTracks(
                voom_policy::compiled::CompiledKeepTracksOperation {
                    target: TrackTarget::Audio,
                    filter: Some(TrackFilter::LanguageIn(
                        voom_policy::compiled::LanguageInTrackFilter {
                            values: vec!["eng".to_owned()],
                        },
                    )),
                },
            )],
        ),
    ]);

    let tracks_plan = plan_phase(
        request(policy.clone(), snapshot_mp4_with_video_audio_subtitle()),
        "tracks",
    )
    .unwrap();

    assert!(!tracks_plan.nodes.is_empty());
    assert!(
        tracks_plan
            .nodes
            .iter()
            .all(|node| node.phase_name == "tracks"),
        "plan_phase must emit nodes only for the named phase"
    );

    let normalize_plan = plan_phase(
        request(policy, snapshot_mp4_with_video_audio_subtitle()),
        "normalize",
    )
    .unwrap();
    assert!(!normalize_plan.nodes.is_empty());
    assert!(
        normalize_plan
            .nodes
            .iter()
            .all(|node| node.phase_name == "normalize")
    );
}

#[test]
fn plan_phase_reevaluates_skip_if_against_supplied_snapshot() {
    let mut policy = compiled_policy_with_phases(&[(
        "normalize",
        vec![CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )],
    )]);
    policy.phases[0].skip_if = Some(container_is("mp4"));

    let skipped = plan_phase(
        request(policy.clone(), snapshot_with(Some("mp4"), None, None)),
        "normalize",
    )
    .unwrap();
    assert!(
        skipped.nodes.is_empty(),
        "a skipped phase produces no nodes"
    );
    assert!(skipped.diagnostics.is_empty());

    let planned = plan_phase(
        request(policy, snapshot_with(Some("avi"), None, None)),
        "normalize",
    )
    .unwrap();
    assert_eq!(planned.nodes.len(), 1);
    assert_eq!(planned.nodes[0].status, NodeStatus::Planned);
}

#[test]
fn plan_phase_leaves_run_if_resolution_to_the_coordinator() {
    let mut policy = compiled_policy_with_phases(&[(
        "normalize",
        vec![CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )],
    )]);
    policy.phases[0].run_if = Some(CompiledRunIf {
        trigger: RunIfTrigger::Completed,
        phase: "inspect".to_owned(),
    });

    let mp4 = plan_phase(
        request(policy.clone(), snapshot_with(Some("mp4"), None, None)),
        "normalize",
    )
    .unwrap();
    assert_eq!(mp4.nodes[0].status, NodeStatus::Blocked);

    let avi = plan_phase(
        request(policy, snapshot_with(Some("avi"), None, None)),
        "normalize",
    )
    .unwrap();
    assert_eq!(avi.nodes[0].status, NodeStatus::Blocked);
}

#[test]
fn planner_entry_points_reject_unpublished_condition_in_later_phase() {
    let mut policy = compiled_policy_with_phases(&[
        (
            "normalize",
            vec![CompiledOperation::SetContainer(
                voom_policy::compiled::CompiledSetContainerOperation {
                    container: "mkv".to_owned(),
                },
            )],
        ),
        ("tracks", Vec::new()),
    ]);
    policy.phases[1].skip_if = Some(CompiledCondition::Exists(
        voom_policy::compiled::CompiledExistsCondition {
            target: TrackTarget::Video,
            filter: None,
        },
    ));
    let snapshot = snapshot_mp4_with_video_audio_subtitle();

    let complete = generate_plan(request(policy.clone(), snapshot.clone())).unwrap_err();
    let one_phase = plan_phase(request(policy, snapshot), "normalize").unwrap_err();

    assert_eq!(complete.diagnostics, one_phase.diagnostics);
    assert_eq!(
        complete.diagnostics[0].code,
        PlanningDiagnosticCode::InvalidPlanningRequest
    );
    assert!(
        complete.diagnostics[0]
            .message
            .starts_with("unpublished compiled stream condition at")
    );
    assert!(
        complete.diagnostics[0]
            .message
            .contains("phase[1:\"tracks\"].skip_if")
    );
}

#[test]
fn plan_phase_unplannable_operation_yields_blocked_node_and_diagnostic() {
    let policy = compiled_policy_with_phases(&[(
        "audio",
        vec![CompiledOperation::ExtractAudio(
            voom_policy::compiled::CompiledExtractAudioOperation {
                target_codec: "opus".to_owned(),
                container: "ogg".to_owned(),
                filter: Some(TrackFilter::LanguageIn(
                    voom_policy::compiled::LanguageInTrackFilter {
                        values: vec!["jpn".to_owned()],
                    },
                )),
            },
        )],
    )]);

    let plan = plan_phase(
        request(policy, snapshot_mkv_with_video_audio_subtitle()),
        "audio",
    )
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(
        plan.nodes[0].operation_kind,
        PlanOperationKind::ExtractAudio
    );
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert!(
        plan.diagnostics
            .iter()
            .any(|diagnostic| diagnostic.phase_name.as_deref() == Some("audio")),
        "the blocking diagnostic must name the phase the coordinator blocks"
    );
}

#[test]
fn plan_phase_rejects_phase_not_in_phase_order() {
    let policy = compiled_policy_with_phases(&[(
        "normalize",
        vec![CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )],
    )]);

    let error: PlanGenerationError = plan_phase(
        request(policy, snapshot_with(Some("mp4"), None, None)),
        "ghost",
    )
    .unwrap_err();

    assert_eq!(
        error.diagnostics[0].code,
        PlanningDiagnosticCode::InvalidPlanningRequest
    );
    assert!(error.diagnostics[0].message.contains("ghost"));
}

#[test]
fn plan_phase_rejects_phase_declared_in_order_but_missing_from_phases() {
    let mut policy = compiled_policy_with_phases(&[(
        "normalize",
        vec![CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )],
    )]);
    // An internally inconsistent policy: the name is bounded by phase_order but
    // has no phase body to plan. Fail loud rather than returning a node-less
    // plan a coordinator could misread as a legitimately skipped phase.
    policy.phases.clear();

    let error = plan_phase(
        request(policy, snapshot_with(Some("mp4"), None, None)),
        "normalize",
    )
    .unwrap_err();

    assert_eq!(
        error.diagnostics[0].code,
        PlanningDiagnosticCode::InvalidPlanningRequest
    );
    assert!(error.diagnostics[0].message.contains("normalize"));
}

#[test]
fn plan_phase_blocks_phase_when_run_if_facts_are_insufficient() {
    let mut policy = compiled_policy_with_phases(&[(
        "normalize",
        vec![CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )],
    )]);
    policy.phases[0].run_if = Some(CompiledRunIf {
        trigger: RunIfTrigger::Modified,
        phase: "inspect".to_owned(),
    });

    let plan = plan_phase(
        request(policy, snapshot_with(Some("mp4"), None, None)),
        "normalize",
    )
    .unwrap();

    assert_eq!(plan.nodes.len(), 1);
    assert_eq!(plan.nodes[0].status, NodeStatus::Blocked);
    assert_eq!(
        plan.diagnostics[0].code,
        PlanningDiagnosticCode::InsufficientSnapshotFacts
    );
}

#[test]
fn plan_phase_is_deterministic_for_same_inputs() {
    let policy = compiled_policy_with_phases(&[(
        "normalize",
        vec![CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )],
    )]);

    let first = plan_phase(
        request(policy.clone(), snapshot_with(Some("mp4"), None, None)),
        "normalize",
    )
    .unwrap();
    let second = plan_phase(
        request(policy, snapshot_with(Some("mp4"), None, None)),
        "normalize",
    )
    .unwrap();

    assert_eq!(first.plan_id, second.plan_id);
    assert_eq!(first.plan_hash, second.plan_hash);
}

#[test]
fn plan_phase_carries_no_inter_phase_edges() {
    let policy = compiled_policy_with_phases(&[
        (
            "normalize",
            vec![CompiledOperation::SetContainer(
                voom_policy::compiled::CompiledSetContainerOperation {
                    container: "mkv".to_owned(),
                },
            )],
        ),
        (
            "tracks",
            vec![CompiledOperation::KeepTracks(
                voom_policy::compiled::CompiledKeepTracksOperation {
                    target: TrackTarget::Audio,
                    filter: Some(TrackFilter::LanguageIn(
                        voom_policy::compiled::LanguageInTrackFilter {
                            values: vec!["eng".to_owned()],
                        },
                    )),
                },
            )],
        ),
    ]);

    let plan = plan_phase(
        request(policy, snapshot_mp4_with_video_audio_subtitle()),
        "tracks",
    )
    .unwrap();

    assert!(
        plan.edges.is_empty(),
        "a single-phase plan carries no inter-phase edges; ordering is the coordinator's barrier"
    );
}

#[test]
fn plan_phase_rejects_empty_input_set() {
    let policy = compiled_policy_with_phases(&[(
        "normalize",
        vec![CompiledOperation::SetContainer(
            voom_policy::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            },
        )],
    )]);
    let mut input = input_with_snapshot(snapshot_with(Some("mp4"), None, None));
    input.media_snapshots.clear();

    let error = plan_phase(
        PlanningRequest {
            policy,
            input,
            context: PlanningContext::default(),
        },
        "normalize",
    )
    .unwrap_err();
    assert_eq!(
        error.diagnostics[0].code,
        PlanningDiagnosticCode::EmptyInputSet
    );
}

fn rule(
    name: &str,
    condition: Option<CompiledCondition>,
    operations: Vec<CompiledOperation>,
) -> CompiledRule {
    CompiledRule {
        name: name.to_owned(),
        condition,
        operations,
    }
}

fn container_is(container: &str) -> CompiledCondition {
    CompiledCondition::FieldComparison(voom_policy::compiled::CompiledFieldComparisonCondition {
        path: vec!["container".to_owned(), "name".to_owned()],
        op: ComparisonOp::Eq,
        value: CompiledValue::String(voom_policy::compiled::CompiledStringValue {
            value: container.to_owned(),
        }),
    })
}

fn exists_condition(target: TrackTarget) -> CompiledCondition {
    CompiledCondition::Exists(voom_policy::compiled::CompiledExistsCondition {
        target,
        filter: None,
    })
}

fn count_condition(target: TrackTarget, op: ComparisonOp, value: u64) -> CompiledCondition {
    CompiledCondition::Count(voom_policy::compiled::CompiledCountCondition { target, op, value })
}

fn snapshot_with_stream_inventory(streams: &serde_json::Value) -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(Some("mkv"), None, None);
    snapshot.stream_summary = serde_json::json!({"streams": streams});
    snapshot
}

fn transcode_video() -> CompiledOperation {
    CompiledOperation::TranscodeVideo(voom_policy::compiled::CompiledTranscodeVideoOperation {
        target_codec: "hevc".to_owned(),
        container: "mkv".to_owned(),
        profile: voom_policy::VideoProfileRef::Named("default-hevc".to_owned()),
        resolved_profile: Some(voom_core::TranscodeVideoProfile::default_hevc()),
    })
}

fn transcodable_input(container: &str) -> PolicyInputSetDraft {
    input_with_snapshot(snapshot_with(Some(container), Some("h264"), Some(1)))
}

#[test]
fn ac3_policy_plans_transcode_and_synthesis_with_stable_identity() {
    for (operation, channels) in [
        ("transcode audio to ac3", 6),
        (
            "synthesize audio from channels >= 8 { codec ac3 channels 6 }",
            8,
        ),
    ] {
        let compiled = voom_policy::compile_policy(&format!(
            "policy \"ac3\" {{ phase audio {{ {operation} }} }}"
        ))
        .unwrap();
        let mut source = audio_stream(1, "flac", "eng", Some(false));
        source["channels"] = serde_json::json!(channels);
        let input = snapshot_with_audio_streams(Some("mkv"), &[source]);
        let planning = request(compiled.policy, input);
        let first = generate_plan(planning.clone()).unwrap();
        let second = generate_plan(planning).unwrap();
        assert_eq!(first.nodes[0].status, NodeStatus::Planned);
        assert_eq!(first.nodes[0].operation_payload["target_codec"], "ac3");
        assert_eq!(
            first.nodes[0].operation_payload["source_media_snapshot_id"],
            42
        );
        assert_eq!(
            first.nodes[0].operation_payload,
            second.nodes[0].operation_payload
        );
    }
}

#[test]
fn lossless_policy_plans_transcode_synthesis_and_noop() {
    for codec in ["flac", "alac", "pcm_s16le", "pcm_s24le"] {
        verify_lossless_policy(codec);
    }
}

fn verify_lossless_policy(codec: &str) {
    for (operation, source_codec, expected_status) in [
        ("transcode audio to flac", "pcm_s24le", NodeStatus::Planned),
        ("transcode audio to flac", "flac", NodeStatus::NoOp),
        (
            "synthesize audio from channels >= 8 { codec flac channels 6 }",
            "flac",
            NodeStatus::Planned,
        ),
    ] {
        let operation = operation.replace("flac", codec);
        let source_codec = if source_codec == "flac" {
            codec
        } else if source_codec == codec {
            "flac"
        } else {
            source_codec
        };
        let compiled = voom_policy::compile_policy(&format!(
            "policy \"flac\" {{ phase audio {{ {operation} }} }}"
        ))
        .unwrap();
        let mut source = audio_stream(1, source_codec, "eng", Some(false));
        source["channels"] = serde_json::json!(8);
        let input = snapshot_with_audio_streams(Some("mkv"), &[source]);
        let planning = request(compiled.policy, input);
        let first = generate_plan(planning.clone()).unwrap();
        let second = generate_plan(planning).unwrap();
        assert_eq!(first.nodes[0].status, expected_status);
        assert_eq!(first.nodes[0].operation_payload["target_codec"], codec);
        assert_eq!(
            first.nodes[0].operation_payload["source_media_snapshot_id"],
            42
        );
        assert_eq!(
            first.nodes[0].operation_payload,
            second.nodes[0].operation_payload
        );
    }
}

#[test]
fn transcode_video_plans_with_cover_art() {
    for (container, codec) in [
        ("mkv", "mjpeg"),
        ("mkv", "png"),
        ("mkv", "gif"),
        ("mkv", "tiff"),
        ("mp4", "mjpeg"),
        ("mp4", "png"),
    ] {
        let mut snapshot = video_snapshot(
            "mkv",
            64,
            64,
            &video_extra(&[
                ("codec_name", serde_json::json!("h264")),
                ("pixel_format", serde_json::json!("yuv420p")),
            ]),
            &[],
        );
        snapshot.video_codec = Some("h264".to_owned());
        snapshot.stream_summary["streams"]
            .as_array_mut()
            .unwrap()
            .insert(
                0,
                serde_json::json!({"id":"cover", "index":1, "kind":"video",
                "codec_name":codec, "pixel_format":"rgb24", "disposition":{"attached_pic":true}}),
            );
        let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
        profile.pixel_format = Some("yuv420p".to_owned());
        let plan = plan_transcode_with_container(profile, snapshot, container);
        assert_eq!(
            node_status(&plan),
            NodeStatus::Planned,
            "{container}/{codec}"
        );
        assert_eq!(
            plan.nodes[0].operation_payload["source_video_pixel_format"],
            "yuv420p"
        );
    }
}

#[test]
fn transcode_video_blocks_unsupported_cover_art() {
    for (container, codec) in [("mkv", "bmp"), ("mp4", "gif"), ("mp4", "tiff")] {
        let mut snapshot = source_hevc_720_mkv();
        snapshot.video_codec = Some("h264".to_owned());
        snapshot.stream_summary["streams"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"id":"cover", "index":1, "kind":"video",
                "codec_name":codec, "disposition":{"attached_pic":true}}));
        let plan = plan_transcode_with_container(
            voom_core::TranscodeVideoProfile::default_hevc(),
            snapshot,
            container,
        );
        assert_eq!(
            node_status(&plan),
            NodeStatus::Blocked,
            "{container}/{codec}"
        );
        assert!(blocked_reason(&plan).contains("cover art"));
    }
}

fn snapshot_with_video_facts() -> MediaSnapshotInput {
    let mut snapshot = snapshot_with(Some("mp4"), Some("h264"), Some(1));
    snapshot.width = Some(1920);
    snapshot.height = Some(1080);
    snapshot.stream_summary = serde_json::json!({
        "video_stream_count": 1,
        "streams": [
            {"index": 0, "kind": "video", "codec_name": "mjpeg", "pixel_format": "yuvj420p",
             "disposition": {"attached_pic": true}},
            {"index": 1, "kind": "video", "codec_name": "h264", "pixel_format": "yuv422p10le",
             "avg_frame_rate": "30000/1001", "bit_rate": 6_214_586, "interlaced": true,
             "hdr_format": "none"}
        ]
    });
    snapshot
}

fn plan_when(condition: &str, snapshot: MediaSnapshotInput) -> crate::ExecutionPlan {
    let source = format!("policy \"p\" {{ phase a {{ when {condition} {{ container mkv }} }} }}");
    let policy = voom_policy::compile_policy(&source).unwrap().policy;
    generate_plan(request(policy, snapshot)).unwrap()
}

#[test]
fn video_facts_are_compared_exactly() {
    // 6214586 bit/s at 1920x1080 and 30000/1001 frames per second is just above 0.1.
    for (condition, matches) in [
        ("video.bit_depth >= 10", true),
        ("video.bit_depth == 8", false),
        ("video.interlaced == true", true),
        ("video.hdr == \"none\"", true),
        ("video.hdr", false),
        ("video.stream_bitrate > 6000000", true),
        ("video.stream_bitrate > 6214585.5", true),
        ("video.stream_bitrate", true),
        ("video.frame_rate < 30", true),
        ("video.frame_rate > 29.97", true),
        ("video.frame_rate == 29.97", false),
        ("video.frame_rate != 29.97", true),
        ("video.bits_per_pixel > 0.1", true),
        ("video.bits_per_pixel < 0.100001", true),
    ] {
        let plan = plan_when(condition, snapshot_with_video_facts());
        assert!(plan.diagnostics.is_empty(), "{condition}");
        assert_eq!(!plan.nodes.is_empty(), matches, "{condition}");
    }
}

#[test]
fn interlaced_alone_is_false_for_progressive_files() {
    let interlaced = snapshot_with_video_facts();
    let mut progressive = interlaced.clone();
    progressive.stream_summary["streams"][1]["interlaced"] = serde_json::json!(false);

    assert_eq!(plan_when("video.interlaced", interlaced).nodes.len(), 1);
    let plan = plan_when("video.interlaced", progressive.clone());
    assert!(plan.nodes.is_empty());
    let plan = plan_when("not video.interlaced", progressive);
    assert_eq!(plan.nodes.len(), 1);
}

#[test]
fn hdr_presence_is_true_for_an_hdr_signal() {
    let mut snapshot = snapshot_with_video_facts();
    snapshot.stream_summary["streams"][1]["hdr_format"] = serde_json::json!("hlg");

    assert_eq!(plan_when("video.hdr", snapshot.clone()).nodes.len(), 1);
    assert_eq!(plan_when("video.hdr == \"hlg\"", snapshot).nodes.len(), 1);
}

#[test]
fn missing_video_facts_are_named_and_advise_a_rescan() {
    let mut snapshot = snapshot_with_video_facts();
    let stream = snapshot.stream_summary["streams"][1]
        .as_object_mut()
        .unwrap();
    for key in ["bit_rate", "interlaced", "hdr_format"] {
        stream.remove(key);
    }
    stream.insert("avg_frame_rate".to_owned(), serde_json::json!("0/0"));

    for (condition, missing) in [
        ("video.stream_bitrate > 1", "video.stream_bitrate"),
        (
            "video.interlaced == true or video.bits_per_pixel < 0.05",
            "video.bits_per_pixel, video.interlaced",
        ),
        ("not video.hdr == \"none\"", "video.hdr"),
        ("video.frame_rate > 30", "video.frame_rate"),
    ] {
        let plan = plan_when(condition, snapshot.clone());
        assert_eq!(plan.nodes[0].status, NodeStatus::Blocked, "{condition}");
        assert_eq!(
            plan.diagnostics[0].message,
            format!(
                "snapshot facts are insufficient to evaluate condition: {missing} not known for \
                 this file; rescan it if an earlier version scanned it"
            )
        );
    }
    // The pixel format was already recorded by earlier versions.
    assert_eq!(plan_when("video.bit_depth == 10", snapshot).nodes.len(), 1);
}

fn profile_nvenc() -> voom_core::TranscodeVideoProfile {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.name = "hevc-nvenc".to_owned();
    profile.encoder = "hevc_nvenc".to_owned();
    profile.crf = None;
    profile.cq = Some(22);
    profile.preset = Some("p5".to_owned());
    profile
}

/// An H.264 source, so every profile here needs a transcode.
fn h264_source(pixel_format: &str, hdr_format: Option<&str>) -> MediaSnapshotInput {
    let mut source = vaapi_decode_source("h264");
    source.stream_summary["streams"][0]["pixel_format"] = serde_json::json!(pixel_format);
    if let Some(hdr_format) = hdr_format {
        source.stream_summary["streams"][0]["hdr_format"] = serde_json::json!(hdr_format);
    }
    source
}

#[test]
fn the_job_names_the_output_format_decided_for_the_file() {
    for (profile, source, expected) in [
        (profile_nvenc(), "yuv420p10le", "yuv420p10le"),
        (profile_nvenc(), "yuv420p", "yuv420p"),
        (profile_hevc_mp4(), "yuv420p10le", "yuv420p10le"),
    ] {
        let plan = plan_transcode_with_container(profile, h264_source(source, Some("none")), "mkv");

        assert_eq!(node_status(&plan), NodeStatus::Planned, "{source}");
        assert_eq!(
            plan.nodes[0].operation_payload["resolved_profile"]["pixel_format"],
            expected
        );
    }
}

/// Deciding the format must not add a requirement: a finished file stays finished, and its node
/// keeps the profile as the policy wrote it.
#[test]
fn a_compliant_file_is_not_replanned_for_a_decided_format() {
    let mut source = source_hevc_8bit();
    source.stream_summary["streams"][0]["pixel_format"] = serde_json::json!("yuv420p10le");
    let plan = plan_transcode_with_container(profile_nvenc(), source, "mkv");

    assert_eq!(node_status(&plan), NodeStatus::NoOp);
    assert!(plan.nodes[0].operation_payload["resolved_profile"]["pixel_format"].is_null());
}

#[test]
fn a_hardware_encoder_blocks_a_source_it_cannot_keep() {
    for source in ["yuv420p12le", "yuv444p"] {
        let plan = plan_transcode_with_container(
            profile_nvenc(),
            h264_source(source, Some("none")),
            "mkv",
        );
        assert_eq!(node_status(&plan), NodeStatus::Blocked);
        assert!(
            blocked_reason(&plan).contains(source),
            "{}",
            blocked_reason(&plan)
        );

        let plan = plan_transcode_with_container(
            profile_hevc_mp4(),
            h264_source(source, Some("none")),
            "mkv",
        );
        assert_eq!(node_status(&plan), NodeStatus::Planned, "software {source}");
    }
}

#[test]
fn a_hardware_encoder_needs_a_known_source_format() {
    let mut source = source_without_pixel_format();
    source.container = Some("avi".to_owned());
    let plan = plan_transcode_with_container(profile_nvenc(), source, "mkv");

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(
        blocked_reason(&plan),
        "snapshot video pixel_format is unknown"
    );
}

#[test]
fn hdr_video_is_skipped_with_a_reason_and_without_an_error() {
    for hdr in ["hdr10", "hlg", "dolby_vision"] {
        for mut profile in [profile_nvenc(), profile_hevc_mp4()] {
            // Not even an explicit 8-bit request converts it.
            profile.pixel_format = Some("yuv420p".to_owned());
            let plan = plan_transcode_with_container(
                profile,
                h264_source("yuv420p10le", Some(hdr)),
                "mkv",
            );

            assert_eq!(node_status(&plan), NodeStatus::NoOp);
            assert_eq!(
                plan.nodes[0].status_reason,
                "HDR video is not converted yet"
            );
            assert!(plan.diagnostics.is_empty(), "{:?}", plan.diagnostics);
        }
    }
}

/// A missing fact that only decides whether to convert does not matter for a file that keeps its
/// video anyway.
#[test]
fn hdr_video_with_an_unknown_codec_level_is_skipped_not_blocked() {
    let mut profile = profile_nvenc();
    profile.codec_level = Some("5.1".to_owned());
    let mut source = source_hevc_8bit();
    source.stream_summary["streams"][0]["hdr_format"] = serde_json::json!("hdr10");
    let plan = plan_transcode_with_container(profile, source, "mkv");

    assert_eq!(node_status(&plan), NodeStatus::NoOp);
    assert_eq!(
        plan.nodes[0].status_reason,
        "HDR video is not converted yet"
    );
}

#[test]
fn a_ten_bit_file_scanned_before_the_hdr_fact_asks_for_a_rescan() {
    let plan =
        plan_transcode_with_container(profile_nvenc(), h264_source("yuv420p10le", None), "mkv");
    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert!(
        blocked_reason(&plan).contains("rescan this file"),
        "{}",
        blocked_reason(&plan)
    );
    assert_eq!(
        plan.diagnostics[0].code.as_str(),
        "insufficient_snapshot_facts"
    );

    let plan = plan_transcode_with_container(profile_nvenc(), h264_source("yuv420p", None), "mkv");
    assert_eq!(
        node_status(&plan),
        NodeStatus::Planned,
        "8-bit needs no rescan"
    );
}

/// A profile that `source_hevc_8bit` meets in everything but interlacing.
fn profile_deinterlace() -> voom_core::TranscodeVideoProfile {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.deinterlace = voom_core::DeinterlaceMode::Auto;
    profile
}

fn with_interlaced(mut source: MediaSnapshotInput, interlaced: Option<bool>) -> MediaSnapshotInput {
    if let Some(interlaced) = interlaced {
        source.stream_summary["streams"][0]["interlaced"] = serde_json::json!(interlaced);
    }
    source
}

#[test]
fn deinterlacing_decides_whether_a_finished_file_is_done() {
    for (interlaced, status) in [(true, NodeStatus::Planned), (false, NodeStatus::NoOp)] {
        let source = with_interlaced(source_hevc_8bit(), Some(interlaced));
        let plan = plan_transcode_with_container(profile_deinterlace(), source.clone(), "mkv");
        assert_eq!(node_status(&plan), status, "interlaced: {interlaced}");

        let off = voom_core::TranscodeVideoProfile::default_hevc();
        let plan = plan_transcode_with_container(off, source, "mkv");
        assert_eq!(node_status(&plan), NodeStatus::NoOp, "off: {interlaced}");
    }
}

#[test]
fn only_an_interlaced_file_is_given_the_deinterlacing_filter() {
    for (interlaced, expected) in [
        (true, serde_json::json!("auto")),
        (false, serde_json::Value::Null),
    ] {
        let source = with_interlaced(h264_source("yuv420p", None), Some(interlaced));
        let plan = plan_transcode_with_container(profile_deinterlace(), source, "mkv");
        assert_eq!(node_status(&plan), NodeStatus::Planned);
        assert_eq!(
            plan.nodes[0].operation_payload["resolved_profile"]["deinterlace"],
            expected
        );
        let noted = plan.nodes[0]
            .resource_estimates
            .notes
            .contains(&"deinterlace=bwdif".to_owned());
        assert_eq!(noted, interlaced);
    }
}

#[test]
fn a_file_scanned_before_the_interlace_fact_asks_for_a_rescan() {
    for source in [source_hevc_8bit(), h264_source("yuv420p", None)] {
        let plan = plan_transcode_with_container(profile_deinterlace(), source.clone(), "mkv");
        assert_eq!(node_status(&plan), NodeStatus::Blocked);
        assert!(
            blocked_reason(&plan).contains("rescan this file"),
            "{}",
            blocked_reason(&plan)
        );

        let off = voom_core::TranscodeVideoProfile::default_hevc();
        let plan = plan_transcode_with_container(off, source, "mkv");
        assert_ne!(node_status(&plan), NodeStatus::Blocked);
    }
}

#[test]
fn interlaced_video_must_be_4_2_0_to_be_deinterlaced() {
    for (pixel_format, interlaced, status) in [
        ("yuv422p", true, NodeStatus::Blocked),
        ("yuv422p10le", true, NodeStatus::Blocked),
        ("yuv422p", false, NodeStatus::Planned),
        ("yuv420p", true, NodeStatus::Planned),
        ("yuvj420p", true, NodeStatus::Planned),
        ("yuv420p10le", true, NodeStatus::Planned),
    ] {
        let source = with_interlaced(h264_source(pixel_format, Some("none")), Some(interlaced));
        let plan = plan_transcode_with_container(profile_deinterlace(), source, "mkv");
        assert_eq!(node_status(&plan), status, "{pixel_format} {interlaced}");
        if status == NodeStatus::Blocked {
            let reason = blocked_reason(&plan);
            assert!(reason.contains(pixel_format), "{reason}");
            assert!(reason.contains("only 4:2:0"), "{reason}");
        }
    }
}

fn plan_film(
    source: MediaSnapshotInput,
    frame_rate: &str,
    interlaced: Option<bool>,
) -> crate::ExecutionPlan {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.deinterlace = voom_core::DeinterlaceMode::Film;
    let mut source = with_interlaced(source, interlaced);
    source.stream_summary["streams"][0]["avg_frame_rate"] = serde_json::json!(frame_rate);
    plan_transcode_with_container(profile, source, "mkv")
}

/// The mark of a file is often wrong, so the worker looks at every video with this frame rate.
#[test]
fn every_video_with_the_rate_of_such_film_is_looked_at() {
    for interlaced in [true, false] {
        for rate in ["30000/1001", "2997/100"] {
            let plan = plan_film(h264_source("yuv420p", None), rate, Some(interlaced));
            let reason = blocked_reason(&plan);
            assert_eq!(node_status(&plan), NodeStatus::Planned, "{reason}");
            let node = &plan.nodes[0];
            assert_eq!(
                node.operation_payload["resolved_profile"]["deinterlace"],
                "film"
            );
            let notes = &node.resource_estimates.notes;
            assert!(notes.contains(&"deinterlace=film".to_owned()), "{notes:?}");
        }
    }
    let older_scan = plan_film(h264_source("yuv420p", None), "30000/1001", None);
    assert_eq!(node_status(&older_scan), NodeStatus::Blocked);
    let reason = blocked_reason(&older_scan);
    assert!(reason.contains("rescan this file"), "{reason}");
}

#[test]
fn film_settings_leave_other_frame_rates_alone() {
    for rate in ["24000/1001", "25/1", "30/1", "60000/1001"] {
        let plan = plan_film(h264_source("yuv420p", None), rate, Some(false));
        assert_eq!(node_status(&plan), NodeStatus::Planned, "{rate}");
        let profile = &plan.nodes[0].operation_payload["resolved_profile"];
        assert!(profile.get("deinterlace").is_none(), "{profile}");

        // Nothing here can deinterlace it, and it must not be encoded as it is.
        let plan = plan_film(h264_source("yuv420p", None), rate, Some(true));
        assert_eq!(node_status(&plan), NodeStatus::NoOp, "{rate}");
        let reason = blocked_reason(&plan);
        assert!(reason.contains(rate), "{reason}");
    }
}

#[test]
fn film_settings_need_the_frame_rate_and_8_bits() {
    let plan = plan_film(h264_source("yuv420p", None), "0/0", Some(true));
    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    let reason = blocked_reason(&plan);
    assert!(reason.contains("rescan this file"), "{reason}");
    for pixel_format in ["yuv420p10le", "yuv422p"] {
        let source = h264_source(pixel_format, Some("none"));
        let plan = plan_film(source, "30000/1001", Some(true));
        assert_eq!(node_status(&plan), NodeStatus::Blocked, "{pixel_format}");
        let reason = blocked_reason(&plan);
        assert!(reason.contains("only 8-bit 4:2:0"), "{reason}");
    }
}

/// A finished file with this frame rate is only done when nothing says that it is interlaced.
#[test]
fn film_settings_do_not_convert_a_finished_file_again() {
    for (rate, interlaced, status) in [
        ("24000/1001", false, NodeStatus::NoOp),
        ("30000/1001", false, NodeStatus::NoOp),
        ("30000/1001", true, NodeStatus::Planned),
    ] {
        let plan = plan_film(source_hevc_8bit(), rate, Some(interlaced));
        assert_eq!(node_status(&plan), status, "{rate} {interlaced}");
    }
}

#[test]
fn codec_level_is_compared_by_meaning() {
    let mut profile = profile_hevc_mp4();
    profile.codec_level = Some("5.1".to_owned());
    for (level, status) in [("153", NodeStatus::NoOp), ("120", NodeStatus::Planned)] {
        let mut source = source_hevc_8bit();
        source.stream_summary["streams"][0]["level"] = serde_json::json!(level);
        let plan = plan_transcode_with_container(profile.clone(), source, "mkv");
        assert_eq!(node_status(&plan), status, "level {level}");
    }
}

#[test]
fn full_range_eight_bit_video_meets_an_eight_bit_pixel_format() {
    let mut profile = profile_nvenc();
    profile.pixel_format = Some("yuv420p".to_owned());
    let mut source = source_hevc_8bit();
    source.stream_summary["streams"][0]["pixel_format"] = serde_json::json!("yuvj420p");
    let plan = plan_transcode_with_container(profile, source, "mkv");
    assert_eq!(node_status(&plan), NodeStatus::NoOp);
}

/// The audio tracks a file keeps under the documented language rule, and whether its video is
/// still converted.
fn language_rule(tracks: &[serde_json::Value]) -> (Option<Vec<String>>, bool) {
    let mut policy = voom_policy::compile_policy(
        "policy \"p\" { \
         phase tracks { when exists audio where language in [\"eng\"] and not commentary { \
           keep audio where language in [\"eng\"] } } \
         phase video { transcode video to hevc { encoder: libx265 preset: medium crf: 23 } } }",
    )
    .unwrap()
    .policy;
    let CompiledOperation::TranscodeVideo(transcode) = &mut policy.phases[1].operations[0] else {
        unreachable!("expected a video transcode");
    };
    transcode.resolved_profile = Some(voom_core::TranscodeVideoProfile::default_hevc());
    let mut snapshot = snapshot_with_audio_streams(Some("mkv"), tracks);
    snapshot.video_codec = Some("h264".to_owned());
    let facts = crate::planner::remux::stream_facts(&snapshot).unwrap();
    let plan = generate_plan(request(policy, snapshot)).unwrap();
    let node = |phase: &str| plan.nodes.iter().find(|node| node.phase_name == phase);
    (
        node("tracks").map(|node| {
            assert_eq!(node.status, NodeStatus::Planned);
            let payload = crate::planner::remux::RemuxOperationPayload::try_from_value(
                &node.operation_payload,
            )
            .unwrap();
            let kept =
                crate::planner::remux::resolve_track_keep_ids(&facts, &payload.track_actions)
                    .unwrap();
            kept.into_iter().collect::<Vec<_>>()
        }),
        node("video").is_some_and(|node| node.status == NodeStatus::Planned),
    )
}

#[test]
fn language_rule_removes_other_audio_only_when_the_language_exists() {
    let english = audio_stream(1, "ac3", "eng", Some(false));
    let french = audio_stream(2, "ac3", "fra", Some(false));
    let mut english_commentary = audio_stream(3, "ac3", "eng", Some(false));
    english_commentary["title"] = serde_json::json!("Director's Commentary");
    let mut untagged = audio_stream(4, "ac3", "eng", Some(false));
    untagged.as_object_mut().unwrap().remove("language");

    let (kept, converted) =
        language_rule(&[english.clone(), french.clone(), english_commentary.clone()]);
    let kept = kept.unwrap();
    assert!(kept.contains(&"stream-1".to_owned()) && kept.contains(&"stream-3".to_owned()));
    assert!(!kept.contains(&"stream-2".to_owned()), "{kept:?}");
    assert!(converted);

    for tracks in [
        vec![french.clone()],
        // The only English track is a commentary, so the original audio stays.
        vec![french.clone(), english_commentary],
        vec![french, untagged],
    ] {
        assert_eq!(language_rule(&tracks), (None, true));
    }
}

#[test]
fn a_filtered_exists_is_unknown_only_when_no_track_is_known_to_match() {
    let known =
        |matches: bool| audio_stream(1, "ac3", if matches { "eng" } else { "fra" }, Some(false));
    let mut unclear = audio_stream(2, "ac3", "eng", Some(false));
    unclear["disposition"] = serde_json::json!({});
    let condition = "exists audio where language in [\"eng\"] and not commentary";
    let status = |tracks: &[serde_json::Value], condition: &str| {
        plan_when(condition, snapshot_with_audio_streams(Some("mp4"), tracks))
            .nodes
            .first()
            .map(|node| node.status)
    };

    assert_eq!(
        status(&[unclear.clone(), known(true)], condition),
        Some(NodeStatus::Planned)
    );
    assert_eq!(
        status(&[known(false), unclear], condition),
        Some(NodeStatus::Blocked)
    );
    assert_eq!(status(&[known(false)], condition), None);
    assert_eq!(status(&[], condition), None);
    let negated = format!("not {condition}");
    assert_eq!(status(&[known(false)], &negated), Some(NodeStatus::Planned));
    assert_eq!(status(&[known(true)], &negated), None);
}

#[test]
fn a_keyframe_distance_needs_the_frame_rate_of_the_file() {
    let mut profile = voom_core::TranscodeVideoProfile::default_hevc();
    profile.tuning.keyframe_seconds = Some(5);

    let mut source = h264_source("yuv420p", None);
    let plan = plan_transcode_with_container(profile.clone(), source.clone(), "mkv");
    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    let reason = blocked_reason(&plan);
    assert!(reason.contains("frame rate"), "{reason}");

    source.stream_summary["streams"][0]["avg_frame_rate"] = serde_json::json!("25/1");
    let plan = plan_transcode_with_container(profile.clone(), source, "mkv");
    assert_eq!(node_status(&plan), NodeStatus::Planned);
    let node = &plan.nodes[0];
    assert_eq!(
        node.operation_payload["resolved_profile"]["tuning"],
        serde_json::json!({"keyframe_seconds": 5})
    );
    let note = "keyframe_seconds=5".to_owned();
    assert!(node.resource_estimates.notes.contains(&note));

    let plan = plan_transcode_with_container(profile, source_hevc_8bit(), "mkv");
    assert_eq!(
        node_status(&plan),
        NodeStatus::NoOp,
        "tuning alone changes no file"
    );
}

fn kept_with(profile: &voom_core::TranscodeVideoProfile, version: u64) -> crate::KeptOriginalVideo {
    crate::KeptOriginalVideo {
        file_version_id: voom_core::FileVersionId(version),
        settings: Some(crate::kept_video_settings(profile, &default_hevc_operation()).unwrap()),
        reason: "original kept on 2026-01-02: too big".to_owned(),
    }
}

#[test]
fn a_video_that_was_kept_with_the_same_settings_is_not_encoded_again() {
    let id = voom_core::FileVersionId(7);
    let mut source = h264_source("yuv420p", Some("none"));
    source.target = TargetRef::FileVersion { id };
    let resolved = voom_core::TranscodeVideoProfile::default_hevc();
    let mut renamed = resolved.clone();
    renamed.name = "another-name".to_owned();
    let mut changed = resolved.clone();
    changed.crf = Some(30);
    let mut limited = resolved.clone();
    limited.max_size_percent = Some(80);
    for (kept, expected) in [
        (vec![kept_with(&resolved, id.0)], NodeStatus::NoOp),
        (vec![kept_with(&renamed, id.0)], NodeStatus::NoOp),
        (vec![kept_with(&changed, id.0)], NodeStatus::Planned),
        (vec![kept_with(&limited, id.0)], NodeStatus::Planned),
        (vec![kept_with(&resolved, id.0 + 1)], NodeStatus::Planned),
        (Vec::new(), NodeStatus::Planned),
    ] {
        let mut request = request_with_transcode(source.clone());
        request.context.kept_originals = kept;
        let context = request.context.clone();
        let plan = generate_plan(request).unwrap();

        assert_eq!(node_status(&plan), expected, "{context:?}");
        assert!(plan.diagnostics.is_empty(), "{:?}", plan.diagnostics);
        if expected == NodeStatus::NoOp {
            assert_eq!(
                plan.nodes[0].status_reason,
                "original kept on 2026-01-02: too big"
            );
        }
    }
}

#[test]
fn nothing_is_done_to_an_original_that_was_put_back() {
    let id = voom_core::FileVersionId(7);
    let mut source = h264_source("yuv420p", Some("none"));
    source.target = TargetRef::FileVersion { id };
    for (version, nodes) in [(id.0, 0), (id.0 + 1, 1)] {
        let mut request = request_with_transcode(source.clone());
        request.context.kept_originals = vec![crate::KeptOriginalVideo {
            file_version_id: voom_core::FileVersionId(version),
            settings: None,
            reason: "the original was put back".to_owned(),
        }];
        let plan = generate_plan(request).unwrap();
        assert_eq!(plan.nodes.len(), nodes);
        assert!(plan.diagnostics.is_empty(), "{:?}", plan.diagnostics);
    }
}

#[test]
fn a_blocked_video_stays_blocked_when_it_was_kept_before() {
    let id = voom_core::FileVersionId(7);
    let mut source = snapshot_with(Some("mkv"), Some("h264"), Some(2));
    source.target = TargetRef::FileVersion { id };
    let mut request = request_with_transcode(source);
    request.context.kept_originals = vec![kept_with(
        &voom_core::TranscodeVideoProfile::default_hevc(),
        id.0,
    )];

    let plan = generate_plan(request).unwrap();

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
}

/// `goal: balanced` as the control plane hands it to the planner.
fn request_with_goal(source: MediaSnapshotInput, settings: &str) -> PlanningRequest {
    let mut policy = voom_policy::compile_policy(&format!(
        "policy \"p\" {{ phase a {{ transcode video to hevc {{ goal: balanced {settings} }} }} }}"
    ))
    .unwrap()
    .policy;
    let CompiledOperation::TranscodeVideo(step) = &mut policy.phases[0].operations[0] else {
        unreachable!("the policy has a video step")
    };
    let mut resolved = voom_core::TranscodeVideoProfile::default_hevc();
    resolved.crf = None;
    resolved.preset = Some("medium".to_owned());
    resolved.max_size_percent = Some(80);
    resolved.quality_target = Some(voom_core::QualityTarget {
        metric: voom_core::QualityMetric::Vmaf,
        average: 94,
        worst_scenes: Some(88),
        on_conflict: voom_core::OnConflict::KeepOriginal,
    });
    if !step.is_gpu_first() {
        resolved.encoder = "hevc_nvenc".to_owned();
        resolved.preset = Some("p5".to_owned());
    }
    step.resolved_profile = Some(resolved);
    request(policy, source)
}

#[test]
fn a_goal_uses_the_gpu_that_has_proven_the_job() {
    let id = voom_core::FileVersionId(7);
    let gpu = |version: u64, metric, ten_bit| crate::ProvenNvenc {
        file_version_id: voom_core::FileVersionId(version),
        metric,
        ten_bit,
    };
    let vmaf = voom_core::QualityMetric::Vmaf;
    let xpsnr = voom_core::QualityMetric::Xpsnr;
    for (name, pixel_format, proven, encoder) in [
        ("no GPU", "yuv420p", vec![], "libx265"),
        ("8-bit", "yuv420p", vec![gpu(7, vmaf, false)], "hevc_nvenc"),
        (
            "10-bit",
            "yuv420p10le",
            vec![gpu(7, vmaf, true)],
            "hevc_nvenc",
        ),
        (
            "10-bit not proven",
            "yuv420p10le",
            vec![gpu(7, vmaf, false)],
            "libx265",
        ),
        (
            "8-bit not proven",
            "yuv420p",
            vec![gpu(7, vmaf, true)],
            "libx265",
        ),
        (
            "cannot measure the score",
            "yuv420p",
            vec![gpu(7, xpsnr, false)],
            "libx265",
        ),
        (
            "GPU of another file's node",
            "yuv420p",
            vec![gpu(8, vmaf, false)],
            "libx265",
        ),
    ] {
        let mut source = h264_source(pixel_format, Some("none"));
        source.target = TargetRef::FileVersion { id };
        let mut request = request_with_goal(source, "");
        request.context.nvenc = proven;
        let plan = generate_plan(request).unwrap();

        assert_eq!(node_status(&plan), NodeStatus::Planned, "{name}");
        let node = &plan.nodes[0];
        let profile = &node.operation_payload["resolved_profile"];
        assert_eq!(profile["encoder"], encoder, "{name}");
        let preset = if encoder == "libx265" { "medium" } else { "p5" };
        assert_eq!(profile["preset"], preset, "{name}");
        assert_eq!(profile["pixel_format"], pixel_format, "{name}");
        assert_eq!(profile["quality_target"]["average"], 94, "{name}");
        assert!(node.status_reason.contains(encoder), "{name}");
    }
}

#[test]
fn a_goal_uses_the_gpu_only_for_picture_sizes_it_can_encode() {
    let id = voom_core::FileVersionId(7);
    for (size, cap, encoder) in [
        ((130, 34), None, "hevc_nvenc"),
        ((128, 96), None, "libx265"),
        ((160, 32), None, "libx265"),
        ((8192, 4320), None, "hevc_nvenc"),
        ((8194, 4320), None, "libx265"),
        ((4320, 8194), None, "libx265"),
        ((8320, 4320), Some((3840, 2160)), "hevc_nvenc"),
        ((3840, 100), Some((1920, 1080)), "hevc_nvenc"),
        ((3840, 67), Some((1920, 1080)), "hevc_nvenc"),
        ((3840, 66), Some((1920, 1080)), "libx265"),
        ((140, 1080), Some((1920, 540)), "libx265"),
    ] {
        let mut source = h264_source("yuv420p", Some("none"));
        source.target = TargetRef::FileVersion { id };
        (source.width, source.height) = (Some(size.0), Some(size.1));
        let mut request = request_with_goal(source, "");
        request.context.nvenc = vec![crate::ProvenNvenc {
            file_version_id: id,
            metric: voom_core::QualityMetric::Vmaf,
            ten_bit: false,
        }];
        let CompiledOperation::TranscodeVideo(step) = &mut request.policy.phases[0].operations[0]
        else {
            unreachable!("the policy has a video step")
        };
        let resolved = step.resolved_profile.as_mut().unwrap();
        (resolved.max_width, resolved.max_height) = cap.unzip();
        let plan = generate_plan(request).unwrap();

        let node = &plan.nodes[0];
        assert_eq!(
            node.operation_payload["resolved_profile"]["encoder"], encoder,
            "{size:?} {cap:?}"
        );
        assert_eq!(
            node.status_reason.contains("picture size"),
            encoder == "libx265",
            "{size:?} {cap:?}"
        );
    }
}

#[test]
fn a_stated_encoder_is_kept_whatever_the_node_has_proven() {
    let mut source = h264_source("yuv420p", Some("none"));
    source.target = TargetRef::FileVersion {
        id: voom_core::FileVersionId(7),
    };
    let plan = generate_plan(request_with_goal(source, "encoder: hevc_nvenc")).unwrap();

    let node = &plan.nodes[0];
    assert_eq!(
        node.operation_payload["resolved_profile"]["encoder"],
        "hevc_nvenc"
    );
    assert_eq!(
        node.status_reason,
        "video will be transcoded to hevc in mkv"
    );
}

/// A GPU that is added or removed later does not bring back a file that the goal already kept.
#[test]
fn an_original_kept_for_a_goal_stays_kept_with_and_without_a_gpu() {
    let id = voom_core::FileVersionId(7);
    let mut source = h264_source("yuv420p", Some("none"));
    source.target = TargetRef::FileVersion { id };
    let kept_for = |request: &PlanningRequest| {
        let CompiledOperation::TranscodeVideo(step) = &request.policy.phases[0].operations[0]
        else {
            unreachable!("the policy has a video step")
        };
        crate::KeptOriginalVideo {
            file_version_id: id,
            settings: Some(
                crate::kept_video_settings(step.resolved_profile.as_ref().unwrap(), step).unwrap(),
            ),
            reason: "original kept on 2026-01-02: too big".to_owned(),
        }
    };
    let goal = request_with_goal(source.clone(), "");
    let mut stated = goal.clone();
    let CompiledOperation::TranscodeVideo(step) = &mut stated.policy.phases[0].operations[0] else {
        unreachable!("the policy has a video step")
    };
    step.profile = voom_policy::VideoProfileRef::Named("default-hevc".to_owned());
    for (kept, expected) in [
        (kept_for(&goal), NodeStatus::NoOp),
        (kept_for(&stated), NodeStatus::Planned),
    ] {
        for has_gpu in [false, true] {
            let mut request = goal.clone();
            request.context.kept_originals = vec![kept.clone()];
            if has_gpu {
                request.context.nvenc = vec![crate::ProvenNvenc {
                    file_version_id: id,
                    metric: voom_core::QualityMetric::Vmaf,
                    ten_bit: false,
                }];
            }
            let plan = generate_plan(request).unwrap();
            assert_eq!(node_status(&plan), expected, "GPU: {has_gpu}");
        }
    }
}

/// A conversion that is scored afterwards, over file version 7.
fn request_to_score(scoring: &[(bool, Option<&str>)]) -> PlanningRequest {
    let id = voom_core::FileVersionId(7);
    let mut source = h264_source("yuv420p", Some("none"));
    source.target = TargetRef::FileVersion { id };
    let mut request = request_with_goal(source, "");
    let quality = voom_policy::compile_policy(
        "policy \"q\" { phase quality { score video { require vmaf.average >= 93 } } }",
    );
    request.policy.phases.extend(quality.unwrap().policy.phases);
    request.policy.phase_order.push("quality".to_owned());
    request.context.scoring = scoring
        .iter()
        .map(|(due, missing)| crate::VideoScoring {
            file_version_id: id,
            due: *due,
            missing: missing.map(str::to_owned),
        })
        .collect();
    request
}

#[test]
fn a_video_is_scored_when_it_needs_it() {
    let score = |scoring| {
        let plan = generate_plan(request_to_score(scoring)).unwrap();
        let is_score =
            |node: &crate::PlanNode| node.operation_kind == PlanOperationKind::ScoreVideo;
        plan.nodes.into_iter().find(is_score).unwrap()
    };
    let nothing = score(&[]);
    assert_eq!(nothing.status, NodeStatus::NoOp);
    assert!(nothing.status_reason.contains("was not converted"));
    assert_eq!(
        score(&[(false, Some("no scorer"))]).status,
        NodeStatus::NoOp
    );
    assert_eq!(score(&[(true, None)]).status, NodeStatus::Planned);
    let missing = score(&[(true, Some("no scorer"))]);
    assert_eq!(missing.status, NodeStatus::Blocked);
    assert_eq!(missing.status_reason, "no scorer");
}

#[test]
fn a_video_that_nobody_could_score_is_not_encoded() {
    let plan = generate_plan(request_to_score(&[(false, Some("no scorer"))])).unwrap();

    assert_eq!(node_status(&plan), NodeStatus::Blocked);
    assert_eq!(blocked_reason(&plan), "no scorer");
    let diagnostic = &plan.diagnostics[0];
    assert_eq!(
        diagnostic.code,
        PlanningDiagnosticCode::QualityScorerMissing
    );
    assert_eq!(diagnostic.message, "no scorer");
}

#[test]
fn no_step_begins_to_convert_a_file_that_nobody_could_score() {
    let first = |due, statement: &str| {
        let mut request = request_to_score(&[(due, Some("no scorer"))]);
        let other = format!("policy \"q\" {{ phase tidy {{ {statement} }} }}");
        let other = voom_policy::compile_policy(&other).unwrap().policy;
        let source = &mut request.input.media_snapshots[0];
        source.container = Some("mp4".to_owned());
        source.stream_summary["streams"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": "stream-1", "index": 1, "kind": "audio", "codec_name": "ac3",
                "language": "eng", "channels": 2, "channel_layout": "stereo",
                "disposition": {"commentary": false, "default": true, "forced": false}
            }));
        request.policy.phases[0] = other.phases.into_iter().next().unwrap();
        "tidy".clone_into(&mut request.policy.phase_order[0]);
        let plan = generate_plan(request).unwrap();
        (plan.nodes[0].status, plan.nodes[0].status_reason.clone())
    };
    for step in ["container mkv", "transcode audio to aac"] {
        let (status, reason) = first(false, step);
        assert_eq!(
            (status, reason.as_str()),
            (NodeStatus::Blocked, "no scorer"),
            "{step}"
        );
        // It was converted already, so a missing scorer does not undo that.
        assert_eq!(first(true, step).0, NodeStatus::Planned, "{step}");
    }
}

#[test]
fn an_encode_keeps_every_frame_when_it_is_scored_afterwards() {
    let scored = generate_plan(request_to_score(&[])).unwrap();
    assert_eq!(node_status(&scored), NodeStatus::Planned);
    assert_eq!(scored.nodes[0].operation_payload["keep_every_frame"], true);

    let mut request = request_to_score(&[]);
    request.policy.phases.pop();
    request.policy.phase_order.pop();
    let alone = generate_plan(request).unwrap();
    assert_eq!(
        alone.nodes[0].operation_payload.get("keep_every_frame"),
        None
    );
}
