//! Sliding file window: admission refill, pipeline join, and phase summaries.

use super::admission::{FileAdmissionGate, run_guarded_file_pipeline};
use super::dispositions::phase_dispatch_scope;
use super::phase_loop::{PhaseLoop, merge_run_summary};
use super::planning::{job_grain_summary, phase_outcome, regenerate_phase_report};
use super::{
    CoordinatorError, CoordinatorOutcome, FilePhaseObservation, FilePipelineFailure,
    FilePipelineOutcome, PhaseDispatchFailure, PhaseFile, PhaseLoopInputs, PlannedPhase,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;
use tokio::task::JoinSet;

use voom_core::{JobId, StorageRootId, VoomError};
use voom_store::repo::execution::jobs::JobState;
use voom_store::repo::execution::workflow_summaries::{
    FilePhaseOutcome, FilePhaseSummary, NewPhaseSummary, PhaseSummary,
};

use crate::ControlPlane;
use crate::cases::media::original_moves::MovedOriginal;

use crate::workflow::execution::executor::{
    RunFailureMode, WorkflowExecutor, WorkflowFailureDisposition, keep_first_failure,
};
use crate::workflow::plan::policy_bridge::{WorkflowExecutionShape, workflow_plan_from_compliance};

struct FileWindowRefill<'a> {
    pending: &'a mut BTreeMap<String, PhaseFile>,
    seeds_by_branch: &'a mut BTreeMap<String, Vec<FilePhaseSummary>>,
    active: &'a mut JoinSet<Result<FilePipelineOutcome, FilePipelineFailure>>,
    promotion_source_root: &'a Path,
    admission_gate: &'a FileAdmissionGate,
    storage_roots: &'a [StorageRootId],
}

fn first_failure(errors: [Option<VoomError>; 3]) -> Option<VoomError> {
    let mut failure = None;
    for source in errors.into_iter().flatten() {
        keep_first_failure(&mut failure, source);
    }
    failure
}

fn prepare_file_window_queues(
    inputs: &mut PhaseLoopInputs,
) -> (
    BTreeMap<String, PhaseFile>,
    BTreeMap<String, Vec<FilePhaseSummary>>,
) {
    let pending = inputs
        .files
        .iter()
        .cloned()
        .map(|file| (file.branch_id.clone(), file))
        .collect();
    let mut seeds_by_branch = BTreeMap::<String, Vec<FilePhaseSummary>>::new();
    for row in std::mem::take(&mut inputs.seed_file_phases) {
        seeds_by_branch
            .entry(row.branch_id.clone())
            .or_default()
            .push(row);
    }
    (pending, seeds_by_branch)
}

impl ControlPlane {
    pub(super) async fn run_sliding_file_window(
        &self,
        mut inputs: PhaseLoopInputs,
        left_out: Option<VoomError>,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let started = Instant::now();
        let promotion_source_root = self.promotion_source_root(&inputs.base_draft).await?;
        inputs.base_draft.media_snapshots.clear();
        let storage_roots = self.storage_roots_of_run(&inputs).await?;
        let mut replacements = Vec::new();
        let max_in_flight_files = inputs.options.file_window_limit()? as usize;
        let (mut pending, mut seeds_by_branch) = prepare_file_window_queues(&mut inputs);
        let mut active = JoinSet::new();
        let admission_gate = FileAdmissionGate::new();
        let mut last_run = None;
        let mut continued_error = None;
        let mut supervisor_error = None;
        let mut pipeline_error = None;
        loop {
            if supervisor_error.is_none() && pipeline_error.is_none() {
                match self.file_window_job_error(inputs.job_id).await {
                    Ok(error) => supervisor_error = error,
                    Err(source) => supervisor_error = Some(source),
                }
            }
            if supervisor_error.is_none()
                && pipeline_error.is_none()
                && let Err(source) = self
                    .fill_file_window(
                        &inputs,
                        max_in_flight_files,
                        FileWindowRefill {
                            pending: &mut pending,
                            seeds_by_branch: &mut seeds_by_branch,
                            active: &mut active,
                            promotion_source_root: &promotion_source_root,
                            admission_gate: &admission_gate,
                            storage_roots: &storage_roots,
                        },
                    )
                    .await
            {
                supervisor_error = Some(source);
            }
            let Some(joined) = active.join_next().await else {
                break;
            };
            match joined {
                Ok(Ok(outcome)) => {
                    merge_run_summary(&mut last_run, outcome.last_run);
                    replacements.extend(outcome.replacement);
                    if let Some(source) = outcome.continued_error {
                        keep_first_failure(&mut continued_error, source);
                    }
                }
                Ok(Err(failure)) => {
                    merge_run_summary(&mut last_run, failure.last_run);
                    keep_first_failure(&mut pipeline_error, failure.source);
                }
                Err(error) => {
                    let source =
                        VoomError::Internal(format!("file pipeline task failed to join: {error}"));
                    keep_first_failure(&mut pipeline_error, source);
                }
            }
        }
        if !pending.is_empty() && supervisor_error.is_none() && pipeline_error.is_none() {
            return Err(VoomError::Conflict(format!(
                "{} file pipelines remain pending after the sliding window drained",
                pending.len()
            ))
            .into());
        }
        let mut job_run = last_run.unwrap_or_else(|| {
            crate::workflow::WorkflowRunSummary::empty(inputs.job_id, started.elapsed())
        });
        job_run
            .refresh_counts(
                &self.tickets(),
                &self.leases(),
                inputs.job_id,
                started.elapsed(),
            )
            .await?;
        self.finish_sliding_run(
            &inputs,
            job_run,
            replacements,
            [
                pipeline_error,
                supervisor_error,
                continued_error.or(left_out),
            ],
        )
        .await
    }

    async fn finish_sliding_run(
        &self,
        inputs: &PhaseLoopInputs,
        job_run: crate::workflow::WorkflowRunSummary,
        replacements: Vec<MovedOriginal>,
        errors: [Option<VoomError>; 3],
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let (phases, file_phases) = self.persist_sliding_phase_summaries(inputs).await?;
        if let Some(source) = first_failure(errors) {
            return self
                .finish_sliding_failure(
                    inputs.job_id,
                    Some(&job_run),
                    phases,
                    file_phases,
                    replacements,
                    source,
                )
                .await;
        }
        self.finalize_succeeded_run(
            inputs.job_id,
            Some(&job_run),
            phases,
            file_phases,
            replacements,
        )
        .await
        .map_err(CoordinatorError::from)
    }

    pub(super) async fn file_window_job_error(
        &self,
        job_id: JobId,
    ) -> Result<Option<VoomError>, VoomError> {
        let job = self
            .jobs()
            .get(job_id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("sliding-window job {job_id}")))?;
        Ok(match job.state {
            JobState::Open => None,
            JobState::Cancelled => Some(VoomError::UserCancellation(format!(
                "sliding-window job {job_id} was cancelled"
            ))),
            JobState::Failed => Some(VoomError::PolicyExecution(format!(
                "sliding-window job {job_id} failed while pipelines were active"
            ))),
            JobState::Succeeded => Some(VoomError::Conflict(format!(
                "sliding-window job {job_id} succeeded before its pipelines drained"
            ))),
        })
    }

    async fn fill_file_window(
        &self,
        inputs: &PhaseLoopInputs,
        max_in_flight_files: usize,
        refill: FileWindowRefill<'_>,
    ) -> Result<(), VoomError> {
        if refill.pending.is_empty() || refill.active.len() >= max_in_flight_files {
            return Ok(());
        }
        let has_space = self.has_space_for_more_files(
            inputs.job_id,
            refill.storage_roots,
            !refill.active.is_empty(),
            refill.pending.len(),
        );
        if !has_space.await? {
            return Ok(());
        }
        while refill.active.len() < max_in_flight_files {
            let Some(progress) = refill
                .admission_gate
                .admit_next_file(self, inputs.job_id)
                .await?
            else {
                break;
            };
            let file = refill.pending.remove(&progress.branch_id).ok_or_else(|| {
                VoomError::Conflict(format!(
                    "admitted branch {} has no prepared pipeline input",
                    progress.branch_id
                ))
            })?;
            let promotion_source_dir = self
                .asset_source_path(file.asset_id)
                .await?
                .and_then(|path| path.parent().map(Path::to_path_buf));
            let control_plane = self.clone();
            let promotion_source_root = refill.promotion_source_root.to_path_buf();
            let pipeline_admission_gate = refill.admission_gate.clone();
            let file_inputs = PhaseLoopInputs {
                job_id: inputs.job_id,
                policy: inputs.policy.clone(),
                context: inputs.context.clone(),
                base_draft: inputs.base_draft.clone(),
                files: vec![file],
                seed_file_phases: refill
                    .seeds_by_branch
                    .remove(&progress.branch_id)
                    .unwrap_or_default(),
                options: inputs.options.clone(),
                runtimes: inputs.runtimes.clone(),
            };
            refill.active.spawn(async move {
                run_guarded_file_pipeline(
                    pipeline_admission_gate.clone(),
                    Box::pin(async {
                        PhaseLoop::new(
                            &control_plane,
                            file_inputs,
                            promotion_source_root,
                            promotion_source_dir,
                            pipeline_admission_gate,
                        )
                        .run_file_pipeline()
                        .await
                    }),
                )
                .await
            });
        }
        Ok(())
    }

    pub(super) async fn persist_sliding_phase_summaries(
        &self,
        inputs: &PhaseLoopInputs,
    ) -> Result<(Vec<PhaseSummary>, Vec<FilePhaseSummary>), VoomError> {
        let file_phases = self
            .workflow_summaries()
            .file_phases_for_job(inputs.job_id)
            .await?;
        let observations = self
            .durable_phase_observations(inputs, &file_phases)
            .await?;
        let mut by_phase = BTreeMap::<u32, Vec<FilePhaseObservation>>::new();
        for observation in observations {
            by_phase
                .entry(observation.phase_ordinal)
                .or_default()
                .push(observation);
        }
        let mut outcomes_by_branch = BTreeMap::<(u32, String), FilePhaseOutcome>::new();
        for row in &file_phases {
            outcomes_by_branch.insert((row.phase_ordinal, row.branch_id.clone()), row.outcome);
        }
        let mut phases = Vec::with_capacity(by_phase.len());
        for (phase_ordinal, mut phase_observations) in by_phase {
            phase_observations.sort_by_key(|observation| observation.input_ordinal);
            let phase_name = phase_observations
                .first()
                .ok_or_else(|| {
                    VoomError::Internal(format!(
                        "phase {phase_ordinal} has no durable observations"
                    ))
                })?
                .phase_name
                .clone();
            let refreshed = phase_observations
                .iter()
                .map(|observation| (observation.input_ordinal, observation.snapshot.clone()))
                .collect::<Vec<_>>();
            let gate_admission = phase_observations
                .iter()
                .map(|observation| observation.gate_admitted)
                .collect::<Vec<_>>();
            let versions = refreshed
                .iter()
                .map(|(_, snapshot)| snapshot.file_version_id)
                .collect::<Vec<_>>();
            let mut context = inputs.context.clone();
            // With `--retest` the report must not show what only an earlier run kept.
            let only_job = inputs.options.retest.then_some(inputs.job_id);
            context.kept_originals = self
                .kept_originals_for_planning(&versions, only_job)
                .await?;
            context.nvenc = self
                .proven_nvenc_for_planning(&inputs.policy, &versions)
                .await?;
            context.scoring = self
                .video_scoring_for_planning(&inputs.policy, &versions)
                .await?;
            let report = regenerate_phase_report(
                &inputs.policy,
                &context,
                &inputs.base_draft,
                &phase_name,
                &refreshed,
                &gate_admission,
            )?;
            let outcomes = phase_observations
                .iter()
                .map(|observation| {
                    outcomes_by_branch
                        .get(&(phase_ordinal, observation.branch_id.clone()))
                        .copied()
                        .unwrap_or(FilePhaseOutcome::Blocked)
                })
                .collect::<Vec<_>>();
            phases.push(
                self.workflow_summaries()
                    .upsert_phase_summary(
                        NewPhaseSummary {
                            job_id: inputs.job_id,
                            phase_ordinal,
                            phase_name,
                            report: Some(report),
                            outcome: phase_outcome(&outcomes),
                        },
                        self.clock().now(),
                    )
                    .await?,
            );
        }
        Ok((phases, file_phases))
    }

    async fn durable_phase_observations(
        &self,
        inputs: &PhaseLoopInputs,
        file_phases: &[FilePhaseSummary],
    ) -> Result<Vec<FilePhaseObservation>, VoomError> {
        let progress = self
            .workflow_progress()
            .file_progress_for_job(inputs.job_id)
            .await?
            .into_iter()
            .map(|row| (row.branch_id, row.input_ordinal))
            .collect::<BTreeMap<_, _>>();
        let entries = self
            .workflow_progress()
            .file_phase_entries_for_job(inputs.job_id)
            .await?;
        let completed_snapshots = file_phases
            .iter()
            .filter_map(|row| {
                row.reprobe_snapshot_id
                    .map(|snapshot_id| ((row.branch_id.as_str(), row.phase_ordinal), snapshot_id))
            })
            .collect::<BTreeMap<_, _>>();
        let mut observations = Vec::with_capacity(entries.len());
        for entry in entries {
            let input_ordinal = progress.get(&entry.branch_id).ok_or_else(|| {
                VoomError::NotFound(format!(
                    "workflow file progress {}/{}",
                    inputs.job_id, entry.branch_id
                ))
            })?;
            let phase_name = inputs
                .policy
                .phase_order
                .get(usize::try_from(entry.phase_ordinal).map_err(|error| {
                    VoomError::Internal(format!("phase ordinal conversion failed: {error}"))
                })?)
                .ok_or_else(|| {
                    VoomError::Conflict(format!(
                        "durable branch {} has out-of-range phase {}",
                        entry.branch_id, entry.phase_ordinal
                    ))
                })?
                .clone();
            let snapshot_id = completed_snapshots
                .get(&(entry.branch_id.as_str(), entry.phase_ordinal))
                .copied()
                .unwrap_or(entry.media_snapshot_id);
            let snapshot = self
                .identity()
                .get_media_snapshot(snapshot_id)
                .await?
                .ok_or_else(|| {
                    VoomError::NotFound(format!(
                        "media snapshot {snapshot_id} for durable phase entry"
                    ))
                })?;
            observations.push(FilePhaseObservation {
                phase_ordinal: entry.phase_ordinal,
                phase_name,
                branch_id: entry.branch_id,
                input_ordinal: *input_ordinal,
                snapshot,
                gate_admitted: entry.gate_admitted,
            });
        }
        Ok(observations)
    }

    pub(super) async fn finish_sliding_failure(
        &self,
        job_id: JobId,
        last_run: Option<&crate::workflow::WorkflowRunSummary>,
        phases: Vec<PhaseSummary>,
        file_phases: Vec<FilePhaseSummary>,
        replacements: Vec<MovedOriginal>,
        source: VoomError,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let now = self.clock().now();
        let summary = self
            .workflow_summaries()
            .insert_summary(job_grain_summary(job_id, last_run), now)
            .await?;
        Err(CoordinatorError {
            source,
            partial: Some(CoordinatorOutcome {
                job_id,
                summary,
                phases,
                file_phases,
                replacements,
            }),
        })
    }

    /// Bridge the phase's planned nodes to a workflow and run them in the owned
    /// job, fanning out across the active files. Returns `None` when the phase
    /// has no planned work (every file blocked, skipped, or compliant).
    pub(super) async fn dispatch_phase(
        &self,
        executor: &WorkflowExecutor,
        job_id: JobId,
        phase_ordinal: u32,
        entering: &[PhaseFile],
        planned_phase: &PlannedPhase,
    ) -> Result<Option<crate::workflow::WorkflowRunSummary>, PhaseDispatchFailure> {
        let scope =
            phase_dispatch_scope(entering, &planned_phase.dispositions).map_err(|source| {
                PhaseDispatchFailure {
                    source,
                    run_summary: None,
                    job_failed: false,
                    disposition: WorkflowFailureDisposition::Fatal,
                }
            })?;
        let Some(scope) = scope else {
            return Ok(None);
        };
        let shape = WorkflowExecutionShape::new(scope.planned_count, scope.planned_count).map_err(
            |source| PhaseDispatchFailure {
                source,
                run_summary: None,
                job_failed: false,
                disposition: WorkflowFailureDisposition::Fatal,
            },
        )?;
        let bridge =
            workflow_plan_from_compliance(&planned_phase.plan, &planned_phase.report, shape)
                .map_err(|source| PhaseDispatchFailure {
                    source,
                    run_summary: None,
                    job_failed: false,
                    disposition: WorkflowFailureDisposition::Fatal,
                })?;
        let Some(workflow) = bridge.workflow else {
            return Ok(None);
        };
        // On a ticket failure the executor drains every in-flight dispatch to a
        // terminal state (so any inline commit has landed) and fails the job;
        // carry its run summary so the partial outcome reports the job-cumulative
        // counts including the failure.
        let invocation_id = match entering {
            [file] => format!("file-{}-phase-{phase_ordinal}", file.ordinal),
            _ => format!("phase-{phase_ordinal}"),
        };
        let run = Box::pin(executor.submit_and_run_guarded_invocation_in_job(
            job_id,
            &invocation_id,
            workflow,
            match (entering, planned_phase.error_strategy) {
                ([_], _) | (_, voom_policy::ErrorStrategy::Continue) => {
                    RunFailureMode::ContinueIndependent
                }
                (_, voom_policy::ErrorStrategy::Abort | voom_policy::ErrorStrategy::Skip) => {
                    RunFailureMode::AbortJob
                }
            },
            scope.lineage_guard,
        ))
        .await
        .map_err(|err| {
            let run_summary = err.dispatch_started.then_some(err.summary);
            PhaseDispatchFailure {
                source: err.source,
                run_summary,
                job_failed: err.job_failed,
                disposition: err.disposition,
            }
        })?;
        Ok(Some(run))
    }
}

#[cfg(test)]
#[path = "window_test.rs"]
mod tests;
