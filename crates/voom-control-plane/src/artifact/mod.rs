//! Artifact orchestration owned by the control plane.
//!
//! These modules coordinate staged files, artifact repository rows, verification
//! workers, host-side commits, and lifecycle events.

pub(crate) mod bootstrap;
pub(crate) mod commit;
pub(crate) mod fs;
pub(crate) mod inspect;
pub(crate) mod policy_target;
pub(crate) mod publication;
pub(crate) mod verify;
pub(crate) mod worker;

pub use commit::{
    CommitArtifactCommandError, CommitArtifactInput, CommitArtifactPreMutationReport,
    CommitArtifactReport, CommitRecoveryReport, ExtractionGroupAbandonment,
};
pub use inspect::{
    ArtifactDetail, ArtifactInspectionState, ArtifactListInput, ArtifactListPage, ArtifactSummary,
    CommitSummary, PathFacts, PathObservation, RecoverySummary, VerificationSummary,
};
pub use verify::{VerifyArtifactInput, VerifyArtifactReport};
pub use voom_store::repo::media::artifacts::CommitPlacementIntent;
