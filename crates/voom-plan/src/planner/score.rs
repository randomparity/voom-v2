//! The `score video` step, and what it asks of the encode before it (ADR 0189).

use serde_json::{Value, json};
use voom_policy::{MediaSnapshotInput, TargetRef};

use super::OperationPlan;
use crate::{
    NodeStatus, PlanOperationKind, PlanningDiagnostic, PlanningDiagnosticCode, VideoScoring,
};

pub(super) fn plan(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    payload: Value,
    scoring: &[VideoScoring],
) -> OperationPlan {
    let kind = PlanOperationKind::ScoreVideo;
    let step = |status, reason: &str, capability: Option<&str>| {
        let capability = capability.map(str::to_owned);
        OperationPlan::new(kind, payload, None, status, reason.to_owned(), capability)
    };
    let Some(scoring) = of(snapshot, scoring).filter(|scoring| scoring.due) else {
        let reason = "the video was not converted, was scored before, or its original is gone";
        return step(NodeStatus::NoOp, reason, None);
    };
    match &scoring.missing {
        Some(missing) => step(NodeStatus::Blocked, missing, None)
            .with_diagnostic(diagnostic(phase_name, snapshot, kind, missing)),
        None => step(
            NodeStatus::Planned,
            "the video will be scored against its original",
            Some("score_quality"),
        ),
    }
}

/// A score compares frames by their position, so the encoder must keep each one.
pub(super) fn keep_every_frame(mut plan: OperationPlan) -> OperationPlan {
    if plan.status == NodeStatus::Planned {
        plan.operation_payload["keep_every_frame"] = json!(true);
    }
    plan
}

/// Does not start to convert a file that nobody could score afterwards. A file that was converted
/// already gets its other steps, but no further encode.
pub(super) fn require_scorers(
    mut plan: OperationPlan,
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    scoring: &[VideoScoring],
) -> OperationPlan {
    let is_encode = plan.operation_kind == PlanOperationKind::TranscodeVideo;
    if plan.status != NodeStatus::Planned || !changes_file(plan.operation_kind) {
        return plan;
    }
    let scoring = of(snapshot, scoring).filter(|scoring| is_encode || !scoring.due);
    if let Some(missing) = scoring.and_then(|scoring| scoring.missing.as_ref()) {
        let diagnostic = diagnostic(phase_name, snapshot, plan.operation_kind, missing);
        plan.status = NodeStatus::Blocked;
        plan.status_reason.clone_from(missing);
        plan.capability = None;
        return plan.with_diagnostic(diagnostic);
    }
    plan
}

fn changes_file(kind: PlanOperationKind) -> bool {
    !matches!(
        kind,
        PlanOperationKind::ExtractAudio
            | PlanOperationKind::VerifyArtifact
            | PlanOperationKind::ScoreVideo
    )
}

fn of<'a>(snapshot: &MediaSnapshotInput, scoring: &'a [VideoScoring]) -> Option<&'a VideoScoring> {
    scoring.iter().find(|scoring| {
        snapshot.target
            == TargetRef::FileVersion {
                id: scoring.file_version_id,
            }
    })
}

fn diagnostic(
    phase_name: &str,
    snapshot: &MediaSnapshotInput,
    kind: PlanOperationKind,
    message: &str,
) -> PlanningDiagnostic {
    PlanningDiagnostic::error(PlanningDiagnosticCode::QualityScorerMissing, message)
        .with_phase(phase_name)
        .with_operation_kind(kind.as_str())
        .with_target(snapshot.target.clone())
}
