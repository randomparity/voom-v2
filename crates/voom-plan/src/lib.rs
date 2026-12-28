#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        reason = "planner tests assert deterministic JSON fixtures directly"
    )
)]
//! Deterministic execution-plan and compliance-report projection.
//!
//! This crate turns compiled policies plus observed media facts into deterministic
//! execution plans, phase plans, eligibility diagnostics, and compliance reports.
//! It performs no persistence, worker dispatch, or workflow coordination; callers
//! can reproduce every result from the same policy, input, and planning context.

pub mod compliance;
pub mod diagnostic;
pub mod eligibility;
#[cfg(any(test, feature = "test"))]
pub mod fixtures;
pub mod hash;
pub mod model;
pub mod planner;

pub use compliance::model::{
    CheckStatus, ComplianceCheck, ComplianceDiagnostic, ComplianceDiagnosticCode,
    ComplianceDiagnosticSeverity, ComplianceInputIdentity, ComplianceKind,
    CompliancePolicyIdentity, ComplianceProvenance, ComplianceReport, ComplianceSummary,
    ExecutionEligibility, IssueActionHint, ReportStatus,
};
pub use compliance::report::{ComplianceReportError, generate_compliance_report};
pub use compliance::{
    hash as compliance_hash, model as compliance_model, report as compliance_report,
};
pub use diagnostic::{PlanningDiagnostic, PlanningDiagnosticCode, PlanningDiagnosticSeverity};
pub use eligibility::{policy_uses_stream_conditions, stream_condition_eligibility_diagnostics};
#[cfg(any(test, feature = "test"))]
pub use fixtures::{GoldenPlanFixtureError, load_golden_compliance_report, load_golden_plan};
pub use hash::{edge_id, node_id, plan_hash, plan_id};
pub use model::{
    ArtifactExpectations, CapabilityHints, DependencyKind, Edge, Estimate, ExecutionPlan,
    InputIdentity, KeptOriginalVideo, NodeStatus, PlanNode, PlanOperationKind, PlanProvenance,
    PlanSummary, PlanningContext, PlanningRequest, PolicyIdentity, ProvenNvenc, ResourceEstimates,
    SafetyHints, SchedulingHints, TargetRef, VideoScoring,
};
pub use planner::transcode_video::kept_video_settings;
pub use planner::{
    ConditionEval, ConditionSource, ConditionTrace, DecisionCondition, DecisionOutcome,
    PlanGenerationError, PolicyDecision, gated_out_decisions, generate_plan, plan_phase,
    plan_phase_with_decisions,
};
