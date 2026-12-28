//! Phase-barrier entry points and owning-job lifecycle.

use super::planning::{initial_phase_files, reject_unpublished_on_error};
use super::resume::{PreparedResumeSeed, ResumePreparation, ResumedJob};
use super::{
    CoordinatorError, CoordinatorOutcome, PhaseBarrierRunInputs, PhaseFile, PhaseLoopInputs,
    PreparedResumeRunInputs, coordinator_cleanup_error, run_starts_for_files,
};

use time::OffsetDateTime;
use voom_core::{FileAssetId, FileVersionId, JobId, PolicyInputSetId, PolicyVersionId, VoomError};
use voom_plan::{ExecutionPlan, PlanningContext};
use voom_store::StoreTx;
use voom_store::repo::execution::jobs::{JobState, NewJob};
use voom_store::repo::execution::workflow_progress::NewFileProgress;
use voom_store::repo::execution::workflow_summaries::{
    FilePhaseSummary, NewFileRunHistory, NewFileRunStart,
};

use crate::ControlPlane;
use crate::cases::commit_tx;
use crate::cases::policy::compliance::ComplianceExecutionOptions;
use crate::cases::policy::plans::plan_compiled_policy_with_input;
use crate::cases::policy::tool_preflight::PolicyToolTarget;
use crate::operation_source::has_no_live_location;

use crate::workflow::execution::WorkerRuntimeRegistry;
use crate::workflow::execution::executor::WORKFLOW_JOB_KIND;
use voom_store::tx::begin_write_first;

impl ControlPlane {
    /// Drive the existing workflow executor one phase at a time across every
    /// file in a policy input set, phases acting as barriers across files
    /// (issue #162, Sprint 16 §3/§6). The coordinator owns one job for the whole
    /// run (ADR-0007) and persists a durable per-phase / per-`(file, phase)`
    /// summary.
    ///
    /// # Errors
    /// Returns [`CoordinatorError`] when durable inputs are missing, the policy
    /// fails to compile, or a phase's tickets fail. Any error after the job
    /// opens finalizes the job as `failed`.
    pub async fn run_phase_barrier(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        options: ComplianceExecutionOptions,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let runtimes = self.policy_runtime_registry().await?;
        Box::pin(self.run_phase_barrier_with_runtimes(
            policy_version_id,
            input_set_id,
            options,
            runtimes,
        ))
        .await
    }

    /// [`Self::run_phase_barrier`] with an injected worker-runtime registry, so
    /// tests can drive the loop against in-process fakes without discovering
    /// workers.
    ///
    /// # Errors
    /// See [`Self::run_phase_barrier`].
    pub(crate) async fn run_phase_barrier_with_runtimes(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        options: ComplianceExecutionOptions,
        runtimes: WorkerRuntimeRegistry,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let (_, inputs) = self
            .prepare_phase_barrier_run_inputs(policy_version_id, input_set_id, options.retest)
            .await?;
        Box::pin(self.run_prepared_phase_barrier(inputs, options, runtimes)).await
    }

    pub(crate) async fn run_prepared_phase_barrier(
        &self,
        inputs: PhaseBarrierRunInputs,
        options: ComplianceExecutionOptions,
        runtimes: WorkerRuntimeRegistry,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let max_in_flight_files = options.file_window_limit()?;
        let starts = run_starts_for_files(&inputs.files);
        let (job, _) = self
            .open_sliding_file_job(
                &starts,
                Vec::new(),
                Vec::new(),
                &inputs.files,
                max_in_flight_files,
            )
            .await?;
        let result = self
            .run_phase_barrier_in_job(job.id, inputs, options, runtimes)
            .await;
        self.finish_phase_barrier_job(job.id, result).await
    }

    /// Resume a crashed or failed phase-barrier run (issue #165, spec §3/§8).
    /// Opens a **new** job and reconciles each file against `prior_job_id`'s
    /// per-`(file, phase)` rows (ADR-0009). Pass the **most-recently-failed**
    /// run's job id (the latest [`CoordinatorError::partial`] outcome's
    /// `job_id`).
    ///
    /// # Errors
    /// Returns [`CoordinatorError`] when `prior_job_id` does not exist, durable
    /// inputs are missing, the policy declares an unsupported `on_error`, or a
    /// phase's tickets fail.
    pub async fn resume_phase_barrier(
        &self,
        prior_job_id: JobId,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        options: ComplianceExecutionOptions,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let runtimes = self.policy_runtime_registry().await?;
        Box::pin(self.resume_phase_barrier_with_runtimes(
            prior_job_id,
            policy_version_id,
            input_set_id,
            options,
            runtimes,
        ))
        .await
    }

    /// [`Self::resume_phase_barrier`] with an injected worker-runtime registry, so
    /// tests can drive resume against in-process fakes.
    ///
    /// # Errors
    /// See [`Self::resume_phase_barrier`].
    pub(crate) async fn resume_phase_barrier_with_runtimes(
        &self,
        prior_job_id: JobId,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        options: ComplianceExecutionOptions,
        runtimes: WorkerRuntimeRegistry,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        if self.jobs().get(prior_job_id).await?.is_none() {
            return Err(VoomError::NotFound(format!(
                "resume: prior job {prior_job_id} does not exist"
            ))
            .into());
        }
        let (_, inputs) = self
            .prepare_phase_barrier_run_inputs(policy_version_id, input_set_id, options.retest)
            .await?;
        let prepared = self
            .prepare_resume_phase_barrier_run_inputs(prior_job_id, inputs)
            .await?;
        Box::pin(self.run_prepared_resume_phase_barrier(prepared, options, runtimes)).await
    }

    pub(crate) async fn prepare_resume_phase_barrier_run_inputs(
        &self,
        prior_job_id: JobId,
        inputs: PhaseBarrierRunInputs,
    ) -> Result<PreparedResumeRunInputs, VoomError> {
        let phase_count = u32::try_from(inputs.policy.phase_order.len())
            .map_err(|e| VoomError::Internal(format!("phase count overflow: {e}")))?;
        let preparation = self
            .prepare_resume(prior_job_id, inputs.files, phase_count)
            .await?;
        Ok(PreparedResumeRunInputs {
            policy: inputs.policy,
            context: inputs.context,
            base_draft: inputs.base_draft,
            preparation,
        })
    }

    pub(crate) async fn run_prepared_resume_phase_barrier(
        &self,
        inputs: PreparedResumeRunInputs,
        options: ComplianceExecutionOptions,
        runtimes: WorkerRuntimeRegistry,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let max_in_flight_files = options.file_window_limit()?;
        let PreparedResumeRunInputs {
            policy,
            context,
            base_draft,
            preparation:
                ResumePreparation {
                    prior_job_id,
                    files,
                    finished,
                    run_starts,
                    history,
                    seeds,
                    terminal_progress,
                    left_out,
                    max_in_flight_files: prior_max_in_flight_files,
                },
        } = inputs;
        if max_in_flight_files != prior_max_in_flight_files {
            return Err(VoomError::Conflict(format!(
                "resume file window {max_in_flight_files} does not match prior durable window \
                 {prior_max_in_flight_files}"
            ))
            .into());
        }
        let resumed = ResumedJob {
            prior_job_id,
            terminal_progress,
        };
        let (job, seed_file_phases) = self
            .open_resumed_file_job(
                &run_starts,
                history,
                seeds,
                &files,
                Some(resumed),
                max_in_flight_files,
            )
            .await?;
        let finished = if options.replace_originals {
            finished
        } else {
            Vec::new()
        };
        let inputs = PhaseLoopInputs {
            job_id: job.id,
            policy,
            context,
            base_draft,
            files,
            seed_file_phases,
            options,
            runtimes,
        };
        let result = self
            .replace_originals_and_drive_phase_loop(inputs, finished, left_out)
            .await;
        self.finish_phase_barrier_job(job.id, result).await
    }

    /// First replaces the originals of the files that an earlier run `finished`. They need no phase
    /// and take no place in the file window.
    async fn replace_originals_and_drive_phase_loop(
        &self,
        inputs: PhaseLoopInputs,
        finished: Vec<(FileAssetId, Vec<FileVersionId>)>,
        left_out: Option<VoomError>,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let mut replacements = Vec::new();
        let replaced = async {
            for (asset, made) in finished {
                let moved = self.replace_original_in_run(inputs.job_id, asset, &made);
                replacements.extend(moved.await?);
                if let Some(ended) = self.file_window_job_error(inputs.job_id).await? {
                    return Err(ended);
                }
            }
            Ok(())
        }
        .await;
        let mut result = match replaced {
            Ok(()) => self.drive_phase_loop(inputs, left_out).await,
            Err(source) => {
                let seeds = inputs.seed_file_phases;
                self.finish_sliding_failure(inputs.job_id, None, vec![], seeds, vec![], source)
                    .await
            }
        };
        let outcome = match &mut result {
            Ok(outcome) => Some(outcome),
            Err(error) => error.partial.as_mut(),
        };
        if let Some(outcome) = outcome {
            outcome.replacements.splice(0..0, replacements);
        }
        result
    }

    /// Prepare all shared phase-barrier inputs that are independent of the new
    /// job. Both fresh and resume runs use the same policy/input identity,
    /// projected planning context, base draft, and active branch-id set.
    pub(crate) async fn prepare_phase_barrier_run_inputs(
        &self,
        policy_version_id: PolicyVersionId,
        input_set_id: PolicyInputSetId,
        retest: bool,
    ) -> Result<(ExecutionPlan, PhaseBarrierRunInputs), VoomError> {
        let inputs = self
            .load_current_accepted_policy_and_input(policy_version_id, input_set_id)
            .await?;
        let mut policy = self.compiled_policy_for_version(&inputs.version).await?;
        reject_unpublished_on_error(&policy)?;
        let stored = self
            .resolve_stored_planning_input(&policy, inputs.input)
            .await?;
        let stated_tools =
            crate::cases::policy::tool_preflight::normalize_policy_tool_requirements(&mut policy)?;
        let mut context = PlanningContext {
            policy_document_id: Some(inputs.version.policy_document_id),
            policy_version_id: Some(policy_version_id),
            policy_input_set_id: Some(input_set_id),
            ..PlanningContext::default()
        };
        if !retest {
            context.kept_originals = self.kept_originals_of_input(&stored).await?;
        }
        context.nvenc = self
            .proven_nvenc_for_planning(&policy, &stored.active_versions())
            .await?;
        context.scoring = self
            .video_scoring_for_planning(&policy, &stored.active_versions())
            .await?;
        let initial_plan =
            plan_compiled_policy_with_input(policy.clone(), stored.draft.clone(), context.clone())?;
        let has_work = initial_plan
            .nodes
            .iter()
            .any(|node| node.status == voom_plan::NodeStatus::Planned)
            // Whether these phases have work is known only after the phase they depend on.
            || policy.phases.iter().any(|phase| phase.run_if.is_some());
        // A run without work needs no worker (ADR 0176), unless its policy states the tools.
        if !stored.files.is_empty() && (has_work || !stated_tools.is_empty()) {
            let mut targets = Vec::with_capacity(stored.files.len());
            for file in &stored.files {
                // A replaced original is held and has no location any more (ADR 0184).
                let selected = file.selected_version_id;
                let replaced = self.replacement_of_original(selected).await?;
                let mut file_version_id =
                    replaced.map_or(selected, |swap| swap.converted_version_id);
                if has_no_live_location(self, file_version_id).await? {
                    // The steps work on a later version if there is one.
                    file_version_id = file.active_version.id;
                    // A file that is gone or changed fails alone, once a step needs it (ADR 0076).
                    if has_no_live_location(self, file_version_id).await? {
                        continue;
                    }
                }
                targets.push(PolicyToolTarget {
                    ordinal: file.ordinal,
                    file_version_id,
                });
            }
            self.preflight_policy_tools(&mut policy, &targets).await?;
            self.ensure_policy_verifier(&policy).await?;
        }
        // Each phase looks them up again for the version it plans.
        context.kept_originals.clear();
        context.nvenc.clear();
        context.scoring.clear();
        let selected = stored
            .files
            .iter()
            .map(|file| file.selected_version_id)
            .collect::<Vec<_>>();
        let branch_ids = self.selected_branch_ids(&selected).await?;
        let files = initial_phase_files(stored.files, branch_ids)?;
        Ok((
            initial_plan,
            PhaseBarrierRunInputs {
                policy,
                context,
                base_draft: stored.draft,
                files,
            },
        ))
    }

    async fn ensure_policy_verifier(
        &self,
        policy: &voom_policy::CompiledPolicy,
    ) -> Result<(), VoomError> {
        let needs_verifier = policy.phases.iter().any(|phase| {
            phase.operations.iter().any(|operation| {
                matches!(operation, voom_policy::CompiledOperation::VerifyArtifact(_))
            })
        });
        if !needs_verifier {
            return Ok(());
        }
        let mut tx = begin_write_first(&self.pool, "coordinator: ensure_policy_verifier").await?;
        crate::artifact::bootstrap::ensure_builtin_verify_artifact_worker_in_tx(self, &mut tx)
            .await?;
        commit_tx(tx).await
    }

    /// Open the owned workflow job, run the supplied in-job phase-barrier work,
    /// and fail the job on every error that escapes after opening.
    #[cfg(test)]
    pub(super) async fn with_phase_barrier_job<F, Fut>(
        &self,
        run: F,
    ) -> Result<CoordinatorOutcome, CoordinatorError>
    where
        F: FnOnce(JobId) -> Fut,
        Fut: Future<Output = Result<CoordinatorOutcome, CoordinatorError>>,
    {
        let (job, _) = self
            .open_sliding_file_job(&[], Vec::new(), Vec::new(), &[], 1)
            .await?;
        let result = run(job.id).await;
        self.finish_phase_barrier_job(job.id, result).await
    }

    pub(super) async fn open_sliding_file_job(
        &self,
        run_starts: &[NewFileRunStart],
        history: Vec<NewFileRunHistory>,
        seeds: Vec<PreparedResumeSeed>,
        files: &[PhaseFile],
        max_in_flight_files: u32,
    ) -> Result<
        (
            voom_store::repo::execution::jobs::Job,
            Vec<FilePhaseSummary>,
        ),
        VoomError,
    > {
        self.open_resumed_file_job(run_starts, history, seeds, files, None, max_in_flight_files)
            .await
    }

    /// With `resumed`, the job goes on with another one, and that one ends.
    pub(super) async fn open_resumed_file_job(
        &self,
        run_starts: &[NewFileRunStart],
        history: Vec<NewFileRunHistory>,
        seeds: Vec<PreparedResumeSeed>,
        files: &[PhaseFile],
        resumed: Option<ResumedJob>,
        max_in_flight_files: u32,
    ) -> Result<
        (
            voom_store::repo::execution::jobs::Job,
            Vec<FilePhaseSummary>,
        ),
        VoomError,
    > {
        let now = self.clock().now();
        let mut tx = begin_write_first(&self.pool, "coordinator: open_resumed_file_job").await?;
        let job = self
            .open_job_in_tx(
                &mut tx,
                NewJob {
                    kind: WORKFLOW_JOB_KIND.to_owned(),
                    priority: 0,
                    created_at: now,
                },
            )
            .await?;
        let mut terminal_progress = Vec::new();
        if let Some(resumed) = resumed {
            self.end_resumed_job_in_tx(&mut tx, resumed.prior_job_id, job.id, now)
                .await?;
            terminal_progress = resumed.terminal_progress;
        }
        self.workflow_summaries()
            .insert_file_run_starts_in_tx(&mut tx, job.id, run_starts)
            .await?;
        self.workflow_summaries()
            .insert_file_run_history_in_tx(&mut tx, job.id, &history)
            .await?;
        let mut progress = files
            .iter()
            .map(|file| NewFileProgress {
                branch_id: file.branch_id.clone(),
                input_ordinal: file.ordinal,
                admission_tier: file.admission_tier,
                next_phase_ordinal: file.resume_ordinal,
            })
            .collect::<Vec<_>>();
        let terminal_branches = terminal_progress
            .iter()
            .map(|row| row.branch_id.clone())
            .collect::<Vec<_>>();
        progress.extend(terminal_progress);
        self.workflow_progress()
            .insert_file_window_in_tx(&mut tx, job.id, max_in_flight_files, &progress, now)
            .await?;
        self.workflow_progress()
            .mark_file_progress_terminal_in_tx(&mut tx, job.id, &terminal_branches, now)
            .await?;
        let mut rows = Vec::with_capacity(seeds.len());
        for seed in seeds {
            rows.push(
                self.workflow_summaries()
                    .upsert_file_phase_summary_in_tx(
                        &mut tx,
                        seed.produced.seed(
                            job.id,
                            seed.phase_ordinal,
                            seed.branch_id,
                            seed.ticket_ids,
                            seed.outcome,
                        ),
                        now,
                    )
                    .await?,
            );
        }
        commit_tx(tx).await?;
        Ok((job, rows))
    }

    /// An interrupted job stays open. Its steps would then still be given to nodes, and its files
    /// would count as being worked on.
    async fn end_resumed_job_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        prior: JobId,
        next: JobId,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let job = self.jobs().get_in_tx(tx, prior).await?;
        if job.is_some_and(|job| job.state == JobState::Open) {
            let reason = format!("continued by job {next}");
            self.cancel_job_in_tx(tx, prior, reason, now).await?;
        }
        Ok(())
    }

    pub(super) async fn finish_phase_barrier_job(
        &self,
        job_id: JobId,
        result: Result<CoordinatorOutcome, CoordinatorError>,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        // Job-cleanup contract: once the job is open, every error path finalizes
        // it as `failed` rather than orphaning it in `open`. A dispatch failure
        // already failed the job inside `run_plan_in_job` (and `fail_job` is a
        // no-op on an already-failed job), so this `fail_job` only matters for
        // pre-dispatch errors that leave the job open. Committed per-`(file,
        // phase)` rows are durable before the error returns (queryable via
        // `file_phases_for_job` and carried in `partial`), satisfying ADR-0007.
        match result {
            Ok(outcome) => Ok(outcome),
            Err(err) => self.finalize_failed_phase_barrier_job(job_id, err).await,
        }
    }

    async fn finalize_failed_phase_barrier_job(
        &self,
        job_id: JobId,
        err: CoordinatorError,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let state = match self.jobs().get(job_id).await {
            Ok(Some(job)) => job.state,
            Ok(None) => {
                return Err(coordinator_cleanup_error(
                    err,
                    job_id,
                    &VoomError::NotFound(format!("job {job_id}")),
                ));
            }
            Err(cleanup) => return Err(coordinator_cleanup_error(err, job_id, &cleanup)),
        };
        match state {
            JobState::Open => {
                if let Err(cleanup) = self
                    .fail_job(job_id, err.source.to_string(), self.clock().now())
                    .await
                {
                    return Err(coordinator_cleanup_error(err, job_id, &cleanup));
                }
                Err(err)
            }
            JobState::Failed | JobState::Cancelled => Err(err),
            JobState::Succeeded => Err(coordinator_cleanup_error(
                err,
                job_id,
                &VoomError::Conflict(format!(
                    "coordinator error cannot finalize succeeded job {job_id}"
                )),
            )),
        }
    }

    async fn run_phase_barrier_in_job(
        &self,
        job_id: JobId,
        inputs: PhaseBarrierRunInputs,
        options: ComplianceExecutionOptions,
        runtimes: WorkerRuntimeRegistry,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        let PhaseBarrierRunInputs {
            policy,
            context,
            base_draft,
            files,
        } = inputs;
        if files.is_empty() || policy.phase_order.is_empty() {
            return Ok(self.finalize_zero_phase_run(job_id, Vec::new()).await?);
        }
        self.drive_phase_loop(
            PhaseLoopInputs {
                job_id,
                policy,
                context,
                base_draft,
                files,
                seed_file_phases: Vec::new(),
                options,
                runtimes,
            },
            None,
        )
        .await
    }

    /// Run the phase loop across `files`, each file participating only in phases
    /// at or above its `resume_ordinal` (`0` for a fresh run). `seed_file_phases`
    /// pre-loads rows a resume backfilled before the loop. Files below their
    /// `resume_ordinal` pass through a phase untouched and rejoin at their own
    /// resume phase (#165). `left_out` is the reason why a resume cannot go on with a file. The run
    /// ends with it unless something else fails.
    pub(super) async fn drive_phase_loop(
        &self,
        inputs: PhaseLoopInputs,
        left_out: Option<VoomError>,
    ) -> Result<CoordinatorOutcome, CoordinatorError> {
        if let Some(policy_version_id) = inputs.context.policy_version_id {
            self.record_job_policy(inputs.job_id, policy_version_id)
                .await?;
        }
        if inputs.files.is_empty() || inputs.policy.phase_order.is_empty() {
            let PhaseLoopInputs {
                job_id,
                seed_file_phases,
                ..
            } = inputs;
            if let Some(source) = left_out {
                return self
                    .finish_sliding_failure(
                        job_id,
                        None,
                        Vec::new(),
                        seed_file_phases,
                        Vec::new(),
                        source,
                    )
                    .await;
            }
            return Ok(self
                .finalize_zero_phase_run(job_id, seed_file_phases)
                .await?);
        }
        self.run_sliding_file_window(inputs, left_out).await
    }
}

#[cfg(test)]
#[path = "barrier_test.rs"]
mod tests;
