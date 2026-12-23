use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use voom_store::StoreTx;

use secrecy::SecretString;
use serde_json::json;
use voom_core::{
    ErrorCode, FailureClass, FileVersionId, JobId, OperationKind, PolicyInputSetId,
    PolicyVersionId, TicketId, TicketOperation, VoomError, WorkerId,
};
use voom_events::{Event, SubjectType, payload::IssueLifecyclePayload};
use voom_plan::PlanOperationKind;
use voom_store::repo::execution::workflow_progress::{FileProgress, FileProgressState};
use voom_store::repo::execution::workflow_summaries::{FilePhaseOutcome, FilePhaseSummary};
use voom_store::repo::issues::{
    PolicyIssueDraft, PolicyIssueMutation, PolicyIssueMutationKind, PolicyIssueStatus,
};
use voom_worker_protocol::{HttpClient, WorkerCredentials};

use crate::ControlPlane;
use crate::cases::{append_event, commit_tx};
use crate::local_worker::NVIDIA_STARTUP_TIMEOUT;
use crate::workflow::WorkerRuntimeRegistry;
use crate::workflow::coordinator::{PhaseBarrierRunInputs, PreparedResumeRunInputs};
use crate::workflow::execution::executor::{WorkflowExecutorOptions, WorkflowQueueOptions};
use crate::workflow::ticket_results::{OrderedTicketResult, ordered_ticket_result};
use voom_store::tx::begin_read_then_write;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ComplianceReportData {
    pub plan: voom_plan::ExecutionPlan,
    pub report: voom_plan::ComplianceReport,
    /// Durable backup records for the file versions this report's plan targets.
    /// Reflects durable state: empty until an execute run with `--backup-root`
    /// has produced backups, and empty for synthetic-fixture previews (which
    /// have no real file versions). Attached at this control-plane layer so the
    /// pure planner report and its `report_hash` stay unaffected (ADR 0025).
    pub backups: Vec<BackupEvidence>,
}

/// A durable backup record surfaced as report evidence.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackupEvidence {
    pub id: u64,
    pub source_file_version_id: u64,
    pub status: &'static str,
    pub provider: String,
    pub destination_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub created_at: String,
}

impl From<voom_store::repo::media::backups::Backup> for BackupEvidence {
    fn from(backup: voom_store::repo::media::backups::Backup) -> Self {
        Self {
            id: backup.id.0,
            source_file_version_id: backup.source_file_version_id.0,
            status: backup.status.as_str(),
            provider: backup.provider,
            destination_path: backup.destination_path,
            size_bytes: backup.size_bytes,
            checksum: backup.checksum,
            error_code: backup.error_code,
            created_at: voom_core::format_iso8601(backup.created_at),
        }
    }
}

/// Per-file-version cap on backup records pulled into report evidence.
const BACKUP_EVIDENCE_LIMIT: u32 = 100;

/// Distinct source file versions a plan targets, via each node's `FileVersion`
/// target ref (the planner keys real-file nodes on `TargetRef::FileVersion` —
/// see `coordinator/planning.rs` / `executor/tickets.rs`). `BTreeSet` gives a
/// deterministic ascending order for report evidence.
pub(crate) fn plan_file_version_targets(
    plan: &voom_plan::ExecutionPlan,
) -> std::collections::BTreeSet<FileVersionId> {
    let mut ids = std::collections::BTreeSet::new();
    for node in &plan.nodes {
        if let voom_plan::TargetRef::FileVersion { id } = node.target {
            ids.insert(id);
        }
    }
    ids
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IssueApplicationSummary {
    pub created_count: u32,
    pub updated_count: u32,
    pub resolved_count: u32,
    pub skipped_count: u32,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ComplianceApplyData {
    pub report: voom_plan::ComplianceReport,
    pub issues: IssueApplicationSummary,
}

/// Ordered published or historical sidecar facts from one extraction output.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum ComplianceAudioExtractOutput {
    Published(crate::audio::ExecuteExtractAudioOutputReport),
    Legacy(ComplianceLegacyAudioExtractOutput),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ComplianceLegacyAudioExtractOutput {
    pub output_id: Option<String>,
    pub staged_artifact_handle_id: u64,
    pub staged_artifact_location_id: u64,
    pub verification_id: u64,
    pub commit_record_id: u64,
    pub result_file_version_id: u64,
    pub result_file_location_id: u64,
    pub staging_path: String,
    pub target_path: String,
    pub legacy_singleton: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ComplianceLegacyAudioExtractResult {
    pub job_id: u64,
    pub ticket_id: u64,
    pub lease_id: u64,
    pub source_file_version_id: u64,
    pub source_file_location_id: u64,
    pub staged_artifact_handle_id: u64,
    pub staged_artifact_location_id: u64,
    pub verification_id: u64,
    pub commit_record_id: u64,
    pub result_file_version_id: u64,
    pub result_file_location_id: u64,
    pub staging_path: String,
    pub target_path: String,
    #[serde(default)]
    pub commit_recovery_required: Option<serde_json::Value>,
}

impl From<ComplianceLegacyAudioExtractResult> for ComplianceLegacyAudioExtractOutput {
    fn from(result: ComplianceLegacyAudioExtractResult) -> Self {
        let ComplianceLegacyAudioExtractResult {
            job_id: _,
            ticket_id: _,
            lease_id: _,
            source_file_version_id: _,
            source_file_location_id: _,
            staged_artifact_handle_id,
            staged_artifact_location_id,
            verification_id,
            commit_record_id,
            result_file_version_id,
            result_file_location_id,
            staging_path,
            target_path,
            commit_recovery_required: _,
        } = result;
        Self {
            output_id: None,
            staged_artifact_handle_id,
            staged_artifact_location_id,
            verification_id,
            commit_record_id,
            result_file_version_id,
            result_file_location_id,
            staging_path,
            target_path,
            legacy_singleton: true,
        }
    }
}

impl ComplianceAudioExtractOutput {
    #[must_use]
    pub fn output_id(&self) -> Option<&str> {
        match self {
            Self::Published(output) => output.output_id.as_deref(),
            Self::Legacy(output) => output.output_id.as_deref(),
        }
    }

    #[must_use]
    pub fn source_snapshot_stream_id(&self) -> Option<&str> {
        match self {
            Self::Published(output) => Some(output.source_snapshot_stream_id.as_str()),
            Self::Legacy(_) => None,
        }
    }

    #[must_use]
    pub fn source_provider_stream_index(&self) -> Option<u32> {
        match self {
            Self::Published(output) => Some(output.source_provider_stream_index),
            Self::Legacy(_) => None,
        }
    }

    #[must_use]
    pub fn result_file_version_id(&self) -> u64 {
        match self {
            Self::Published(output) => output.result_file_version_id.0,
            Self::Legacy(output) => output.result_file_version_id,
        }
    }

    #[must_use]
    pub fn result_file_location_id(&self) -> u64 {
        match self {
            Self::Published(output) => output.result_file_location_id.0,
            Self::Legacy(output) => output.result_file_location_id,
        }
    }

    #[must_use]
    pub fn is_legacy_singleton(&self) -> bool {
        matches!(self, Self::Legacy(_))
    }
}

/// One ordered synthesized companion collected from a successful workflow ticket.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ComplianceAudioSynthesisCompanion {
    pub synthesis_operation_id: String,
    pub synthesis_operation_key: String,
    #[serde(flatten)]
    pub companion: crate::audio::ExecuteSynthesisCompanionReport,
}

fn decode_compliance_extract_result(
    ticket_id: TicketId,
    result: &serde_json::Value,
) -> Result<Vec<ComplianceAudioExtractOutput>, VoomError> {
    let encoded = serde_json::to_string(result).map_err(|error| {
        VoomError::Internal(format!(
            "serialize audio extraction ticket {ticket_id} result: {error}"
        ))
    })?;
    match ordered_ticket_result(&encoded)? {
        OrderedTicketResult::Outputs(outputs) => outputs
            .into_iter()
            .map(|output| {
                serde_json::from_value(output)
                    .map(ComplianceAudioExtractOutput::Published)
                    .map_err(|error| {
                        VoomError::database(format!(
                            "audio extraction ticket {ticket_id} published output is malformed: \
                             {error}"
                        ))
                    })
            })
            .collect(),
        OrderedTicketResult::Scalar(result) => {
            let result: ComplianceLegacyAudioExtractResult = serde_json::from_value(result)
                .map_err(|error| {
                    VoomError::database(format!(
                        "audio extraction ticket {ticket_id} legacy result is malformed: {error}"
                    ))
                })?;
            Ok(vec![ComplianceAudioExtractOutput::Legacy(result.into())])
        }
    }
}

fn decode_compliance_synthesis_result(
    ticket_id: TicketId,
    result: &serde_json::Value,
) -> Result<Vec<ComplianceAudioSynthesisCompanion>, VoomError> {
    let object = result.as_object().ok_or_else(|| {
        VoomError::database(format!(
            "audio synthesis ticket {ticket_id} result must be an object"
        ))
    })?;
    let operation_id = object.get("synthesis_operation_id");
    let operation_key = object.get("synthesis_operation_key");
    let companions = object.get("synthesized_companions");
    if operation_id.is_none() && operation_key.is_none() && companions.is_none() {
        return Ok(Vec::new());
    }
    let operation_id = operation_id
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| malformed_synthesis_report(ticket_id))?;
    let operation_key = operation_key
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| malformed_synthesis_report(ticket_id))?;
    let companions = companions
        .and_then(serde_json::Value::as_array)
        .filter(|companions| !companions.is_empty())
        .ok_or_else(|| malformed_synthesis_report(ticket_id))?;
    companions
        .iter()
        .cloned()
        .map(|companion| {
            serde_json::from_value(companion)
                .map(|companion| ComplianceAudioSynthesisCompanion {
                    synthesis_operation_id: operation_id.to_owned(),
                    synthesis_operation_key: operation_key.to_owned(),
                    companion,
                })
                .map_err(|error| {
                    VoomError::database(format!(
                        "audio synthesis ticket {ticket_id} companion is malformed: {error}"
                    ))
                })
        })
        .collect()
}

fn malformed_synthesis_report(ticket_id: TicketId) -> VoomError {
    VoomError::database(format!(
        "audio synthesis ticket {ticket_id} must contain operation id, operation key, and \
         non-empty ordered companions together"
    ))
}

/// The durable result of a `compliance execute` run: the issues applied from
/// the initial report, plus the phase-barrier coordinator's job-grain summary
/// and per-phase / per-`(file, phase)` rows. The flat single-report / flat-ticket
/// shape of Sprints 12–15 is relocated here — per-phase reports live on
/// [`PhaseSummaryView`], and the tickets each branch ran live on
/// [`FilePhaseSummaryView::ticket_ids`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct ComplianceExecuteData {
    /// Execute-only: the applied-findings summary from this run's initial report.
    /// Intentionally absent from `report --job-id`, which regenerates and applies
    /// nothing; every other field here matches [`ComplianceRunReportData`].
    pub issues: IssueApplicationSummary,
    pub summary: WorkflowSummaryView,
    pub phases: Vec<PhaseSummaryView>,
    pub file_phases: Vec<FilePhaseSummaryView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifact_verifications: Vec<ArtifactVerificationView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audio_extract_outputs: Vec<ComplianceAudioExtractOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audio_synthesis_companions: Vec<ComplianceAudioSynthesisCompanion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_phase_index: Option<usize>,
}

impl ComplianceExecuteData {
    fn from_outcome(
        issues: IssueApplicationSummary,
        outcome: &crate::workflow::coordinator::CoordinatorOutcome,
        progress: ProgressCountsView,
        audio_extract_outputs: Vec<ComplianceAudioExtractOutput>,
        audio_synthesis_companions: Vec<ComplianceAudioSynthesisCompanion>,
        artifact_verifications: Vec<ArtifactVerificationView>,
    ) -> Self {
        let phases: Vec<PhaseSummaryView> =
            outcome.phases.iter().map(PhaseSummaryView::from).collect();
        let latest_phase_index = latest_phase_index(&phases);
        let file_phases: Vec<FilePhaseSummaryView> = outcome
            .file_phases
            .iter()
            .map(FilePhaseSummaryView::from)
            .collect();
        Self {
            issues,
            summary: WorkflowSummaryView::from_summary(&outcome.summary, progress),
            phases,
            file_phases,
            artifact_verifications,
            audio_extract_outputs,
            audio_synthesis_companions,
            latest_phase_index,
        }
    }
}

/// Index into an ascending-`phase_ordinal` phase chain of the latest (highest
/// `phase_ordinal`) phase. `None` for a zero-phase run. Shared by `execute` and
/// `report --job-id` so both modes compute the latest-phase pointer identically.
fn latest_phase_index(phases: &[PhaseSummaryView]) -> Option<usize> {
    phases.len().checked_sub(1)
}

/// Job-grain workflow summary, rendered without the nondeterministic
/// `elapsed`/`created_at` columns so the CLI golden is stable.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WorkflowSummaryView {
    pub job_id: u64,
    pub branch_count: u32,
    pub ticket_count: u32,
    pub dispatch_count: u64,
    pub retry_count: u64,
    pub failure_count: u64,
    pub peak_active_workflow_leases: u32,
    pub per_operation: serde_json::Value,
    /// Per-file progress breakdown for the run, derived from the per-`(file,
    /// phase)` rows. Available in the `execute` output and, once the run has
    /// recorded its summary, from `report --job-id`; it is a recorded-run
    /// breakdown, not a live mid-run ticker (#287).
    pub progress: ProgressCountsView,
}

impl WorkflowSummaryView {
    fn from_summary(
        summary: &voom_store::repo::execution::workflow_summaries::WorkflowSummary,
        progress: ProgressCountsView,
    ) -> Self {
        Self {
            job_id: summary.job_id.0,
            branch_count: summary.branch_count,
            ticket_count: summary.ticket_count,
            dispatch_count: summary.dispatch_count,
            retry_count: summary.retry_count,
            failure_count: summary.failure_count,
            peak_active_workflow_leases: summary.peak_active_workflow_leases,
            per_operation: summary.per_operation.clone(),
            progress,
        }
    }
}

/// Per-file progress counts for a run. `total` is every input file. A file that has
/// finished the policy is `completed` or `skipped` by its latest phase outcome;
/// `skipped` is its own bucket because a compliant file is finished, not outstanding.
/// A file whose latest phase was blocked is `failed`. Every other file is `remaining`,
/// which is `0` for a successful run.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProgressCountsView {
    pub total: u32,
    pub completed: u32,
    pub failed: u32,
    pub skipped: u32,
    pub remaining: u32,
}

/// `outcomes` holds `(branch_id, phase_ordinal, outcome)` for each recorded phase.
fn progress_counts<'a>(
    files: &'a [FileProgress],
    outcomes: impl IntoIterator<Item = (&'a str, u32, FilePhaseOutcome)>,
) -> ProgressCountsView {
    let mut latest: BTreeMap<&str, (u32, FilePhaseOutcome)> = BTreeMap::new();
    for (branch_id, phase_ordinal, outcome) in outcomes {
        let entry = latest.entry(branch_id).or_insert((phase_ordinal, outcome));
        if phase_ordinal >= entry.0 {
            *entry = (phase_ordinal, outcome);
        }
    }

    let mut counts = ProgressCountsView {
        total: u32::try_from(files.len()).unwrap_or(u32::MAX),
        ..ProgressCountsView::default()
    };
    for file in files {
        let finished = file.state == FileProgressState::Terminal;
        let outcome = latest
            .get(file.branch_id.as_str())
            .map(|(_, outcome)| *outcome);
        match outcome {
            Some(FilePhaseOutcome::Blocked) => counts.failed += 1,
            Some(FilePhaseOutcome::Committed | FilePhaseOutcome::Verified) if finished => {
                counts.completed += 1;
            }
            Some(FilePhaseOutcome::Skipped) if finished => counts.skipped += 1,
            _ => counts.remaining += 1,
        }
    }
    counts
}

/// Per-phase summary, rendered without the row `id`/`created_at`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PhaseSummaryView {
    pub phase_ordinal: u32,
    pub phase_name: String,
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<serde_json::Value>,
}

impl From<&voom_store::repo::execution::workflow_summaries::PhaseSummary> for PhaseSummaryView {
    fn from(phase: &voom_store::repo::execution::workflow_summaries::PhaseSummary) -> Self {
        Self {
            phase_ordinal: phase.phase_ordinal,
            phase_name: phase.phase_name.clone(),
            outcome: phase.outcome.as_str(),
            report_id: phase.report.as_ref().map(|report| report.report_id.clone()),
            report: phase.report.as_ref().map(|report| report.report.clone()),
        }
    }
}

/// Per-`(file, phase)` summary, rendered without the row `id`/`created_at`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FilePhaseSummaryView {
    pub phase_ordinal: u32,
    pub branch_id: String,
    pub outcome: &'static str,
    pub ticket_ids: Vec<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub produced_file_version_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub produced_file_location_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_handle_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_verification_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reprobe_snapshot_id: Option<u64>,
}

impl From<&voom_store::repo::execution::workflow_summaries::FilePhaseSummary>
    for FilePhaseSummaryView
{
    fn from(
        file_phase: &voom_store::repo::execution::workflow_summaries::FilePhaseSummary,
    ) -> Self {
        Self {
            phase_ordinal: file_phase.phase_ordinal,
            branch_id: file_phase.branch_id.clone(),
            outcome: file_phase.outcome.as_str(),
            ticket_ids: file_phase.ticket_ids.iter().map(|id| id.0).collect(),
            produced_file_version_id: file_phase.produced_file_version_id.map(|id| id.0),
            produced_file_location_id: file_phase.produced_file_location_id.map(|id| id.0),
            artifact_handle_id: file_phase.artifact_handle_id.map(|id| id.0),
            artifact_verification_id: file_phase.artifact_verification_id.map(|id| id.0),
            reprobe_snapshot_id: file_phase.reprobe_snapshot_id.map(|id| id.0),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ArtifactVerificationView {
    pub verification_id: u64,
    pub ticket_id: Option<u64>,
    pub lease_id: Option<u64>,
    pub artifact_handle_id: u64,
    pub artifact_location_id: u64,
    pub worker_id: u64,
    pub status: &'static str,
    pub path: String,
    pub expected_size_bytes: u64,
    pub expected_checksum: String,
    pub observed_size_bytes: Option<u64>,
    pub observed_checksum: Option<String>,
    pub failure_class: Option<FailureClass>,
    pub error_code: Option<ErrorCode>,
    pub message: Option<String>,
}

impl From<voom_store::repo::media::artifacts::ArtifactVerification> for ArtifactVerificationView {
    fn from(value: voom_store::repo::media::artifacts::ArtifactVerification) -> Self {
        Self {
            verification_id: value.id.0,
            ticket_id: value.workflow_ticket_id.map(|id| id.0),
            lease_id: value.workflow_lease_id.map(|id| id.0),
            artifact_handle_id: value.artifact_handle_id.0,
            artifact_location_id: value.artifact_location_id.0,
            worker_id: value.worker_id.0,
            status: value.status.as_str(),
            path: value.path,
            expected_size_bytes: value.expected_size_bytes,
            expected_checksum: value.expected_checksum,
            observed_size_bytes: value.observed_size_bytes,
            observed_checksum: value.observed_checksum,
            failure_class: value.failure_class,
            error_code: value.error_code,
            message: value.message,
        }
    }
}

pub const DEFAULT_MAX_IN_FLIGHT_FILES: usize = 4;
pub const DEFAULT_ACCELERATOR_UNAVAILABLE_TIMEOUT_SECONDS: u64 = 15 * 60;

#[derive(Debug, Clone)]
pub struct ComplianceExecutionOptions {
    /// Prior job to reconcile when executing through the compliance facade.
    /// The caller must stop its executor and retain the original policy/input.
    pub prior_job_id: Option<JobId>,
    /// Maximum number of file pipelines admitted into the coordinator's
    /// staging-residency window at once.
    pub max_in_flight_files: usize,
    /// Maximum time a ticket waits, without consuming an attempt, for a
    /// previously advertised accelerator to become reachable again.
    pub accelerator_unavailable_timeout: Duration,
    pub transcode_staging_root: PathBuf,
    pub transcode_target_dir: PathBuf,
    pub remux_staging_root: PathBuf,
    pub remux_target_dir: PathBuf,
    pub audio_staging_root: PathBuf,
    pub audio_target_dir: PathBuf,
    /// Opt-in backup-before-mutation destination root (`--backup-root`). `Some`
    /// backs up every mutating operation's source here before dispatch; `None`
    /// disables the gate. A safety policy with `backup_required` drives this hook:
    /// backup required with no root supplied fail-closes the run (ADR 0025/0028).
    pub backup_root: Option<PathBuf>,
    /// Opt-in safety policy slug (`--safety-policy`). `Some` makes `execute` read
    /// that durable safety policy and enforce it fail-closed before any dispatch
    /// (ADR 0028); `None` leaves the manual execute path unchanged.
    pub safety_policy_slug: Option<String>,
}

impl Default for ComplianceExecutionOptions {
    fn default() -> Self {
        Self {
            prior_job_id: None,
            max_in_flight_files: DEFAULT_MAX_IN_FLIGHT_FILES,
            accelerator_unavailable_timeout: WorkflowQueueOptions::default()
                .accelerator_unavailable_timeout,
            transcode_staging_root: PathBuf::from("/tmp/voom/transcode/staging"),
            transcode_target_dir: PathBuf::from("/tmp/voom/transcode/output"),
            remux_staging_root: PathBuf::from("/tmp/voom/remux/staging"),
            remux_target_dir: PathBuf::from("/tmp/voom/remux/output"),
            audio_staging_root: PathBuf::from("/tmp/voom/audio/staging"),
            audio_target_dir: PathBuf::from("/tmp/voom/audio/output"),
            // Backup destinations resolve durably through library-root defaults
            // (`LibraryRoot.default_backup_root_id`); the facade only tracks
            // operator opt-in for the ADR 0025 safety gate.
            backup_root: None,
            safety_policy_slug: None,
        }
    }
}

impl ComplianceExecutionOptions {
    pub(crate) fn file_window_limit(&self) -> Result<u32, VoomError> {
        if self.max_in_flight_files == 0 {
            return Err(VoomError::Config(
                "max_in_flight_files must be positive".to_owned(),
            ));
        }
        if self.accelerator_unavailable_timeout <= NVIDIA_STARTUP_TIMEOUT {
            return Err(VoomError::Config(format!(
                "accelerator unavailable timeout must exceed the NVIDIA startup timeout of {} seconds",
                NVIDIA_STARTUP_TIMEOUT.as_secs()
            )));
        }
        u32::try_from(self.max_in_flight_files).map_err(|error| {
            VoomError::Config(format!(
                "max_in_flight_files exceeds supported range: {error}"
            ))
        })
    }

    /// Route a single staging-root override to every operation family.
    pub fn apply_staging_root(&mut self, root: PathBuf) {
        self.transcode_staging_root.clone_from(&root);
        self.remux_staging_root.clone_from(&root);
        self.audio_staging_root = root;
    }

    /// Route a single output-directory override to every operation family.
    pub fn apply_output_dir(&mut self, dir: PathBuf) {
        self.transcode_target_dir.clone_from(&dir);
        self.remux_target_dir.clone_from(&dir);
        self.audio_target_dir = dir;
    }

    /// Per-operation `(working dir, --output-dir)` pairs the phase-barrier
    /// coordinator uses for post-run promotion. Every phase commits its artifact
    /// into the working dir (see [`committed_working_dir`]); after the run each
    /// file's terminal artifact is moved from its working dir into the matching
    /// `output_dir`. The `*_target_dir` fields carry the operator's intended
    /// `--output-dir`, NOT the commit target.
    pub(crate) fn promotion_plan(&self) -> PromotionPlan {
        PromotionPlan {
            pairs: vec![
                PromotionPair {
                    working_dir: committed_working_dir(&self.transcode_staging_root, "transcode"),
                    output_dir: self.transcode_target_dir.clone(),
                },
                PromotionPair {
                    working_dir: committed_working_dir(&self.remux_staging_root, "remux"),
                    output_dir: self.remux_target_dir.clone(),
                },
                PromotionPair {
                    working_dir: committed_working_dir(&self.audio_staging_root, "audio"),
                    output_dir: self.audio_target_dir.clone(),
                },
            ],
        }
    }
}

/// Subdirectory of a staging root that holds committed-but-not-yet-promoted
/// artifacts, partitioned per operation so each family's working dir is a
/// distinct prefix (promotion matches a terminal artifact to its output dir by
/// working-dir prefix).
const COMMITTED_SUBDIR: &str = ".committed";

/// The directory a given operation family commits its artifacts into. Distinct
/// from the operator's `--output-dir`: intermediate (non-terminal) artifacts
/// stay here, and only each file's terminal artifact is promoted out.
pub(crate) fn committed_working_dir(staging_root: &Path, operation: &str) -> PathBuf {
    staging_root.join(COMMITTED_SUBDIR).join(operation)
}

/// One operation family's commit working dir paired with the operator output
/// dir its terminal artifacts promote into.
#[derive(Debug, Clone)]
pub(crate) struct PromotionPair {
    pub(crate) working_dir: PathBuf,
    pub(crate) output_dir: PathBuf,
}

/// Per-operation promotion pairs for a run, derived from the execution options.
#[derive(Debug, Clone)]
pub(crate) struct PromotionPlan {
    pub(crate) pairs: Vec<PromotionPair>,
}

impl From<ComplianceExecutionOptions> for WorkflowExecutorOptions {
    fn from(options: ComplianceExecutionOptions) -> Self {
        // Destructure exhaustively so a new facade path field is a compile
        // error here rather than being silently dropped by `..default()`.
        let ComplianceExecutionOptions {
            prior_job_id: _,
            max_in_flight_files,
            accelerator_unavailable_timeout,
            transcode_staging_root,
            transcode_target_dir,
            remux_staging_root,
            remux_target_dir,
            audio_staging_root,
            audio_target_dir,
            backup_root,
            safety_policy_slug,
        } = options;
        let _ = max_in_flight_files;
        // The safety policy slug is consumed by the pre-dispatch fail-closed gate
        // (see `execute_compliance_policy_with_options`), not by the workflow
        // executor; drop it here.
        let _ = safety_policy_slug;
        // Each operation's staging root/output dir still feeds the #528-excluded
        // post-run promotion plan directly off these options; the workflow
        // executor itself no longer carries byte-path configuration.
        let _ = (
            &transcode_staging_root,
            &transcode_target_dir,
            &remux_staging_root,
            &remux_target_dir,
            &audio_staging_root,
            &audio_target_dir,
        );
        let _ = backup_root;
        Self {
            queue: WorkflowQueueOptions {
                accelerator_unavailable_timeout,
                ..WorkflowQueueOptions::default()
            },
            ..WorkflowExecutorOptions::default()
        }
    }
}

/// Read-only view of a completed run's durable workflow summary: the job-grain
/// counters, the ordered per-phase chain (each carrying its folded report), the
/// per-`(file, phase)` rows, and an index into `phases` of the latest (highest
/// `phase_ordinal`) phase. An index, not a duplicated row, so the latest
/// report has a single wire representation (ADR-0010).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ComplianceRunReportData {
    pub summary: WorkflowSummaryView,
    pub phases: Vec<PhaseSummaryView>,
    pub file_phases: Vec<FilePhaseSummaryView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifact_verifications: Vec<ArtifactVerificationView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audio_extract_outputs: Vec<ComplianceAudioExtractOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audio_synthesis_companions: Vec<ComplianceAudioSynthesisCompanion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_phase_index: Option<usize>,
}

#[derive(Debug)]
pub struct ComplianceExecuteError {
    pub source: VoomError,
    pub partial: Option<ComplianceExecuteData>,
}

pub(crate) struct DurableComplianceInputs {
    pub(crate) version: voom_store::repo::policy::policies::PolicyVersion,
    pub(crate) input: voom_store::repo::policy::policy_inputs::PolicyInputSet,
}

enum PreparedComplianceRun {
    Fresh(PhaseBarrierRunInputs),
    Resume(PreparedResumeRunInputs),
}

impl ControlPlane {
    /// Generate a compliance report from the current accepted policy version
    /// and durable policy input set.
    ///
    /// # Errors
    /// Returns `NotFound` for missing durable inputs, `PolicyValidationError`
    /// for stale policy versions, and report/planner errors otherwise.
    pub async fn generate_compliance_report(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
    ) -> Result<ComplianceReportData, VoomError> {
        let inputs = self
            .load_current_accepted_policy_and_input(policy_version_id, input_set_id)
            .await?;
        let policy = self.compiled_policy_for_version(&inputs.version).await?;
        let input = self
            .resolve_stored_planning_input(&policy, inputs.input)
            .await?;
        let plan = super::plans::plan_compiled_policy_with_input(
            policy,
            input.draft,
            voom_plan::PlanningContext {
                policy_document_id: Some(inputs.version.policy_document_id),
                policy_version_id: Some(inputs.version.id),
                policy_input_set_id: Some(input_set_id),
                ..voom_plan::PlanningContext::default()
            },
        )?;
        let report = voom_plan::generate_compliance_report(&plan)
            .map_err(voom_plan::ComplianceReportError::into_voom_error)?;
        let backups = self.backup_evidence_for_plan(&plan).await?;
        Ok(ComplianceReportData {
            plan,
            report,
            backups,
        })
    }

    /// Collect durable backup records for every source file version the plan
    /// targets, ordered deterministically (`source_file_version_id`, then the
    /// repo's `created_at ASC, id ASC`). Empty for synthetic previews.
    async fn backup_evidence_for_plan(
        &self,
        plan: &voom_plan::ExecutionPlan,
    ) -> Result<Vec<BackupEvidence>, VoomError> {
        let mut evidence = Vec::new();
        for file_version_id in plan_file_version_targets(plan) {
            let rows = self
                .backups()
                .list_by_file_version(file_version_id, BACKUP_EVIDENCE_LIMIT)
                .await?;
            evidence.extend(rows.into_iter().map(BackupEvidence::from));
        }
        Ok(evidence)
    }

    /// Apply actionable compliance report checks to durable policy issues.
    ///
    /// # Errors
    /// Propagates durable input, report, issue, and event append failures.
    pub async fn apply_compliance_report(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
    ) -> Result<ComplianceApplyData, VoomError> {
        let report_data = self
            .generate_compliance_report(policy_version_id, input_set_id)
            .await?;
        self.apply_generated_compliance_report(&report_data, policy_version_id)
            .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Sprint 6 apply flow keeps issue upsert, exact resolve, stale resolve, and event emission visibly ordered"
    )]
    async fn apply_generated_compliance_report(
        &self,
        report_data: &ComplianceReportData,
        policy_version_id: PolicyVersionId,
    ) -> Result<ComplianceApplyData, VoomError> {
        let policy_document_id =
            report_data.report.policy.document_id.ok_or_else(|| {
                VoomError::ComplianceReport("missing policy document id".to_owned())
            })?;
        let input_set_id =
            report_data.report.input.input_set_id.ok_or_else(|| {
                VoomError::ComplianceReport("missing policy input set id".to_owned())
            })?;
        let prefix = dedupe_prefix(policy_document_id, input_set_id);
        let now = self.clock().now();
        let mut tx =
            begin_read_then_write(&self.pool, "compliance: apply_generated_compliance_report")
                .await?;
        let mut summary = IssueApplicationSummary::default();
        let mut emitted_keys = BTreeSet::new();

        for check in &report_data.report.checks {
            if !matches!(
                check.issue_action_hint,
                voom_plan::IssueActionHint::CreateOrUpdateOpen
                    | voom_plan::IssueActionHint::CreateOrUpdatePlanned
                    | voom_plan::IssueActionHint::ResolveMatching
            ) {
                summary.skipped_count += 1;
                continue;
            }
            let key = dedupe_key(policy_document_id, input_set_id, check)?;
            emitted_keys.insert(key.clone());
            match check.issue_action_hint {
                voom_plan::IssueActionHint::CreateOrUpdatePlanned
                | voom_plan::IssueActionHint::CreateOrUpdateOpen => {
                    let mutation = self
                        .issues()
                        .upsert_policy_noncompliant_in_tx(&mut tx, issue_draft(&key, check), now)
                        .await?;
                    count_and_emit_issue_event(
                        self,
                        &mut tx,
                        &mut summary,
                        mutation,
                        policy_version_id,
                        Some(report_data.report.report_id.clone()),
                        now,
                    )
                    .await?;
                }
                voom_plan::IssueActionHint::ResolveMatching => {
                    if let Some(mutation) = self
                        .issues()
                        .resolve_policy_noncompliant_by_dedupe_key_in_tx(
                            &mut tx,
                            &key,
                            &format!("Policy compliance resolved: {}", check.compliance_kind),
                            "Current compliance report marks this check compliant.",
                            now,
                        )
                        .await?
                    {
                        count_and_emit_issue_event(
                            self,
                            &mut tx,
                            &mut summary,
                            mutation,
                            policy_version_id,
                            Some(report_data.report.report_id.clone()),
                            now,
                        )
                        .await?;
                    } else {
                        summary.skipped_count += 1;
                    }
                }
                voom_plan::IssueActionHint::None => {}
            }
        }

        for row in self
            .issues()
            .list_live_policy_noncompliant_by_dedupe_prefix_in_tx(&mut tx, &prefix)
            .await?
        {
            if emitted_keys.contains(&row.dedupe_key) {
                continue;
            }
            if let Some(mutation) = self
                .issues()
                .resolve_policy_noncompliant_by_dedupe_key_in_tx(
                    &mut tx,
                    &row.dedupe_key,
                    "Policy compliance resolved: check no longer emitted",
                    "Current compliance report no longer emits this check.",
                    now,
                )
                .await?
            {
                count_and_emit_issue_event(
                    self,
                    &mut tx,
                    &mut summary,
                    mutation,
                    policy_version_id,
                    Some(report_data.report.report_id.clone()),
                    now,
                )
                .await?;
            }
        }

        commit_tx(tx).await?;
        Ok(ComplianceApplyData {
            report: report_data.report.clone(),
            issues: summary,
        })
    }

    /// Apply compliance issues, then execute supported planned compliance work.
    ///
    /// # Errors
    /// Returns partial data when issue application completed but bridge or
    /// workflow execution failed.
    pub async fn execute_compliance_policy(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
    ) -> Result<ComplianceExecuteData, ComplianceExecuteError> {
        Box::pin(self.execute_compliance_policy_with_options(
            policy_version_id,
            input_set_id,
            ComplianceExecutionOptions::default(),
        ))
        .await
    }

    pub async fn execute_compliance_policy_with_options(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        options: ComplianceExecutionOptions,
    ) -> Result<ComplianceExecuteData, ComplianceExecuteError> {
        let registered = self.policy_runtime_registry().await.map_err(no_partial)?;
        let live = self.probe_live_runtimes(registered.clone()).await;
        let (initial_plan, prepared) = self
            .prepare_compliance_execution(policy_version_id, input_set_id, &options)
            .await
            .map_err(no_partial)?;
        let report_data = self
            .compliance_report_for_plan(initial_plan)
            .await
            .map_err(no_partial)?;
        if let Some(slug) = options.safety_policy_slug.clone() {
            self.enforce_safety_policy(
                &slug,
                &report_data.plan,
                policy_version_id,
                input_set_id,
                options.backup_root.is_some(),
            )
            .await
            .map_err(no_partial)?;
        }
        self.reject_dead_endpoint_operations(&report_data.plan, &registered, &live)
            .await
            .map_err(no_partial)?;
        Box::pin(self.execute_compliance_with_report(
            report_data,
            policy_version_id,
            options,
            live,
            prepared,
        ))
        .await
    }

    /// Apply the initial report's findings to durable issues, then drive the
    /// phase-barrier coordinator with the given runtime registry. Issue
    /// application runs once up front (unchanged from Sprints 12–15); the
    /// per-phase workflow execution is the coordinator's.
    #[cfg(test)]
    async fn execute_compliance_with_runtimes(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        options: ComplianceExecutionOptions,
        runtimes: WorkerRuntimeRegistry,
    ) -> Result<ComplianceExecuteData, ComplianceExecuteError> {
        let (initial_plan, prepared) = self
            .prepare_compliance_execution(policy_version_id, input_set_id, &options)
            .await
            .map_err(no_partial)?;
        let report_data = self
            .compliance_report_for_plan(initial_plan)
            .await
            .map_err(no_partial)?;
        self.execute_compliance_with_report(
            report_data,
            policy_version_id,
            options,
            runtimes,
            prepared,
        )
        .await
    }

    async fn prepare_compliance_execution(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        options: &ComplianceExecutionOptions,
    ) -> Result<(voom_plan::ExecutionPlan, PreparedComplianceRun), VoomError> {
        if let Some(prior_job_id) = options.prior_job_id
            && self.jobs().get(prior_job_id).await?.is_none()
        {
            return Err(VoomError::NotFound(format!(
                "resume: prior job {prior_job_id} does not exist"
            )));
        }
        let (plan, inputs) = self
            .prepare_phase_barrier_run_inputs(policy_version_id, input_set_id)
            .await?;
        let Some(prior_job_id) = options.prior_job_id else {
            return Ok((plan, PreparedComplianceRun::Fresh(inputs)));
        };
        let prepared = self
            .prepare_resume_phase_barrier_run_inputs(prior_job_id, inputs)
            .await?;
        let window = self
            .workflow_progress()
            .file_window(prior_job_id)
            .await?
            .ok_or_else(|| {
                VoomError::PolicyExecution(format!(
                    "resume state is incomplete: missing file window for job {prior_job_id}"
                ))
            })?;
        let requested = options.file_window_limit()?;
        if requested != window.max_in_flight_files {
            return Err(VoomError::Conflict(format!(
                "resume file window {requested} does not match prior durable window {}",
                window.max_in_flight_files
            )));
        }
        Ok((plan, PreparedComplianceRun::Resume(prepared)))
    }

    async fn compliance_report_for_plan(
        &self,
        plan: voom_plan::ExecutionPlan,
    ) -> Result<ComplianceReportData, VoomError> {
        let report = voom_plan::generate_compliance_report(&plan)
            .map_err(voom_plan::ComplianceReportError::into_voom_error)?;
        let backups = self.backup_evidence_for_plan(&plan).await?;
        Ok(ComplianceReportData {
            plan,
            report,
            backups,
        })
    }

    async fn execute_compliance_with_report(
        &self,
        report_data: ComplianceReportData,
        policy_version_id: PolicyVersionId,
        options: ComplianceExecutionOptions,
        runtimes: WorkerRuntimeRegistry,
        prepared: PreparedComplianceRun,
    ) -> Result<ComplianceExecuteData, ComplianceExecuteError> {
        let apply_data = self
            .apply_generated_compliance_report(&report_data, policy_version_id)
            .await
            .map_err(no_partial)?;
        let issues = apply_data.issues;
        let result = match prepared {
            PreparedComplianceRun::Fresh(inputs) => {
                Box::pin(self.run_prepared_phase_barrier(inputs, options, runtimes)).await
            }
            PreparedComplianceRun::Resume(inputs) => {
                Box::pin(self.run_prepared_resume_phase_barrier(inputs, options, runtimes)).await
            }
        };
        match result {
            Ok(outcome) => {
                let progress = self
                    .run_progress(outcome.job_id, &outcome.file_phases)
                    .await
                    .map_err(no_partial)?;
                let outputs = self
                    .audio_extract_outputs_for_job(outcome.job_id)
                    .await
                    .map_err(no_partial)?;
                let companions = self
                    .audio_synthesis_companions_for_job(outcome.job_id)
                    .await
                    .map_err(no_partial)?;
                let artifact_verifications = self
                    .artifact_verifications_for_job(outcome.job_id)
                    .await
                    .map_err(no_partial)?;
                Ok(ComplianceExecuteData::from_outcome(
                    issues,
                    &outcome,
                    progress,
                    outputs,
                    companions,
                    artifact_verifications,
                ))
            }
            Err(err) => {
                let partial = if let Some(outcome) = err.partial {
                    let progress = self
                        .run_progress(outcome.job_id, &outcome.file_phases)
                        .await
                        .map_err(no_partial)?;
                    let outputs = self
                        .audio_extract_outputs_for_job(outcome.job_id)
                        .await
                        .map_err(no_partial)?;
                    let companions = self
                        .audio_synthesis_companions_for_job(outcome.job_id)
                        .await
                        .map_err(no_partial)?;
                    let artifact_verifications = self
                        .artifact_verifications_for_job(outcome.job_id)
                        .await
                        .map_err(no_partial)?;
                    Some(ComplianceExecuteData::from_outcome(
                        issues,
                        &outcome,
                        progress,
                        outputs,
                        companions,
                        artifact_verifications,
                    ))
                } else {
                    None
                };
                Err(ComplianceExecuteError {
                    source: err.source,
                    partial,
                })
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn execute_compliance_policy_with_runtime_registry_and_options_for_test(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        runtimes: WorkerRuntimeRegistry,
        options: ComplianceExecutionOptions,
    ) -> Result<ComplianceExecuteData, ComplianceExecuteError> {
        self.execute_compliance_with_runtimes(policy_version_id, input_set_id, options, runtimes)
            .await
    }

    pub(crate) async fn policy_runtime_registry(&self) -> Result<WorkerRuntimeRegistry, VoomError> {
        let mut registry = WorkerRuntimeRegistry::new();
        let operations = [
            TicketOperation::from(OperationKind::Remux),
            TicketOperation::from(OperationKind::TranscodeVideo),
            TicketOperation::from(OperationKind::TranscodeAudio),
            TicketOperation::from(OperationKind::ExtractAudio),
        ];
        for capability in self
            .workers()
            .runtime_capabilities_for_operations(&operations)
            .await?
        {
            let Some((endpoint, secret)) = runtime_metadata(&capability.extra)? else {
                continue;
            };
            registry.register_in_process_runtime(
                capability.worker_id,
                Arc::new(HttpClient::new(endpoint)),
                WorkerCredentials {
                    worker_id: capability.worker_id,
                    worker_epoch: capability.worker_epoch,
                    secret,
                },
            );
        }
        Ok(registry)
    }

    /// [`Self::policy_runtime_registry`] with each worker's recorded endpoint
    /// probed for liveness, dropping any whose authenticated identity does not match
    /// within [`LIVENESS_PROBE_TIMEOUT`]. A stale endpoint left by a
    /// hard-killed `run-local` is excluded here so `execute` fails fast before
    /// dispatch instead of mid-workflow after partial commits.
    ///
    /// # Errors
    /// Propagates database errors from [`Self::policy_runtime_registry`].
    pub(crate) async fn live_policy_runtime_registry(
        &self,
    ) -> Result<WorkerRuntimeRegistry, VoomError> {
        let registered = self.policy_runtime_registry().await?;
        Ok(self.probe_live_runtimes(registered).await)
    }

    /// Drop workers whose endpoint does not authenticate the recorded identity within
    /// [`LIVENESS_PROBE_TIMEOUT`], returning only the authenticated runtimes.
    async fn probe_live_runtimes(
        &self,
        mut registry: WorkerRuntimeRegistry,
    ) -> WorkerRuntimeRegistry {
        let mut dead = Vec::new();
        for (worker_id, runtime) in registry.entries() {
            let probe = tokio::time::timeout(
                LIVENESS_PROBE_TIMEOUT,
                runtime.client.identity(&runtime.credentials),
            )
            .await;
            if !matches!(probe, Ok(Ok(_))) {
                dead.push(worker_id);
            }
        }
        for worker_id in dead {
            registry.remove(worker_id);
        }
        registry
    }

    /// Reject a run whose plan has a planned operation whose only registered
    /// worker(s) failed the liveness probe — the stale-endpoint case that would
    /// otherwise surface as a `missing runtime for worker` crash mid-dispatch.
    /// Operations with no registered worker at all are left to the per-ticket
    /// no-eligible-worker path, preserving partial-coverage dispatch.
    async fn reject_dead_endpoint_operations(
        &self,
        plan: &voom_plan::ExecutionPlan,
        registered: &WorkerRuntimeRegistry,
        live: &WorkerRuntimeRegistry,
    ) -> Result<(), VoomError> {
        let dead_operations = self
            .operations_lost_to_dead_endpoints(registered, live)
            .await?;
        for node in &plan.nodes {
            if node.status != voom_plan::NodeStatus::Planned {
                continue;
            }
            let Some((operation, worker_kind)) = policy_worker_requirement(node.operation_kind)
            else {
                continue;
            };
            if dead_operations.contains(operation) {
                return Err(VoomError::Config(format!(
                    "no live worker for operation '{operation}'; start one with: \
                     voom worker run-local --kind {worker_kind}"
                )));
            }
        }
        Ok(())
    }

    /// Policy operation names (`remux`, `transcode_video`, …) that have a
    /// registered worker but no *live* one: every worker for the operation
    /// failed its endpoint liveness probe.
    async fn operations_lost_to_dead_endpoints(
        &self,
        registered: &WorkerRuntimeRegistry,
        live: &WorkerRuntimeRegistry,
    ) -> Result<HashSet<String>, VoomError> {
        let registered_ids: HashSet<WorkerId> = registered.entries().map(|(id, _)| id).collect();
        let live_ids: HashSet<WorkerId> = live.entries().map(|(id, _)| id).collect();
        if registered_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let operations = [
            TicketOperation::from(OperationKind::Remux),
            TicketOperation::from(OperationKind::TranscodeVideo),
            TicketOperation::from(OperationKind::TranscodeAudio),
            TicketOperation::from(OperationKind::ExtractAudio),
        ];
        let capabilities = self
            .workers()
            .runtime_capabilities_for_operations(&operations)
            .await?;

        let mut registered_operations = HashSet::new();
        let mut live_operations = HashSet::new();
        for capability in capabilities {
            if live_ids.contains(&capability.worker_id) {
                live_operations.insert(capability.operation.into_string());
            } else if registered_ids.contains(&capability.worker_id) {
                registered_operations.insert(capability.operation.into_string());
            }
        }
        Ok(&registered_operations - &live_operations)
    }

    pub(crate) async fn load_current_accepted_policy_and_input(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
    ) -> Result<DurableComplianceInputs, VoomError> {
        let version = self
            .policies()
            .get_version(policy_version_id)
            .await?
            .ok_or_else(|| {
                VoomError::NotFound(format!("policy version {policy_version_id} not found"))
            })?;
        let document = self
            .policies()
            .get_document(version.policy_document_id)
            .await?
            .ok_or_else(|| {
                VoomError::NotFound(format!(
                    "policy document {} not found",
                    version.policy_document_id
                ))
            })?;
        if document.current_accepted_version_id != Some(policy_version_id) {
            return Err(VoomError::PolicyValidationError(format!(
                "policy version {policy_version_id} is not the current accepted version"
            )));
        }
        let input = self
            .policy_inputs()
            .get_input_set(input_set_id)
            .await?
            .ok_or_else(|| {
                VoomError::NotFound(format!("policy input set {input_set_id} not found"))
            })?;
        Ok(DurableComplianceInputs { version, input })
    }

    /// Deserialize a policy version's stored compiled policy, verify its stored
    /// identity, and resolve video-profile references in-memory before the pure
    /// planner runs. Shared by the single-shot report path and the phase-barrier
    /// coordinator so both plan against the same compiled policy.
    pub(crate) async fn compiled_policy_for_version(
        &self,
        version: &voom_store::repo::policy::policies::PolicyVersion,
    ) -> Result<voom_policy::CompiledPolicy, VoomError> {
        let mut policy = super::plans::deserialize_stored_compiled_policy(version)?;
        // Resolve after the stored-identity check so the mutation cannot affect
        // `source_hash`.
        super::plans::resolve_profiles_in_policy(self, &mut policy).await?;
        super::tool_preflight::normalize_policy_tool_requirements(&mut policy)?;
        Ok(policy)
    }

    /// Read a completed phase-barrier run's durable summary by job id.
    ///
    /// Read-only: opens no transaction, submits no tickets, and regenerates no
    /// report. The reports it returns are the ones the run already folded into
    /// the per-phase rows (ADR-0008/0010), so post-run identity equals what
    /// `execute` returned. The per-phase and per-`(file, phase)` rows preserve
    /// the repo's `phase_ordinal` (then `branch_id`) ordering.
    ///
    /// # Errors
    /// Returns `NotFound` for both an unknown job id and a known job that has no
    /// workflow summary yet (still running or not a workflow job), with distinct
    /// messages; propagates database errors from the underlying repo reads.
    pub async fn read_compliance_run_report(
        &self,
        job_id: voom_core::JobId,
    ) -> Result<ComplianceRunReportData, VoomError> {
        let repo = &self.workflow_summaries();
        let Some(summary) = repo.get_summary(job_id).await? else {
            let message = if self.jobs().get(job_id).await?.is_some() {
                format!(
                    "job {} has no completed workflow summary (still running or not a workflow job)",
                    job_id.0
                )
            } else {
                format!("no job with id {}", job_id.0)
            };
            return Err(VoomError::NotFound(message));
        };
        let phases: Vec<PhaseSummaryView> = repo
            .phases_for_job(job_id)
            .await?
            .iter()
            .map(PhaseSummaryView::from)
            .collect();
        let recorded = repo.file_phases_for_job(job_id).await?;
        let progress = self.run_progress(job_id, &recorded).await?;
        let file_phases: Vec<FilePhaseSummaryView> =
            recorded.iter().map(FilePhaseSummaryView::from).collect();
        let audio_extract_outputs = self.audio_extract_outputs_for_job(job_id).await?;
        let audio_synthesis_companions = self.audio_synthesis_companions_for_job(job_id).await?;
        let artifact_verifications = self.artifact_verifications_for_job(job_id).await?;
        let latest_phase_index = latest_phase_index(&phases);
        Ok(ComplianceRunReportData {
            summary: WorkflowSummaryView::from_summary(&summary, progress),
            phases,
            file_phases,
            artifact_verifications,
            audio_extract_outputs,
            audio_synthesis_companions,
            latest_phase_index,
        })
    }

    async fn run_progress(
        &self,
        job_id: JobId,
        recorded: &[FilePhaseSummary],
    ) -> Result<ProgressCountsView, VoomError> {
        let files = self
            .workflow_progress()
            .file_progress_for_job(job_id)
            .await?;
        // A resumed run keeps the outcomes of earlier attempts as history.
        let inherited = self
            .workflow_summaries()
            .file_run_history_for_job(job_id)
            .await?;
        let outcomes = inherited
            .iter()
            .map(|row| (row.branch_id.as_str(), row.phase_ordinal, row.outcome))
            .chain(
                recorded
                    .iter()
                    .map(|row| (row.branch_id.as_str(), row.phase_ordinal, row.outcome)),
            );
        Ok(progress_counts(&files, outcomes))
    }

    async fn artifact_verifications_for_job(
        &self,
        job_id: voom_core::JobId,
    ) -> Result<Vec<ArtifactVerificationView>, VoomError> {
        Ok(self
            .artifacts()
            .verifications_for_workflow_job(job_id)
            .await?
            .into_iter()
            .map(ArtifactVerificationView::from)
            .collect())
    }

    async fn audio_extract_outputs_for_job(
        &self,
        job_id: voom_core::JobId,
    ) -> Result<Vec<ComplianceAudioExtractOutput>, VoomError> {
        let rows = self
            .tickets()
            .succeeded_results_for_job_and_operation(
                job_id,
                TicketOperation::new("synthetic.workflow.operation.extract_audio")?,
            )
            .await?;
        let mut outputs = Vec::new();
        for row in rows {
            outputs.extend(decode_compliance_extract_result(
                row.ticket_id,
                &row.result,
            )?);
        }
        Ok(outputs)
    }

    async fn audio_synthesis_companions_for_job(
        &self,
        job_id: voom_core::JobId,
    ) -> Result<Vec<ComplianceAudioSynthesisCompanion>, VoomError> {
        let rows = self
            .tickets()
            .succeeded_results_for_job_and_operation(
                job_id,
                TicketOperation::new("synthetic.workflow.operation.transcode_audio")?,
            )
            .await?;
        let mut companions = Vec::new();
        for row in rows {
            companions.extend(decode_compliance_synthesis_result(
                row.ticket_id,
                &row.result,
            )?);
        }
        Ok(companions)
    }
}

/// How long an endpoint has to complete a handshake before it is treated as
/// dead. Short enough that a stale endpoint fails the run quickly; long enough
/// that a busy-but-live worker is not falsely dropped.
const LIVENESS_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

fn no_partial(source: VoomError) -> ComplianceExecuteError {
    ComplianceExecuteError {
        source,
        partial: None,
    }
}

/// Map a plan operation to the worker operation name it dispatches as and the
/// `run-local --kind` value that starts a worker for it. Operations with no
/// `run-local`-startable worker (metadata edits, container set, conditionals)
/// return `None`: the coordinator handles them without a separately-launched
/// runtime. `verify_artifact` also returns `None`: the coordinator launches its
/// bundled worker through the ticket's explicit policy-verification adapter,
/// rather than through the generic `run-local` HTTP runtime.
fn policy_worker_requirement(kind: PlanOperationKind) -> Option<(&'static str, &'static str)> {
    match kind {
        PlanOperationKind::Remux => Some(("remux", "mkvtoolnix")),
        PlanOperationKind::TranscodeVideo => Some(("transcode_video", "ffmpeg")),
        PlanOperationKind::TranscodeAudio => Some(("transcode_audio", "ffmpeg")),
        PlanOperationKind::ExtractAudio => Some(("extract_audio", "ffmpeg")),
        PlanOperationKind::SetContainer
        | PlanOperationKind::KeepTracks
        | PlanOperationKind::RemoveTracks
        | PlanOperationKind::ReorderTracks
        | PlanOperationKind::SetDefaults
        | PlanOperationKind::ClearTrackActions
        | PlanOperationKind::ClearTags
        | PlanOperationKind::SetTag
        | PlanOperationKind::DeleteTag
        | PlanOperationKind::VerifyArtifact
        | PlanOperationKind::Conditional
        | PlanOperationKind::Rules => None,
    }
}

/// Extract the direct-dispatch endpoint a worker's capability metadata
/// carries. Agent-supervised workers are envelope-dispatched (ADR 0075) and
/// carry no endpoint: they contribute no runtime and are skipped, not errors.
pub(crate) fn runtime_metadata(
    extra: &serde_json::Value,
) -> Result<Option<(SocketAddr, SecretString)>, VoomError> {
    let endpoint = extra.get("endpoint").and_then(serde_json::Value::as_str);
    let secret = extra.get("secret").and_then(serde_json::Value::as_str);
    let (endpoint, secret) = match (endpoint, secret) {
        (None, None) => return Ok(None),
        (Some(_), None) => {
            return Err(VoomError::Config(
                "worker runtime secret is missing".to_owned(),
            ));
        }
        (None, Some(_)) => {
            return Err(VoomError::Config(
                "worker runtime endpoint is missing".to_owned(),
            ));
        }
        (Some(endpoint), Some(secret)) => (endpoint, secret),
    };
    let endpoint = endpoint
        .parse::<SocketAddr>()
        .map_err(|e| VoomError::Config(format!("worker endpoint {endpoint:?}: {e}")))?;
    Ok(Some((endpoint, SecretString::from(secret.to_owned()))))
}

fn issue_draft(dedupe_key: &str, check: &voom_plan::ComplianceCheck) -> PolicyIssueDraft {
    let status = match check.issue_action_hint {
        voom_plan::IssueActionHint::CreateOrUpdatePlanned => PolicyIssueStatus::Planned,
        voom_plan::IssueActionHint::CreateOrUpdateOpen => PolicyIssueStatus::Open,
        voom_plan::IssueActionHint::None | voom_plan::IssueActionHint::ResolveMatching => {
            PolicyIssueStatus::Open
        }
    };
    PolicyIssueDraft {
        dedupe_key: dedupe_key.to_owned(),
        status,
        title: format!(
            "Policy compliance: {} for {:?}",
            check.compliance_kind, check.target
        ),
        body: format!(
            "Policy requires {}; observed {}; status {}.",
            check.desired_state,
            check
                .observed_state
                .as_ref()
                .map_or_else(|| "unknown".to_owned(), serde_json::Value::to_string),
            check.check_status_string()
        ),
        priority_reason: format!("compliance report {}", check.check_id),
    }
}

fn dedupe_prefix(
    policy_document_id: voom_core::PolicyDocumentId,
    input_set_id: voom_core::PolicyInputSetId,
) -> String {
    format!(
        "policy_noncompliant:v1:policy_document_id={}:input_set_id={}:%",
        policy_document_id.0, input_set_id.0
    )
}

fn dedupe_key(
    policy_document_id: voom_core::PolicyDocumentId,
    input_set_id: voom_core::PolicyInputSetId,
    check: &voom_plan::ComplianceCheck,
) -> Result<String, VoomError> {
    let preimage = json!({
        "target": check.target,
        "compliance_kind": check.compliance_kind,
        "operation_kind": check.operation_kind,
    });
    let canonical = voom_plan::hash::canonical_json(&preimage)
        .map_err(|e| VoomError::ComplianceReport(format!("dedupe key serialization: {e}")))?;
    Ok(format!(
        "policy_noncompliant:v1:policy_document_id={}:input_set_id={}:check={}",
        policy_document_id.0,
        input_set_id.0,
        blake3::hash(canonical.as_bytes()).to_hex()
    ))
}

async fn count_and_emit_issue_event(
    cp: &ControlPlane,
    tx: &mut StoreTx<'_>,
    summary: &mut IssueApplicationSummary,
    mutation: PolicyIssueMutation,
    policy_version_id: PolicyVersionId,
    report_id: Option<String>,
    occurred_at: time::OffsetDateTime,
) -> Result<(), VoomError> {
    let event = match mutation.kind {
        PolicyIssueMutationKind::Created => {
            summary.created_count += 1;
            Event::IssueOpened(issue_payload(&mutation, policy_version_id, report_id))
        }
        PolicyIssueMutationKind::Updated => {
            summary.updated_count += 1;
            Event::IssueUpdated(issue_payload(&mutation, policy_version_id, report_id))
        }
        PolicyIssueMutationKind::Resolved => {
            summary.resolved_count += 1;
            Event::IssueResolved(issue_payload(&mutation, policy_version_id, report_id))
        }
        PolicyIssueMutationKind::Unchanged => {
            summary.skipped_count += 1;
            return Ok(());
        }
    };
    append_event(
        &cp.events(),
        tx,
        SubjectType::System,
        Some(mutation.row.id.0),
        occurred_at,
        event,
    )
    .await
}

fn issue_payload(
    mutation: &PolicyIssueMutation,
    policy_version_id: PolicyVersionId,
    report_id: Option<String>,
) -> IssueLifecyclePayload {
    IssueLifecyclePayload {
        issue_id: mutation.row.id,
        kind: "policy_noncompliant".to_owned(),
        status: mutation.row.status.as_str().to_owned(),
        dedupe_key: Some(mutation.row.dedupe_key.clone()),
        policy_version_id: Some(policy_version_id),
        report_id,
    }
}

trait CheckStatusText {
    fn check_status_string(&self) -> &'static str;
}

impl CheckStatusText for voom_plan::ComplianceCheck {
    fn check_status_string(&self) -> &'static str {
        match self.check_status {
            voom_plan::CheckStatus::Compliant => "compliant",
            voom_plan::CheckStatus::Noncompliant => "planned",
            voom_plan::CheckStatus::Blocked => "open",
        }
    }
}

#[cfg(test)]
#[path = "compliance_test.rs"]
mod tests;
