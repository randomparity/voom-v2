use serde_json::json;
use voom_policy::{MediaSnapshotInput, TrackFilter};

mod compatibility;
mod payload;
mod selection;

pub use compatibility::{
    AudioCompatibilityError, AudioCompatibilityResolution, AudioCompatibilityTarget,
    compatibility_target, resolve_audio_compatibility,
};

pub use payload::{
    AUDIO_EXTRACT_CODEC, AUDIO_EXTRACT_CONTAINER, AUDIO_TRANSCODE_CONTAINER,
    AudioCompatibilityDescriptor, AudioOperationPayload, AudioOperationType, AudioPayloadError,
    CompatibilityStreamIdentity, ExtractAudioOutputDescriptor, SynthesizeAudioCompanionDescriptor,
    extract_output_id, synthesis_companion_id,
};
pub use selection::{
    AudioBundleRole, AudioDispositionFact, AudioPlanShape, AudioPlanningBlock,
    SnapshotAudioStreamFact, evaluate_audio_filter, extract_audio_outputs, extraction_role,
    selected_audio_streams, stream_facts, synthesize_audio_companions, synthesize_audio_shape,
    transcode_audio_shape,
};

use crate::{NodeStatus, PlanOperationKind, PlanningDiagnostic, PlanningDiagnosticCode};

use super::OperationPlan;

pub(super) fn plan_ensure_compatibility(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    operation_id: &str,
) -> OperationPlan {
    let kind = PlanOperationKind::TranscodeAudio;
    let resolution = match resolve_audio_compatibility(snapshot) {
        Ok(resolution) => resolution,
        Err(error) => return blocked_compatibility_plan(phase_name, snapshot, kind, error),
    };
    let resolved = resolution.resolved_snapshot_stream_id;
    let result_id = resolved.clone().unwrap_or_else(|| {
        synthesis_companion_id(operation_id, &resolution.source_snapshot_stream_id)
    });
    let companions = resolved.is_none().then(|| {
        vec![SynthesizeAudioCompanionDescriptor {
            companion_id: result_id.clone(),
            source_snapshot_stream_id: resolution.source_snapshot_stream_id.clone(),
            source_provider_stream_index: resolution.source_provider_stream_index,
            result_snapshot_stream_id: result_id.clone(),
        }]
    });
    let payload = AudioOperationPayload {
        operation_type: AudioOperationType::EnsureAudioCompatibility,
        operation_id: Some(operation_id.to_owned()),
        target_codec: resolution.target.codec,
        container: AUDIO_TRANSCODE_CONTAINER.to_owned(),
        source_media_snapshot_id: snapshot.existing_media_snapshot_id.map(|id| id.0),
        filter: None,
        outputs: None,
        companions,
        target_channels: Some(u64::from(resolution.target.channels)),
        compatibility: Some(AudioCompatibilityDescriptor {
            retained_streams: resolution.retained_streams,
            source_snapshot_stream_id: resolution.source_snapshot_stream_id,
            source_provider_stream_index: resolution.source_provider_stream_index,
            source_channels: resolution.source_channels,
            source_channel_layout: resolution.source_channel_layout,
            target_channel_layout: resolution.target.channel_layout,
            result_snapshot_stream_id: result_id,
        }),
    }
    .into_value();
    OperationPlan::new(
        kind,
        payload,
        None,
        if resolved.is_some() {
            NodeStatus::NoOp
        } else {
            NodeStatus::Planned
        },
        if resolved.is_some() {
            "compatibility audio already exists"
        } else {
            "one non-default compatibility companion will be synthesized"
        }
        .to_owned(),
        resolved.is_none().then(|| "transcode_audio".to_owned()),
    )
}

pub(super) fn blocked_compatibility_plan(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    kind: PlanOperationKind,
    error: AudioCompatibilityError,
) -> OperationPlan {
    let (code, message) = match error {
        AudioCompatibilityError::InvalidFacts(detail) => (PlanningDiagnosticCode::InsufficientSnapshotFacts, detail),
        AudioCompatibilityError::NoEligibleSource => (PlanningDiagnosticCode::AudioCompatibilitySourceMissing,
            "compatibility audio requires an English or unknown-language non-commentary original source".to_owned()),
        AudioCompatibilityError::UnsupportedLayout { channels, layout } => (PlanningDiagnosticCode::UnsupportedAudioCompatibilityLayout,
            format!("unsupported compatibility audio layout {layout} with {channels} channels")),
        AudioCompatibilityError::InvalidAssociation(detail) => (PlanningDiagnosticCode::InvalidAudioCompatibilityAssociation, detail),
    };
    OperationPlan::new(
        kind,
        json!({"type": kind.as_str()}),
        None,
        NodeStatus::Blocked,
        message.clone(),
        None,
    )
    .with_diagnostic(
        PlanningDiagnostic::error(code, message)
            .with_phase(phase_name)
            .with_target(snapshot.target.clone())
            .with_operation_kind(kind.as_str()),
    )
}

pub(super) fn plan_transcode(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    target_codec: &str,
    container: &str,
    filter: Option<&TrackFilter>,
) -> OperationPlan {
    let operation_kind = PlanOperationKind::TranscodeAudio;
    let payload = AudioOperationPayload {
        compatibility: None,
        operation_type: AudioOperationType::TranscodeAudio,
        operation_id: None,
        target_codec: target_codec.to_owned(),
        container: container.to_owned(),
        source_media_snapshot_id: snapshot.existing_media_snapshot_id.map(|id| id.0),
        filter: filter.cloned(),
        outputs: None,
        companions: None,
        target_channels: None,
    }
    .into_value();
    let observed_state = audio_observed_state(snapshot, filter);
    let (status, status_reason, capability, diagnostic) =
        match transcode_audio_shape(snapshot, target_codec, container, filter) {
            AudioPlanShape::NoOp => (
                NodeStatus::NoOp,
                format!("selected audio is already {target_codec} in {container}"),
                None,
                None,
            ),
            AudioPlanShape::Planned => (
                NodeStatus::Planned,
                format!("selected audio will be transcoded to {target_codec} in {container}"),
                Some("transcode_audio".to_owned()),
                None,
            ),
            AudioPlanShape::Blocked(block) => {
                let (code, message) = if target_codec == "eac3"
                    && block == AudioPlanningBlock::UnsupportedMediaShape
                {
                    (
                        PlanningDiagnosticCode::UnsupportedMediaShape,
                        concat!(
                            "E-AC-3 transcode cannot preserve this source channel layout; ",
                            "choose a preserving codec or explicit synthesize audio ",
                            "for an intentional downmixed companion",
                        ),
                    )
                } else {
                    audio_block_diagnostic(block, operation_kind)
                };
                (NodeStatus::Blocked, message.to_owned(), None, Some(code))
            }
        };

    let plan = OperationPlan::new(
        operation_kind,
        payload,
        observed_state,
        status,
        status_reason,
        capability,
    );
    let plan = with_optional_diagnostic(plan, diagnostic, phase_name, snapshot, operation_kind);
    with_untagged_language_warning(plan, phase_name, snapshot, filter, operation_kind)
}

pub(super) fn plan_extract(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    target_codec: &str,
    container: &str,
    filter: Option<&TrackFilter>,
    operation_id: &str,
) -> OperationPlan {
    let operation_kind = PlanOperationKind::ExtractAudio;
    let (outputs, status, status_reason, capability, diagnostic) =
        match extract_audio_outputs(snapshot, filter, operation_id, target_codec) {
            Ok(outputs) => (
                Some(outputs),
                NodeStatus::Planned,
                format!("selected audio will be extracted as {target_codec} in {container}"),
                Some("extract_audio".to_owned()),
                None,
            ),
            Err(block) => {
                let (code, message) = audio_block_diagnostic(block, operation_kind);
                (
                    None,
                    NodeStatus::Blocked,
                    message.to_owned(),
                    None,
                    Some(code),
                )
            }
        };
    let payload = AudioOperationPayload {
        compatibility: None,
        operation_type: AudioOperationType::ExtractAudio,
        operation_id: Some(operation_id.to_owned()),
        target_codec: target_codec.to_owned(),
        container: container.to_owned(),
        source_media_snapshot_id: snapshot.existing_media_snapshot_id.map(|id| id.0),
        filter: filter.cloned(),
        outputs,
        companions: None,
        target_channels: None,
    }
    .into_value();
    let observed_state = audio_observed_state(snapshot, filter);

    let plan = OperationPlan::new(
        operation_kind,
        payload,
        observed_state,
        status,
        status_reason,
        capability,
    );
    let plan = with_optional_diagnostic(plan, diagnostic, phase_name, snapshot, operation_kind);
    with_untagged_language_warning(plan, phase_name, snapshot, filter, operation_kind)
}

pub(super) fn plan_synthesize(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    target_codec: &str,
    container: &str,
    target_channels: u64,
    filter: Option<&TrackFilter>,
    operation_id: &str,
) -> OperationPlan {
    // Synthesis rides the transcode_audio operation kind and worker capability
    // (ADR 0026); the plan payload's `type` carries the add-track distinction.
    let operation_kind = PlanOperationKind::TranscodeAudio;
    let companions = synthesize_audio_companions(
        snapshot,
        target_codec,
        target_channels,
        filter,
        operation_id,
    )
    .ok();
    let payload = AudioOperationPayload {
        compatibility: None,
        operation_type: AudioOperationType::SynthesizeAudio,
        operation_id: Some(operation_id.to_owned()),
        target_codec: target_codec.to_owned(),
        container: container.to_owned(),
        source_media_snapshot_id: snapshot.existing_media_snapshot_id.map(|id| id.0),
        filter: filter.cloned(),
        outputs: None,
        companions,
        target_channels: Some(target_channels),
    }
    .into_value();
    let observed_state = audio_observed_state(snapshot, filter);
    let (status, status_reason, capability, diagnostic) = match synthesize_audio_shape(
        snapshot,
        target_codec,
        target_channels,
        filter,
    ) {
        AudioPlanShape::NoOp => (
            NodeStatus::NoOp,
            synthesis_no_op_reason(snapshot, target_codec, target_channels, filter),
            None,
            None,
        ),
        AudioPlanShape::Planned => (
            NodeStatus::Planned,
            format!(
                "a {target_channels}-channel {target_codec} companion track will be synthesized in {container}"
            ),
            Some("transcode_audio".to_owned()),
            None,
        ),
        AudioPlanShape::Blocked(block) => {
            let (code, message) = audio_block_diagnostic(block, operation_kind);
            (NodeStatus::Blocked, message.to_owned(), None, Some(code))
        }
    };

    let plan = OperationPlan::new(
        operation_kind,
        payload,
        observed_state,
        status,
        status_reason,
        capability,
    );
    let plan = with_optional_diagnostic(plan, diagnostic, phase_name, snapshot, operation_kind);
    with_untagged_language_warning(plan, phase_name, snapshot, filter, operation_kind)
}

fn synthesis_no_op_reason(
    snapshot: &MediaSnapshotInput,
    target_codec: &str,
    target_channels: u64,
    filter: Option<&TrackFilter>,
) -> String {
    if selected_audio_streams(snapshot, filter).is_ok_and(|selected| selected.is_empty()) {
        "no audio stream matches the synthesize source selector".to_owned()
    } else {
        format!(
            "every selected audio track already has a {target_channels}-channel {target_codec} track"
        )
    }
}

/// Attach a per-file `Warning` when a language filter is evaluated against a file
/// that has an untagged audio track (defaulted to `und`, ADR 0021). Skipped on
/// blocked nodes and when the filter never references a language selector.
fn with_untagged_language_warning(
    plan: OperationPlan,
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    filter: Option<&TrackFilter>,
    operation_kind: PlanOperationKind,
) -> OperationPlan {
    if plan.status == NodeStatus::Blocked {
        return plan;
    }
    let Some(filter) = filter else {
        return plan;
    };
    if !filter_references_language(filter) || !audio_has_untagged_language(snapshot) {
        return plan;
    }
    plan.with_diagnostic(
        PlanningDiagnostic::warning(
            PlanningDiagnosticCode::UntaggedTrackLanguageDefaulted,
            "an untagged audio track was evaluated as language und by this filter",
        )
        .with_phase(phase_name)
        .with_operation_kind(operation_kind.as_str())
        .with_target(snapshot.target.clone()),
    )
}

fn audio_has_untagged_language(snapshot: &MediaSnapshotInput) -> bool {
    stream_facts(snapshot).is_ok_and(|facts| facts.iter().any(|stream| stream.language.is_none()))
}

fn filter_references_language(filter: &TrackFilter) -> bool {
    match filter {
        TrackFilter::LanguageIn(voom_policy::compiled::LanguageInTrackFilter { .. }) => true,
        TrackFilter::Not(voom_policy::compiled::NotTrackFilter { inner }) => {
            filter_references_language(inner)
        }
        TrackFilter::And(voom_policy::compiled::AndTrackFilter { filters })
        | TrackFilter::Or(voom_policy::compiled::OrTrackFilter { filters }) => {
            filters.iter().any(filter_references_language)
        }
        TrackFilter::CodecIn(voom_policy::compiled::CodecInTrackFilter { .. })
        | TrackFilter::Channels(voom_policy::compiled::ChannelsTrackFilter { .. })
        | TrackFilter::Commentary(voom_policy::compiled::CommentaryTrackFilter {})
        | TrackFilter::Forced(voom_policy::compiled::ForcedTrackFilter {})
        | TrackFilter::Default(voom_policy::compiled::DefaultTrackFilter {})
        | TrackFilter::Font(voom_policy::compiled::FontTrackFilter {})
        | TrackFilter::TitleContains(voom_policy::compiled::TitleContainsTrackFilter { .. })
        | TrackFilter::TitleMatches(voom_policy::compiled::TitleMatchesTrackFilter { .. }) => false,
    }
}

fn with_optional_diagnostic(
    plan: OperationPlan,
    code: Option<PlanningDiagnosticCode>,
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    operation_kind: PlanOperationKind,
) -> OperationPlan {
    let Some(code) = code else {
        return plan;
    };
    let message = plan.status_reason.clone();
    plan.with_diagnostic(
        PlanningDiagnostic::error(code, &message)
            .with_phase(phase_name)
            .with_operation_kind(operation_kind.as_str())
            .with_target(snapshot.target.clone()),
    )
}

fn audio_observed_state(
    snapshot: &MediaSnapshotInput,
    filter: Option<&TrackFilter>,
) -> Option<serde_json::Value> {
    let mut observed = serde_json::Map::new();
    if let Some(container) = &snapshot.container {
        observed.insert("container".to_owned(), json!(container));
    }
    if let Ok(selected) = selected_audio_streams(snapshot, filter) {
        observed.insert(
            "selected_audio_stream_count".to_owned(),
            json!(selected.len()),
        );
        let codecs = selected
            .iter()
            .filter_map(|stream| stream.codec.clone())
            .collect::<Vec<_>>();
        if !codecs.is_empty() {
            observed.insert("audio_codecs".to_owned(), json!(codecs));
        }
    }
    if observed.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(observed))
    }
}

fn audio_block_diagnostic(
    block: AudioPlanningBlock,
    operation_kind: PlanOperationKind,
) -> (PlanningDiagnosticCode, &'static str) {
    match block {
        AudioPlanningBlock::InsufficientSnapshotFacts => (
            PlanningDiagnosticCode::InsufficientSnapshotFacts,
            "snapshot stream facts are insufficient for audio planning",
        ),
        AudioPlanningBlock::UnsupportedSelector => (
            PlanningDiagnosticCode::UnsupportedMediaShape,
            "audio selector is not supported by audio planning",
        ),
        AudioPlanningBlock::ZeroMatches => (
            PlanningDiagnosticCode::UnsupportedMediaShape,
            if operation_kind == PlanOperationKind::ExtractAudio {
                "extract_audio selector matched zero audio streams"
            } else {
                "transcode_audio selector matched zero audio streams"
            },
        ),
        AudioPlanningBlock::NoVideo => (
            PlanningDiagnosticCode::UnsupportedMediaShape,
            "audio planning requires at least one video stream",
        ),
        AudioPlanningBlock::UnsupportedMediaShape => (
            PlanningDiagnosticCode::UnsupportedMediaShape,
            "media shape is not supported by audio planning",
        ),
        AudioPlanningBlock::SynthesisNotDownmix => (
            PlanningDiagnosticCode::UnsupportedMediaShape,
            "synthesize audio target channel count must be fewer than the source (a downmix)",
        ),
    }
}
