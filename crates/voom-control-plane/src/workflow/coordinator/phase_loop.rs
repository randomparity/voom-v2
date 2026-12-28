//! The per-file phase pipeline: planning, dispatch, and durable phase rows.

use super::admission::{FileAdmissionGate, close_admission_during_recovery, phase_gate_admission};
use super::decisions::phase_decisions;
use super::dispositions::{Disposition, phase_error_strategy};
use super::finalize::phase_ordinal;
use super::planning::{classify_phase, phase_draft, resolved_phase_policy};
use super::{
    DecidedPhase, FilePipelineFailure, FilePipelineOutcome, PhaseDispatchFailure, PhaseEntry,
    PhaseFile, PhaseLoopInputs, PlannedPhase, file_pipeline_failure,
    should_continue_after_dispatch_failure,
};
use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;

use voom_core::{FileAssetId, JobId, VoomError};
use voom_plan::{PlanningContext, PlanningRequest};
use voom_policy::PolicyInputSetDraft;
use voom_store::repo::execution::policy_decisions::DecisionSubject;
use voom_store::repo::execution::workflow_progress::NewFilePhaseEntry;
use voom_store::repo::execution::workflow_summaries::{FilePhaseOutcome, FilePhaseSummary};

use crate::ControlPlane;

use crate::workflow::execution::executor::{
    WorkflowExecutor, WorkflowExecutorOptions, WorkflowFailureDisposition,
};

pub(super) fn merge_run_summary(
    accumulated: &mut Option<crate::workflow::WorkflowRunSummary>,
    next: Option<crate::workflow::WorkflowRunSummary>,
) {
    let Some(next) = next else {
        return;
    };
    if let Some(summary) = accumulated {
        summary.merge_invocation(next);
    } else {
        *accumulated = Some(next);
    }
}

/// State for the phase-barrier loop. The loop has to coordinate planning,
/// dispatch, durable summaries, and resume handoff; keeping those transitions
/// named here prevents the top-level coordinator from becoming a mixed
/// responsibility control flow block.
pub(super) struct PhaseLoop<'a> {
    control_plane: &'a ControlPlane,
    job_id: JobId,
    policy: voom_policy::CompiledPolicy,
    context: PlanningContext,
    base_draft: PolicyInputSetDraft,
    executor: WorkflowExecutor,
    files: Vec<PhaseFile>,
    output_dir: Option<PathBuf>,
    /// Do steps again that kept the original before.
    retest: bool,
    replace_originals: bool,
    file_phases: Vec<FilePhaseSummary>,
    last_run: Option<crate::workflow::WorkflowRunSummary>,
    continued_error: Option<VoomError>,
    promotable_branches: BTreeSet<String>,
    branch_id: Option<String>,
    asset_id: Option<FileAssetId>,
    promotion_source_root: PathBuf,
    promotion_source_dir: Option<PathBuf>,
    admission_gate: FileAdmissionGate,
}

impl<'a> PhaseLoop<'a> {
    pub(super) fn new(
        control_plane: &'a ControlPlane,
        inputs: PhaseLoopInputs,
        promotion_source_root: PathBuf,
        promotion_source_dir: Option<PathBuf>,
        admission_gate: FileAdmissionGate,
    ) -> Self {
        // The conversion below drops the output dir: only promotion uses it.
        let output_dir = inputs.options.output_dir.clone();
        let retest = inputs.options.retest;
        let replace_originals = inputs.options.replace_originals;
        let asset_id = inputs.files.first().map(|file| file.asset_id);
        let mut base_draft = inputs.base_draft;
        base_draft.media_snapshots.clear();
        let executor = WorkflowExecutor::with_options(
            control_plane.clone(),
            inputs.runtimes,
            WorkflowExecutorOptions::from(inputs.options),
        );
        let promotable_branches = inputs
            .files
            .iter()
            .filter(|file| {
                !file
                    .phase_history
                    .values()
                    .any(|outcome| *outcome == FilePhaseOutcome::Blocked)
            })
            .map(|file| file.branch_id.clone())
            .collect();
        let branch_id = inputs.files.first().map(|file| file.branch_id.clone());
        Self {
            control_plane,
            job_id: inputs.job_id,
            policy: inputs.policy,
            context: inputs.context,
            base_draft,
            executor,
            files: inputs.files,
            output_dir,
            retest,
            replace_originals,
            file_phases: inputs.seed_file_phases,
            last_run: None,
            continued_error: None,
            promotable_branches,
            branch_id,
            asset_id,
            promotion_source_root,
            promotion_source_dir,
            admission_gate,
        }
    }

    pub(super) async fn run_file_pipeline(
        self,
    ) -> Result<FilePipelineOutcome, FilePipelineFailure> {
        self.run_file_pipeline_after_phase_plan(|_| std::future::ready(Ok(())))
            .await
    }

    pub(super) async fn run_file_pipeline_after_phase_plan<F, Fut>(
        mut self,
        mut after_phase_plan: F,
    ) -> Result<FilePipelineOutcome, FilePipelineFailure>
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = Result<(), VoomError>>,
    {
        let phase_order = self.policy.phase_order.clone();
        for (index, phase_name) in phase_order.iter().enumerate() {
            if self.files.is_empty() {
                break;
            }
            let phase_ordinal = phase_ordinal(index)
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            let Some(mut entry) = self.enter_phase(phase_ordinal) else {
                continue;
            };
            if entry.entering.len() != 1 {
                return Err(file_pipeline_failure(
                    VoomError::Internal(format!(
                        "file pipeline phase {phase_ordinal} entered {} files",
                        entry.entering.len()
                    )),
                    self.last_run.as_ref(),
                ));
            }
            let context = self
                .phase_context(&entry.entering)
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            let decided = self
                .plan_phase_for_files(phase_name, &entry.entering, context)
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            self.record_phase_decisions(
                phase_ordinal,
                phase_name,
                &entry.entering,
                &decided.decisions,
            )
            .await
            .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            let mut planned = decided
                .planned
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            self.record_phase_entry(phase_ordinal, phase_name, &entry.entering)
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            after_phase_plan(phase_ordinal)
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            if self.is_scoring(phase_name) {
                self.score_file(&entry.entering, &mut planned.dispositions)
                    .await
                    .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            }
            self.resolve_file_dispatch(phase_ordinal, &entry.entering, &mut planned)
                .await?;
            if matches!(planned.dispositions.as_slice(), [Disposition::Blocked]) {
                self.promotable_branches.clear();
            }
            let (rows, refreshed) = self
                .control_plane
                .finalize_phase(
                    self.job_id,
                    phase_ordinal,
                    &mut entry.entering,
                    &planned.dispositions,
                )
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            if refreshed.len() != 1 || rows.len() != 1 {
                return Err(FilePipelineFailure {
                    source: VoomError::Internal(format!(
                        "branch pipeline phase {phase_ordinal} produced {} rows and {} snapshots",
                        rows.len(),
                        refreshed.len()
                    )),
                    last_run: self.last_run,
                });
            }
            self.file_phases.extend(rows);
            self.recombine_survivors(entry);
        }

        self.finish_file_pipeline().await
    }

    fn is_scoring(&self, phase_name: &str) -> bool {
        let mut phases = self.policy.phases.iter();
        phases.any(|phase| phase.name == phase_name && phase.score_video().is_some())
    }

    /// Waits for the scores of the file. The phase changes no file, whatever they are. A file that this
    /// run has converted is finished, so a scorer that is missing now does not block it: its check says
    /// that it was not scored.
    async fn score_file(
        &self,
        entering: &[PhaseFile],
        dispositions: &mut [Disposition],
    ) -> Result<(), VoomError> {
        let Some(score) = self.policy.score_video() else {
            return Ok(());
        };
        for (file, disposition) in entering.iter().zip(dispositions) {
            let is_new = self
                .file_phases
                .iter()
                .any(|phase| phase.produced_file_version_id == Some(file.version_id));
            let to_score = match disposition {
                Disposition::Planned { .. } => true,
                Disposition::Blocked => is_new,
                Disposition::Skipped => false,
            };
            if to_score {
                let run = self.control_plane;
                run.score_in_run(self.job_id, file.version_id, score)
                    .await?;
                *disposition = Disposition::Skipped;
            }
        }
        Ok(())
    }

    async fn resolve_file_dispatch(
        &mut self,
        phase_ordinal: u32,
        entering: &[PhaseFile],
        planned: &mut PlannedPhase,
    ) -> Result<(), FilePipelineFailure> {
        let Err(mut failure) = self
            .dispatch_phase_work(phase_ordinal, entering, planned)
            .await
        else {
            return Ok(());
        };
        debug_assert!(
            !failure.job_failed || failure.disposition == WorkflowFailureDisposition::Fatal,
            "a durable job failure cannot be isolated"
        );
        if !should_continue_after_dispatch_failure(&failure, planned.error_strategy) {
            let admission_gate = self.admission_gate.clone();
            return close_admission_during_recovery(&admission_gate, async {
                let phase_dispatched = failure.run_summary.is_some();
                if let Some(run) = failure.run_summary.take() {
                    self.record_run(run);
                }
                if phase_dispatched {
                    let [file] = entering else {
                        return Err(file_pipeline_failure(
                            VoomError::Internal(format!(
                                "failed file pipeline phase {phase_ordinal} had {} inputs",
                                entering.len()
                            )),
                            self.last_run.as_ref(),
                        ));
                    };
                    let [disposition] = planned.dispositions.as_slice() else {
                        return Err(file_pipeline_failure(
                            VoomError::Internal(format!(
                                "failed file pipeline phase {phase_ordinal} had {} dispositions",
                                planned.dispositions.len()
                            )),
                            self.last_run.as_ref(),
                        ));
                    };
                    self.control_plane
                        .finalize_failed_file_phase(self.job_id, phase_ordinal, file, disposition)
                        .await
                        .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
                }
                Err(file_pipeline_failure(
                    failure.source,
                    self.last_run.as_ref(),
                ))
            })
            .await;
        }
        planned.dispositions = self
            .control_plane
            .continued_dispositions(self.job_id, phase_ordinal, entering, &planned.dispositions)
            .await
            .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
        if matches!(planned.dispositions.first(), Some(Disposition::Blocked)) {
            self.promotable_branches.clear();
        }
        if let Some(summary) = failure.run_summary {
            self.record_run(summary);
        }
        if self.continued_error.is_none() {
            self.continued_error = Some(failure.source);
        }
        Ok(())
    }

    async fn record_phase_decisions(
        &self,
        phase_ordinal: u32,
        phase_name: &str,
        entering: &[PhaseFile],
        decisions: &[voom_plan::PolicyDecision],
    ) -> Result<(), VoomError> {
        for file in entering {
            let subject = DecisionSubject {
                job_id: self.job_id,
                branch_id: file.branch_id.clone(),
                phase_ordinal,
                phase_name: phase_name.to_owned(),
                policy_version_id: self.context.policy_version_id,
                file_version_id: file.version_id,
                media_snapshot_id: file.snapshot.id,
            };
            self.control_plane
                .record_phase_decisions(&subject, decisions)
                .await?;
        }
        Ok(())
    }

    async fn record_phase_entry(
        &self,
        phase_ordinal: u32,
        phase_name: &str,
        entering: &[PhaseFile],
    ) -> Result<(), VoomError> {
        let [file] = entering else {
            return Err(VoomError::Internal(format!(
                "phase entry {phase_ordinal} has {} files",
                entering.len()
            )));
        };
        let gate_admission = phase_gate_admission(&self.policy, phase_name, entering)?;
        let [gate_admitted] = gate_admission.as_slice() else {
            return Err(VoomError::Internal(format!(
                "phase entry {phase_ordinal} did not produce one gate decision"
            )));
        };
        self.control_plane
            .workflow_progress()
            .upsert_file_phase_entry(
                NewFilePhaseEntry {
                    job_id: self.job_id,
                    phase_ordinal,
                    branch_id: file.branch_id.clone(),
                    media_snapshot_id: file.snapshot.id,
                    gate_admitted: *gate_admitted,
                },
                self.control_plane.clock().now(),
            )
            .await?;
        Ok(())
    }

    async fn finish_file_pipeline(self) -> Result<FilePipelineOutcome, FilePipelineFailure> {
        let branch_id = self.branch_id.clone().ok_or_else(|| {
            file_pipeline_failure(
                VoomError::Internal("file pipeline lost its branch id".to_owned()),
                self.last_run.as_ref(),
            )
        })?;
        self.control_plane
            .workflow_progress()
            .begin_file_terminalization(self.job_id, &branch_id)
            .await
            .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
        if self.promotable_branches.contains(&branch_id) {
            self.control_plane
                .validated_committed_location_ids_for_rows(&self.file_phases)
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            let location_ids = self
                .control_plane
                .promotion_location_ids_for_branches(
                    &self.file_phases,
                    std::slice::from_ref(&branch_id),
                )
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            self.control_plane
                .promote_terminal_artifacts(
                    self.output_dir.as_deref(),
                    &location_ids,
                    &self.promotion_source_root,
                    self.promotion_source_dir.as_deref(),
                )
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
            self.control_plane
                .reclaim_superseded_intermediates(self.output_dir.as_deref(), &self.file_phases)
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
        }
        self.control_plane
            .workflow_progress()
            .mark_file_terminal(self.job_id, &branch_id, self.control_plane.clock().now())
            .await
            .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?;
        let made = self
            .file_phases
            .iter()
            .filter_map(|phase| phase.produced_file_version_id)
            .collect::<Vec<_>>();
        // The file is finished: whatever becomes of its original does not fail the run (ADR 0185).
        let replacement = match self.asset_id {
            Some(asset) if self.replace_originals && self.is_complete(&branch_id) => self
                .control_plane
                .replace_original_in_run(self.job_id, asset, &made)
                .await
                .map_err(|source| file_pipeline_failure(source, self.last_run.as_ref()))?,
            _ => None,
        };
        Ok(FilePipelineOutcome {
            last_run: self.last_run,
            continued_error: self.continued_error,
            replacement,
        })
    }

    /// Whether no phase of the file was blocked or failed.
    fn is_complete(&self, branch_id: &str) -> bool {
        self.promotable_branches.contains(branch_id) && self.continued_error.is_none()
    }

    fn enter_phase(&mut self, phase_ordinal: u32) -> Option<PhaseEntry> {
        // Files below their resume ordinal pass through untouched and rejoin
        // once the loop reaches their own phase.
        let (entering, passthrough): (Vec<PhaseFile>, Vec<PhaseFile>) =
            std::mem::take(&mut self.files)
                .into_iter()
                .partition(|file| file.resume_ordinal <= phase_ordinal);
        if entering.is_empty() {
            self.files = passthrough;
            None
        } else {
            Some(PhaseEntry {
                entering,
                passthrough,
            })
        }
    }

    async fn phase_context(&self, entering: &[PhaseFile]) -> Result<PlanningContext, VoomError> {
        let mut context = self.context.clone();
        let versions = entering
            .iter()
            .map(|file| file.version_id)
            .collect::<Vec<_>>();
        context.nvenc = self
            .control_plane
            .proven_nvenc_for_planning(&self.policy, &versions)
            .await?;
        context.scoring = self
            .control_plane
            .video_scoring_for_planning(&self.policy, &versions)
            .await?;
        context.kept_originals = if self.retest {
            Vec::new()
        } else {
            self.control_plane
                .kept_originals_for_planning(&versions, None)
                .await?
        };
        Ok(context)
    }

    fn plan_phase_for_files(
        &self,
        phase_name: &str,
        entering: &[PhaseFile],
        context: PlanningContext,
    ) -> Result<DecidedPhase, VoomError> {
        let gate_admission = phase_gate_admission(&self.policy, phase_name, entering)?;
        let admitted = entering
            .iter()
            .zip(&gate_admission)
            .filter(|(_, admitted)| **admitted)
            .map(|(file, _)| file.clone())
            .collect::<Vec<_>>();
        let suppress_operations = admitted.is_empty();
        let planning_files = if suppress_operations {
            entering
        } else {
            admitted.as_slice()
        };
        let draft = phase_draft(&self.base_draft, planning_files);
        let policy = resolved_phase_policy(&self.policy, phase_name, suppress_operations)?;
        let (plan, planned_decisions) = voom_plan::plan_phase_with_decisions(
            PlanningRequest {
                policy,
                input: draft,
                context,
            },
            phase_name,
        )
        .map_err(voom_plan::PlanGenerationError::into_voom_error)?;
        let report = voom_plan::generate_compliance_report(&plan)
            .map_err(voom_plan::ComplianceReportError::into_voom_error)?;
        let error_strategy = phase_error_strategy(&self.policy, phase_name)?;
        let decisions = phase_decisions(
            &self.policy,
            phase_name,
            entering,
            &gate_admission,
            planned_decisions,
        )?;
        let planned = classify_phase(entering, &plan).map(|dispositions| PlannedPhase {
            plan,
            report,
            dispositions,
            error_strategy,
        });
        Ok(DecidedPhase { decisions, planned })
    }

    async fn dispatch_phase_work(
        &mut self,
        phase_ordinal: u32,
        entering: &[PhaseFile],
        planned: &PlannedPhase,
    ) -> Result<(), PhaseDispatchFailure> {
        let run = self
            .control_plane
            .dispatch_phase(
                &self.executor,
                self.job_id,
                phase_ordinal,
                entering,
                planned,
            )
            .await?;
        if let Some(run) = run {
            self.record_run(run);
        }
        Ok(())
    }

    fn record_run(&mut self, run: crate::workflow::WorkflowRunSummary) {
        if let Some(summary) = &mut self.last_run {
            summary.merge_invocation(run);
        } else {
            self.last_run = Some(run);
        }
    }

    fn recombine_survivors(&mut self, entry: PhaseEntry) {
        self.files = entry.entering;
        self.files.extend(entry.passthrough);
    }
}

#[cfg(test)]
#[path = "phase_loop_test.rs"]
mod tests;
