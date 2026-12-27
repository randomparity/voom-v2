//! Multi-file sliding-window policy coordinator.
//!
//! `run_phase_barrier` retains its public name and one-job durability contract,
//! but execution no longer forms whole-input barriers. A durable admission
//! cursor bounds the active file pipelines. Each admitted file plans and runs
//! its phases in order against its refreshed chain tip, promotes its terminal
//! artifact, reclaims superseded intermediates, and then releases its slot.
//! Phase-level reports are folded from durable per-file results after the window
//! drains.
//!
//! Responsibility map of the child modules:
//! - [`planning`] — phase planning/policy projection and report/summary aggregation.
//! - [`promotion`] — terminal-artifact placement into the operator output dir.
//! - [`finalize`] — per-file/per-phase durable row writing and payload/sqlite helpers.
//! - [`resume`] — resume reconciliation and chain-tip/snapshot projection.
//! - [`admission`] — `run_if` phase-gate admission and the file-window admission gate.
//! - [`dispositions`] — per-file phase dispositions and continued-phase resolution.
//! - [`phase_loop`] — the per-file phase pipeline (`PhaseLoop`).
//! - [`barrier`] — `run_phase_barrier*` entry points and owning-job lifecycle.
//! - [`space`] — deleting due held files, and the stop when storage is nearly full.
//! - [`window`] — the sliding file window and phase-summary persistence.

use std::collections::{BTreeMap, BTreeSet};

use voom_core::{FileAssetId, FileVersionId, JobId, VoomError};
use voom_plan::{ExecutionPlan, PlanningContext};
use voom_policy::PolicyInputSetDraft;
use voom_store::repo::execution::workflow_progress::FileAdmissionTier;
use voom_store::repo::execution::workflow_summaries::{
    FilePhaseOutcome, FilePhaseSummary, NewFileRunStart, PhaseSummary, WorkflowSummary,
};
use voom_store::repo::media::identity::MediaSnapshot;

use crate::cases::media::original_moves::MovedOriginal;
use crate::cases::policy::compliance::ComplianceExecutionOptions;

use super::execution::WorkerRuntimeRegistry;
use super::execution::executor::WorkflowFailureDisposition;

mod admission;
mod barrier;
mod decisions;
mod dispositions;
mod finalize;
mod phase_loop;
mod planning;
mod promotion;
mod resume;
mod space;
mod window;

use dispositions::Disposition;
use resume::ResumePreparation;

/// A file the coordinator is advancing through phases. `version_id`/`snapshot`
/// track the file's current chain tip and are refreshed after each commit.
#[derive(Debug, Clone)]
struct PhaseFile {
    pub(super) asset_id: FileAssetId,
    pub(super) version_id: FileVersionId,
    pub(super) snapshot: MediaSnapshot,
    pub(super) branch_id: String,
    pub(super) ordinal: u32,
    pub(super) admission_tier: FileAdmissionTier,
    /// First phase ordinal this file participates in (`0` for a fresh run; set by
    /// resume reconciliation). The loop passes a file through phases below this
    /// untouched (#165).
    pub(super) resume_ordinal: u32,
    /// Committed/skipped outcomes by phase ordinal. Fresh runs build this map
    /// as phases finish; resumed runs restore the inherited durable projection.
    pub(super) phase_history: BTreeMap<u32, FilePhaseOutcome>,
    /// An earlier run finished the file. Only its original is still to be replaced.
    pub(super) finished_before: bool,
}

fn run_starts_for_files(files: &[PhaseFile]) -> Vec<NewFileRunStart> {
    files
        .iter()
        .map(|file| NewFileRunStart {
            branch_id: file.branch_id.clone(),
            starting_file_version_id: file.version_id,
            starting_phase_ordinal: 0,
        })
        .collect()
}

/// Durable result of a phase-barrier run: the owning job's summary plus the
/// per-phase and per-`(file, phase)` rows the run wrote.
#[derive(Debug, Clone)]
pub struct CoordinatorOutcome {
    pub job_id: JobId,
    pub summary: WorkflowSummary,
    pub phases: Vec<PhaseSummary>,
    pub file_phases: Vec<FilePhaseSummary>,
    /// What became of the originals with `--replace-originals`.
    pub replacements: Vec<MovedOriginal>,
}

/// A phase-barrier run that failed after the job opened. `partial` carries the
/// per-`(file, phase)` rows for files that committed inline before the failure.
#[derive(Debug)]
pub struct CoordinatorError {
    pub source: VoomError,
    pub partial: Option<CoordinatorOutcome>,
}

impl From<VoomError> for CoordinatorError {
    /// Errors with no inline-committed work carry no partial outcome.
    fn from(source: VoomError) -> Self {
        Self {
            source,
            partial: None,
        }
    }
}

fn coordinator_cleanup_error(
    original: CoordinatorError,
    job_id: JobId,
    cleanup: &VoomError,
) -> CoordinatorError {
    CoordinatorError {
        source: VoomError::Internal(format!(
            "coordinator failed for job {job_id}: {}; finalizing the job also failed: {cleanup}",
            original.source
        )),
        partial: original.partial,
    }
}

/// A phase that failed during dispatch. `run_summary` is `Some` once the
/// executor actually ran the workflow (and so some files may have committed
/// inline before draining), `None` for a pre-dispatch bridge failure.
struct PhaseDispatchFailure {
    pub(super) source: VoomError,
    pub(super) run_summary: Option<crate::workflow::WorkflowRunSummary>,
    pub(super) job_failed: bool,
    pub(super) disposition: WorkflowFailureDisposition,
}

fn should_continue_after_dispatch_failure(
    failure: &PhaseDispatchFailure,
    error_strategy: voom_policy::ErrorStrategy,
) -> bool {
    failure.disposition == WorkflowFailureDisposition::IsolatedTicket
        && error_strategy == voom_policy::ErrorStrategy::Continue
}

/// Shared inputs for a fresh or resumed phase-barrier run. Everything here is
/// prepared before a new job opens, so validation failures do not create a job
/// that immediately needs cleanup.
pub(crate) struct PhaseBarrierRunInputs {
    policy: voom_policy::CompiledPolicy,
    context: PlanningContext,
    base_draft: PolicyInputSetDraft,
    files: Vec<PhaseFile>,
}

pub(crate) struct PreparedResumeRunInputs {
    policy: voom_policy::CompiledPolicy,
    context: PlanningContext,
    base_draft: PolicyInputSetDraft,
    preparation: ResumePreparation,
}

impl PhaseBarrierRunInputs {
    /// The versions that the run starts from.
    pub(crate) fn file_versions(&self) -> BTreeSet<FileVersionId> {
        self.files.iter().map(|file| file.version_id).collect()
    }
}

impl PreparedResumeRunInputs {
    pub(crate) fn file_versions(&self) -> BTreeSet<FileVersionId> {
        let files = &self.preparation.files;
        files.iter().map(|file| file.version_id).collect()
    }
}

/// Everything the phase-loop runner owns once an in-job run starts.
struct PhaseLoopInputs {
    job_id: JobId,
    policy: voom_policy::CompiledPolicy,
    context: PlanningContext,
    base_draft: PolicyInputSetDraft,
    files: Vec<PhaseFile>,
    seed_file_phases: Vec<FilePhaseSummary>,
    options: ComplianceExecutionOptions,
    runtimes: WorkerRuntimeRegistry,
}

/// Files split by whether this phase should advance them or preserve them until
/// their resume phase.
struct PhaseEntry {
    entering: Vec<PhaseFile>,
    passthrough: Vec<PhaseFile>,
}

/// Planner output plus the per-file dispositions the dispatcher and persistence
/// code both need for a phase.
struct PlannedPhase {
    plan: ExecutionPlan,
    report: voom_plan::ComplianceReport,
    dispositions: Vec<Disposition>,
    error_strategy: voom_policy::ErrorStrategy,
}

/// What the planner decided for a phase, also when the phase cannot run as planned.
struct DecidedPhase {
    decisions: Vec<voom_plan::PolicyDecision>,
    planned: Result<PlannedPhase, VoomError>,
}

#[derive(Clone)]
struct FilePhaseObservation {
    phase_ordinal: u32,
    phase_name: String,
    branch_id: String,
    input_ordinal: u32,
    snapshot: MediaSnapshot,
    gate_admitted: bool,
}

struct FilePipelineOutcome {
    last_run: Option<crate::workflow::WorkflowRunSummary>,
    continued_error: Option<VoomError>,
    replacement: Option<MovedOriginal>,
}

struct FilePipelineFailure {
    source: VoomError,
    last_run: Option<crate::workflow::WorkflowRunSummary>,
}

fn file_pipeline_failure(
    source: VoomError,
    last_run: Option<&crate::workflow::WorkflowRunSummary>,
) -> FilePipelineFailure {
    FilePipelineFailure {
        source,
        last_run: last_run.cloned(),
    }
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
