//! Resume reconciliation and chain-tip/snapshot projection.
//!
//! Reconciles a new resume job against the most-recently-failed run's per-`(file,
//! phase)` rows (ADR-0009), derives stable per-file branch ids, and projects a
//! committed file version's reprobe snapshot into the planner input the next
//! phase plans against.

use std::collections::BTreeMap;

use voom_core::{FileAssetId, FileVersionId, JobId, TicketId, VoomError};
use voom_store::repo::execution::workflow_progress::{
    FileAdmissionTier, FileProgress, FileProgressState, NewFileProgress,
};
use voom_store::repo::execution::workflow_summaries::{
    FilePhaseOutcome, FilePhaseSummary, FileRunHistory, FileRunStart, NewFileRunHistory,
    NewFileRunStart, OtherResult,
};
use voom_store::repo::media::identity::FileLocationAddress;

use crate::ControlPlane;
use crate::operation_source::last_rooted_location;
use crate::workflow::coordinator::PhaseFile;
use crate::workflow::coordinator::finalize::ProducedRefs;
use crate::workflow::coordinator::promotion::ensure_unique_selected_branch_ids;
use crate::workflow::plan::expansion::branch_ids_from_paths;

#[derive(Debug)]
pub(super) struct PreparedResumeSeed {
    pub(super) phase_ordinal: u32,
    pub(super) branch_id: String,
    pub(super) ticket_ids: Vec<TicketId>,
    pub(super) produced: ProducedRefs,
    pub(super) outcome: FilePhaseOutcome,
}

#[derive(Debug)]
pub(super) struct ResumePreparation {
    pub(super) prior_job_id: JobId,
    pub(super) files: Vec<PhaseFile>,
    /// The files that the prior run finished, with the versions that it made. Without those that a
    /// phase blocked.
    pub(super) finished: Vec<(FileAssetId, Vec<FileVersionId>)>,
    pub(super) run_starts: Vec<NewFileRunStart>,
    pub(super) history: Vec<NewFileRunHistory>,
    pub(super) seeds: Vec<PreparedResumeSeed>,
    pub(super) terminal_progress: Vec<NewFileProgress>,
    /// Why the first of the half-done files is left out.
    pub(super) left_out: Option<VoomError>,
    pub(super) max_in_flight_files: u32,
}

/// What a resume adds to the job that it opens.
pub(super) struct ResumedJob {
    /// It ends if it is still open.
    pub(super) prior_job_id: JobId,
    pub(super) terminal_progress: Vec<NewFileProgress>,
}

/// The path that names a file, and whether the file is there now.
struct BranchPath {
    locator: String,
    live: bool,
}

struct PriorBranch<'a> {
    start: &'a FileRunStart,
    progress: &'a FileProgress,
    rows: &'a [&'a FilePhaseSummary],
    inherited: &'a [&'a FileRunHistory],
    /// What another job did, if it made the present version of the file.
    made_since: Option<OtherResult>,
}

struct PreparedResumeBranch {
    survivor: Option<PhaseFile>,
    /// No phase is left and none was blocked.
    finished: bool,
    run_start: NewFileRunStart,
    history: Vec<NewFileRunHistory>,
    seeds: Vec<PreparedResumeSeed>,
    terminal_progress: Option<NewFileProgress>,
    left_out: Option<String>,
}

/// A file that cannot go on, or that has nothing left to do.
struct LeftOut {
    /// The phase that blocks it, with its tickets.
    blocked: Option<(u32, Vec<TicketId>)>,
    /// Why it cannot go on.
    reason: Option<String>,
    /// Its result is lost or outdated, so each later resume leaves it out as well and says so.
    needs_new_run: bool,
}

impl ControlPlane {
    /// Derive stable branch ids from the input set's selected versions,
    /// disambiguating colliding path stems while preserving stem-only ids for
    /// non-colliding paths. The selected source path stays stable when the
    /// active version advances to an artifact with a different filename.
    pub(super) async fn selected_branch_ids(
        &self,
        selected: &[FileVersionId],
    ) -> Result<Vec<(FileVersionId, String)>, VoomError> {
        let mut paths = Vec::with_capacity(selected.len());
        for &file_version_id in selected {
            paths.push(self.file_branch_path(file_version_id).await?);
        }
        // The file that is at a path now has its name. One that was there before gets another.
        let mut owners = BTreeMap::new();
        for live in [true, false] {
            for (index, path) in paths.iter().enumerate() {
                if path.live == live {
                    owners.entry(path.locator.as_str()).or_insert(index);
                }
            }
        }
        let owns_path = |index: usize| {
            paths[index].live || owners.get(paths[index].locator.as_str()) == Some(&index)
        };
        let owned = (0..paths.len())
            .filter(|&index| owns_path(index))
            .map(|index| paths[index].locator.clone())
            .collect::<Vec<_>>();
        let mut names = branch_ids_from_paths(&owned)?.into_iter();
        let mut branch_ids = Vec::with_capacity(selected.len());
        for (index, &file_version_id) in selected.iter().enumerate() {
            let name = if owns_path(index) {
                names
                    .next()
                    .ok_or_else(|| VoomError::Internal("a path has no branch id".to_owned()))?
            } else {
                format!("{} (version {file_version_id})", paths[index].locator)
            };
            branch_ids.push((file_version_id, name));
        }
        ensure_unique_selected_branch_ids(&branch_ids)?;
        Ok(branch_ids)
    }

    async fn file_branch_path(
        &self,
        file_version_id: FileVersionId,
    ) -> Result<BranchPath, VoomError> {
        let locations = self
            .identity()
            .list_live_file_locations_by_version(file_version_id)
            .await?;
        if locations.is_empty()
            && let Some(swap) = self.replacement_of_original(file_version_id).await?
        {
            return Ok(BranchPath {
                locator: swap.original_locator.as_str().to_owned(),
                live: false,
            });
        }
        let live = locations
            .iter()
            .find_map(|location| match &location.address {
                FileLocationAddress::Rooted {
                    provider_relative_locator,
                    ..
                } => Some(provider_relative_locator.as_str().to_owned()),
                FileLocationAddress::UnassignedLegacy { .. } => None,
            });
        if let Some(locator) = live {
            return Ok(BranchPath {
                locator,
                live: true,
            });
        }
        // Only this file fails, once a step needs it.
        let last = last_rooted_location(self, file_version_id).await?;
        let (_, locator) = last.rooted_address()?;
        Ok(BranchPath {
            locator: locator.as_str().to_owned(),
            live: false,
        })
    }

    /// Validate and reconcile a prior run without writing durable state.
    pub(super) async fn prepare_resume(
        &self,
        prior_job_id: JobId,
        mut files: Vec<PhaseFile>,
        phase_count: u32,
    ) -> Result<ResumePreparation, VoomError> {
        let starts = self
            .workflow_summaries()
            .file_run_starts_for_job(prior_job_id)
            .await?;
        self.keep_prior_branch_ids(&mut files, &starts).await?;
        let rows = self
            .workflow_summaries()
            .file_phases_for_job(prior_job_id)
            .await?;
        let inherited = self
            .workflow_summaries()
            .file_run_history_for_job(prior_job_id)
            .await?;
        let max_in_flight_files = self.prior_file_window(prior_job_id).await?;
        let progress = self
            .workflow_progress()
            .file_progress_for_job(prior_job_id)
            .await?;
        validate_branch_sets(&files, &starts, &rows, &inherited, &progress)?;
        let made_by_others = self
            .workflow_summaries()
            .versions_made_by_other_jobs(prior_job_id)
            .await?;

        let starts = starts
            .into_iter()
            .map(|start| (start.branch_id.clone(), start))
            .collect::<BTreeMap<_, _>>();
        let progress = progress
            .into_iter()
            .map(|row| (row.branch_id.clone(), row))
            .collect::<BTreeMap<_, _>>();
        let (rows_by_branch, inherited_by_branch) = index_prior_rows(&rows, &inherited);
        let mut survivors = Vec::with_capacity(files.len());
        let mut finished = Vec::new();
        let mut run_starts = Vec::with_capacity(files.len());
        let mut history = Vec::new();
        let mut seeds = Vec::new();
        let mut terminal_progress = Vec::new();
        let mut left_out = Vec::new();
        for file in files {
            let start = starts.get(&file.branch_id).ok_or_else(|| {
                resume_incomplete(format!("missing start for branch {}", file.branch_id))
            })?;
            let progress = progress.get(&file.branch_id).ok_or_else(|| {
                resume_incomplete(format!("missing progress for branch {}", file.branch_id))
            })?;
            let branch_rows = rows_by_branch
                .get(file.branch_id.as_str())
                .map_or(&[][..], Vec::as_slice);
            let inherited_rows = inherited_by_branch
                .get(file.branch_id.as_str())
                .map_or(&[][..], Vec::as_slice);
            let asset_id = file.asset_id;
            let made_since = made_by_others.get(&file.version_id).copied();
            let prepared = self
                .prepare_resume_branch(
                    prior_job_id,
                    file,
                    PriorBranch {
                        start,
                        progress,
                        rows: branch_rows,
                        inherited: inherited_rows,
                        made_since,
                    },
                    phase_count,
                )
                .await?;
            run_starts.push(prepared.run_start);
            history.extend(prepared.history);
            if prepared.finished {
                let versions = prepared.seeds.iter();
                let made = versions.filter_map(|seed| seed.produced.file_version_id);
                finished.push((asset_id, made.collect()));
            }
            seeds.extend(prepared.seeds);
            terminal_progress.extend(prepared.terminal_progress);
            left_out.extend(prepared.left_out);
            survivors.extend(prepared.survivor);
        }
        history.sort_by(|left, right| {
            left.branch_id
                .cmp(&right.branch_id)
                .then(left.phase_ordinal.cmp(&right.phase_ordinal))
        });
        Ok(ResumePreparation {
            prior_job_id,
            files: survivors,
            finished,
            run_starts,
            history,
            seeds,
            terminal_progress,
            left_out: (!left_out.is_empty())
                .then(|| VoomError::PolicyExecution(left_out.join("; "))),
            max_in_flight_files,
        })
    }

    async fn prior_file_window(&self, prior_job_id: JobId) -> Result<u32, VoomError> {
        let window = self.workflow_progress().file_window(prior_job_id).await?;
        window
            .map(|window| window.max_in_flight_files)
            .ok_or_else(|| resume_incomplete(format!("missing file window for job {prior_job_id}")))
    }

    /// Gives each file the branch id of the prior run. A file can be at another path since then.
    async fn keep_prior_branch_ids(
        &self,
        files: &mut [PhaseFile],
        starts: &[FileRunStart],
    ) -> Result<(), VoomError> {
        let mut prior = BTreeMap::new();
        for start in starts {
            let version = self
                .identity()
                .get_file_version(start.starting_file_version_id)
                .await?
                .ok_or_else(|| {
                    resume_incomplete(format!(
                        "branch {} starting version {} is missing",
                        start.branch_id, start.starting_file_version_id
                    ))
                })?;
            prior.insert(version.file_asset_id, start.branch_id.as_str());
        }
        for file in files {
            if let Some(&branch_id) = prior.get(&file.asset_id) {
                branch_id.clone_into(&mut file.branch_id);
            }
        }
        Ok(())
    }

    async fn prepare_resume_branch(
        &self,
        prior_job_id: JobId,
        mut file: PhaseFile,
        mut prior: PriorBranch<'_>,
        phase_count: u32,
    ) -> Result<PreparedResumeBranch, VoomError> {
        self.validate_resume_lineage(&file, prior.start, prior.rows)
            .await?;
        let mut phase_history = validate_prior_history(prior.start, prior.inherited, phase_count)?;
        let mut state =
            validate_prior_row_shape(prior.start, prior.rows, &phase_history, phase_count)?;
        validate_prior_progress(prior.start, prior.progress, &state)?;
        if let Some(left_out) = self
            .file_to_leave_out(prior_job_id, &file, &prior, &state)
            .await?
        {
            return leave_out(&file, &prior, left_out, &state, phase_history, phase_count);
        }
        let retry = Self::enter_failed_phase_again(&mut prior, &mut state, &mut phase_history);
        let terminal = !retry && prior.progress.state == FileProgressState::Terminal;
        merge_prior_rows(&file.branch_id, &mut phase_history, prior.rows)?;
        let mut seeds = prior_row_seeds(&file.branch_id, prior.rows);
        let mut next_ordinal = state.next_ordinal;
        validate_finished_tip(&file, &state)?;
        if terminal {
            next_ordinal = phase_count;
        } else if file.version_id != state.recorded_tip {
            let (produced, ticket_ids) = self
                .unfinalized_committed_refs(prior_job_id, next_ordinal, &file)
                .await?
                .ok_or_else(|| {
                    resume_incomplete(format!(
                        "branch {} changed from version {} to {} without committed \
                         prior-job evidence for phase {next_ordinal}",
                        file.branch_id, state.recorded_tip, file.version_id
                    ))
                })?;
            seeds.push(PreparedResumeSeed {
                phase_ordinal: next_ordinal,
                branch_id: file.branch_id.clone(),
                ticket_ids,
                produced,
                outcome: FilePhaseOutcome::Committed,
            });
            merge_phase_outcome(
                &file.branch_id,
                &mut phase_history,
                next_ordinal,
                FilePhaseOutcome::Committed,
            )?;
            next_ordinal += 1;
        } else if !retry
            && let Some(produced) = self
                .unfinalized_verified_refs(prior_job_id, next_ordinal, &file)
                .await?
        {
            seeds.push(PreparedResumeSeed {
                phase_ordinal: next_ordinal,
                branch_id: file.branch_id.clone(),
                ticket_ids: Vec::new(),
                produced,
                outcome: FilePhaseOutcome::Verified,
            });
            merge_phase_outcome(
                &file.branch_id,
                &mut phase_history,
                next_ordinal,
                FilePhaseOutcome::Verified,
            )?;
            next_ordinal += 1;
        }
        let resume_ordinal = if state.phase_complete {
            phase_count
        } else {
            next_ordinal
        };
        let run_start = NewFileRunStart {
            branch_id: file.branch_id.clone(),
            starting_file_version_id: file.version_id,
            starting_phase_ordinal: resume_ordinal,
        };
        let history = history_rows(&file.branch_id, &phase_history);
        let terminal_progress =
            terminal.then(|| terminal_resume_progress(prior.progress, &file, phase_count));
        let is_blocked = |outcome: &FilePhaseOutcome| *outcome == FilePhaseOutcome::Blocked;
        let finished = terminal && !phase_history.values().any(is_blocked);
        let survivor = (!terminal).then(|| {
            file.ordinal = prior.progress.input_ordinal;
            file.admission_tier = resume_admission_tier(prior.progress);
            file.resume_ordinal = resume_ordinal;
            file.phase_history = phase_history;
            file
        });
        Ok(PreparedResumeBranch {
            survivor,
            finished,
            run_start,
            history,
            seeds,
            terminal_progress,
            left_out: None,
        })
    }

    /// A file has a new version although a step of its phase did not succeed. The step cannot be made
    /// up for: it would start with the new version, and that version would never be delivered if the
    /// step made none itself.
    async fn file_to_leave_out(
        &self,
        prior_job_id: JobId,
        file: &PhaseFile,
        prior: &PriorBranch<'_>,
        state: &PriorBranchState,
    ) -> Result<Option<LeftOut>, VoomError> {
        let changed = file.version_id != state.recorded_tip;
        let made_since = prior
            .made_since
            .filter(|_| file.version_id > state.recorded_tip);
        if made_since.is_some_and(|other| other.finished) {
            // Nothing is left to do for the file, and this run has nothing to deliver.
            return Ok(Some(LeftOut {
                blocked: None,
                reason: None,
                needs_new_run: false,
            }));
        }
        let made_since = made_since.map(|other| {
            format!(
                "job {} recorded a newer version of it, {}; resume that job if it was interrupted, \
                 otherwise start a new run",
                other.job_id, file.version_id
            )
        });
        if needs_new_run(prior.progress, state) {
            let reason = made_since.unwrap_or_else(|| {
                "an earlier resume left it out, because the result of its phases was lost or \
                 outdated; start a new run"
                    .to_owned()
            });
            return Ok(Some(LeftOut {
                blocked: None,
                reason: Some(reason),
                needs_new_run: true,
            }));
        }
        if !changed {
            return Ok(None);
        }
        let superseded = match made_since {
            None if self.is_retired(state.recorded_tip).await? => Some(format!(
                "its converted file, version {}, is gone or has changed; a new run works on \
                 version {} again",
                state.recorded_tip, file.version_id
            )),
            made_since => made_since,
        };
        if let Some(reason) = superseded {
            let left_out = self
                .superseded_result(prior_job_id, prior, state, reason)
                .await?;
            return Ok(Some(left_out));
        }
        let half_done = |ordinal, ticket_ids| LeftOut {
            blocked: Some((ordinal, ticket_ids)),
            reason: Some(format!(
                "phase {ordinal} made its version {}, but not every step of the phase succeeded",
                file.version_id
            )),
            needs_new_run: false,
        };
        if let Some(last) = prior.rows.last()
            && last.outcome == FilePhaseOutcome::Blocked
        {
            // The planner blocks a file without tickets.
            return Ok((!last.ticket_ids.is_empty())
                .then(|| half_done(last.phase_ordinal, last.ticket_ids.clone())));
        }
        if state.phase_complete {
            return Ok(None);
        }
        let ticket_ids = self
            .ticket_ids_for_phase_file(prior_job_id, state.next_ordinal, state.recorded_tip)
            .await?;
        let succeeded = self.all_succeeded(&ticket_ids).await?;
        Ok((!succeeded).then(|| half_done(state.next_ordinal, ticket_ids)))
    }

    async fn is_retired(&self, version: FileVersionId) -> Result<bool, VoomError> {
        let version = self.identity().get_file_version(version).await?;
        Ok(version.is_some_and(|version| version.retired_at.is_some()))
    }

    /// The result of the prior run is gone and the file is back at an earlier version, or another job
    /// has made a newer one. The phases that the prior run recorded do not hold for that version, so
    /// only a new run can go on with it. A file that was finished stays finished, also one that the
    /// policy blocked, which has no tickets.
    async fn superseded_result(
        &self,
        prior_job_id: JobId,
        prior: &PriorBranch<'_>,
        state: &PriorBranchState,
        reason: String,
    ) -> Result<LeftOut, VoomError> {
        let mut ended = false;
        let blocked = match prior.rows.last() {
            Some(last) if last.outcome == FilePhaseOutcome::Blocked => {
                ended = last.ticket_ids.is_empty();
                Some((last.phase_ordinal, last.ticket_ids.clone()))
            }
            _ if state.phase_complete => {
                ended = true;
                None
            }
            _ => {
                let ordinal = state.next_ordinal;
                let ticket_ids = self
                    .ticket_ids_for_phase_file(prior_job_id, ordinal, state.recorded_tip)
                    .await?;
                Some((ordinal, ticket_ids))
            }
        };
        let finished = prior.progress.state == FileProgressState::Terminal && ended;
        Ok(LeftOut {
            blocked,
            reason: (!finished).then_some(reason),
            needs_new_run: !finished,
        })
    }

    /// Whether a phase with steps blocked the file, which is still at the version that the phase began
    /// with. The phase then counts as not begun, so that its steps are tried again (ADR 0009).
    fn enter_failed_phase_again(
        prior: &mut PriorBranch<'_>,
        state: &mut PriorBranchState,
        phase_history: &mut BTreeMap<u32, FilePhaseOutcome>,
    ) -> bool {
        let Some((last, finished)) = prior.rows.split_last() else {
            return false;
        };
        // The planner blocks a file without tickets.
        if last.outcome != FilePhaseOutcome::Blocked || last.ticket_ids.is_empty() {
            return false;
        }
        phase_history.remove(&last.phase_ordinal);
        prior.rows = finished;
        state.next_ordinal = last.phase_ordinal;
        state.phase_complete = false;
        true
    }

    async fn validate_resume_lineage(
        &self,
        file: &PhaseFile,
        start: &FileRunStart,
        rows: &[&FilePhaseSummary],
    ) -> Result<(), VoomError> {
        let starting_version = self
            .identity()
            .get_file_version(start.starting_file_version_id)
            .await?
            .ok_or_else(|| {
                resume_incomplete(format!(
                    "branch {} starting version {} is missing",
                    file.branch_id, start.starting_file_version_id
                ))
            })?;
        if starting_version.file_asset_id != file.asset_id {
            return Err(resume_incomplete(format!(
                "branch {} starting version {} belongs to file asset {}, expected {}",
                file.branch_id,
                start.starting_file_version_id,
                starting_version.file_asset_id,
                file.asset_id
            )));
        }
        for row in rows {
            let Some(version_id) = row.produced_file_version_id else {
                continue;
            };
            let version = self
                .identity()
                .get_file_version(version_id)
                .await?
                .ok_or_else(|| {
                    resume_incomplete(format!(
                        "branch {} phase {} produced missing version {version_id}",
                        file.branch_id, row.phase_ordinal
                    ))
                })?;
            if version.file_asset_id != file.asset_id {
                return Err(resume_incomplete(format!(
                    "branch {} phase {} produced version {} from file asset {}, expected {}",
                    file.branch_id,
                    row.phase_ordinal,
                    version_id,
                    version.file_asset_id,
                    file.asset_id
                )));
            }
        }
        Ok(())
    }
}

/// Carries a file on as terminal, so that the other files can go on. The run starts with the version
/// that the prior run recorded last. That lets the next resume see it again.
fn leave_out(
    file: &PhaseFile,
    prior: &PriorBranch<'_>,
    left_out: LeftOut,
    state: &PriorBranchState,
    mut phase_history: BTreeMap<u32, FilePhaseOutcome>,
    phase_count: u32,
) -> Result<PreparedResumeBranch, VoomError> {
    merge_prior_rows(&file.branch_id, &mut phase_history, prior.rows)?;
    let mut seeds = prior_row_seeds(&file.branch_id, prior.rows);
    let mut progress = terminal_resume_progress(prior.progress, file, phase_count);
    if left_out.needs_new_run {
        progress.next_phase_ordinal = 0;
    }
    if let Some((ordinal, ticket_ids)) = left_out.blocked {
        let outcome = FilePhaseOutcome::Blocked;
        merge_phase_outcome(&file.branch_id, &mut phase_history, ordinal, outcome)?;
        if seeds
            .last()
            .is_none_or(|seed| seed.phase_ordinal != ordinal)
        {
            seeds.push(PreparedResumeSeed {
                phase_ordinal: ordinal,
                branch_id: file.branch_id.clone(),
                ticket_ids,
                produced: ProducedRefs::default(),
                outcome,
            });
        }
    }
    Ok(PreparedResumeBranch {
        survivor: None,
        finished: false,
        run_start: NewFileRunStart {
            branch_id: file.branch_id.clone(),
            starting_file_version_id: state.recorded_tip,
            starting_phase_ordinal: phase_count,
        },
        history: history_rows(&file.branch_id, &phase_history),
        seeds,
        terminal_progress: Some(progress),
        left_out: left_out
            .reason
            .map(|reason| format!("file {} cannot be resumed: {reason}", file.branch_id)),
    })
}

fn history_rows(
    branch_id: &str,
    phase_history: &BTreeMap<u32, FilePhaseOutcome>,
) -> Vec<NewFileRunHistory> {
    phase_history
        .iter()
        .map(|(&phase_ordinal, &outcome)| NewFileRunHistory {
            branch_id: branch_id.to_owned(),
            phase_ordinal,
            outcome,
        })
        .collect()
}

fn resume_admission_tier(progress: &FileProgress) -> FileAdmissionTier {
    match progress.state {
        FileProgressState::Active | FileProgressState::Terminalizing => {
            FileAdmissionTier::Interrupted
        }
        FileProgressState::Pending | FileProgressState::Terminal => progress.admission_tier,
    }
}

fn terminal_resume_progress(
    prior: &FileProgress,
    file: &PhaseFile,
    phase_count: u32,
) -> NewFileProgress {
    NewFileProgress {
        branch_id: file.branch_id.clone(),
        input_ordinal: prior.input_ordinal,
        admission_tier: prior.admission_tier,
        next_phase_ordinal: phase_count,
    }
}

fn prior_row_seeds(branch_id: &str, rows: &[&FilePhaseSummary]) -> Vec<PreparedResumeSeed> {
    rows.iter()
        .map(|row| PreparedResumeSeed {
            phase_ordinal: row.phase_ordinal,
            branch_id: branch_id.to_owned(),
            ticket_ids: row.ticket_ids.clone(),
            produced: ProducedRefs::resume_seed(row),
            outcome: row.outcome,
        })
        .collect()
}

struct PriorBranchState {
    next_ordinal: u32,
    recorded_tip: FileVersionId,
    phase_complete: bool,
}

type PhaseRowsByBranch<'a> = BTreeMap<&'a str, Vec<&'a FilePhaseSummary>>;
type HistoryRowsByBranch<'a> = BTreeMap<&'a str, Vec<&'a FileRunHistory>>;

fn index_prior_rows<'a>(
    rows: &'a [FilePhaseSummary],
    inherited: &'a [FileRunHistory],
) -> (PhaseRowsByBranch<'a>, HistoryRowsByBranch<'a>) {
    let mut rows_by_branch = PhaseRowsByBranch::new();
    for row in rows {
        rows_by_branch
            .entry(row.branch_id.as_str())
            .or_default()
            .push(row);
    }
    let mut inherited_by_branch = HistoryRowsByBranch::new();
    for row in inherited {
        inherited_by_branch
            .entry(row.branch_id.as_str())
            .or_default()
            .push(row);
    }
    (rows_by_branch, inherited_by_branch)
}

fn validate_branch_sets(
    files: &[PhaseFile],
    starts: &[FileRunStart],
    rows: &[FilePhaseSummary],
    inherited: &[FileRunHistory],
    progress: &[FileProgress],
) -> Result<(), VoomError> {
    let current = files
        .iter()
        .map(|file| file.branch_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let prior = starts
        .iter()
        .map(|start| start.branch_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if current != prior {
        return Err(resume_incomplete(format!(
            "current branches {current:?} do not match prior starts {prior:?}"
        )));
    }
    let progress_branches = progress
        .iter()
        .map(|row| row.branch_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if progress_branches != prior || progress.len() != starts.len() {
        return Err(resume_incomplete(format!(
            "progress branches {progress_branches:?} do not match prior starts {prior:?}"
        )));
    }
    if let Some(row) = rows
        .iter()
        .find(|row| !prior.contains(row.branch_id.as_str()))
    {
        return Err(resume_incomplete(format!(
            "phase row references unmatched branch {}",
            row.branch_id
        )));
    }
    if let Some(row) = inherited
        .iter()
        .find(|row| !prior.contains(row.branch_id.as_str()))
    {
        return Err(resume_incomplete(format!(
            "inherited phase outcome references unmatched branch {}",
            row.branch_id
        )));
    }
    Ok(())
}

fn validate_prior_history(
    start: &FileRunStart,
    rows: &[&FileRunHistory],
    phase_count: u32,
) -> Result<BTreeMap<u32, FilePhaseOutcome>, VoomError> {
    let mut history = BTreeMap::new();
    for row in rows {
        if row.phase_ordinal >= start.starting_phase_ordinal || row.phase_ordinal >= phase_count {
            return Err(resume_incomplete(format!(
                "branch {} inherited phase {} is not before run start {} below {phase_count}",
                start.branch_id, row.phase_ordinal, start.starting_phase_ordinal
            )));
        }
        merge_phase_outcome(
            &start.branch_id,
            &mut history,
            row.phase_ordinal,
            row.outcome,
        )?;
    }
    if let Some((&blocked_ordinal, _)) = history
        .iter()
        .find(|(_, outcome)| **outcome == FilePhaseOutcome::Blocked)
        && history.keys().any(|ordinal| *ordinal > blocked_ordinal)
    {
        return Err(resume_incomplete(format!(
            "branch {} has inherited outcomes after blocked phase {blocked_ordinal}",
            start.branch_id
        )));
    }
    Ok(history)
}

fn merge_prior_rows(
    branch_id: &str,
    history: &mut BTreeMap<u32, FilePhaseOutcome>,
    rows: &[&FilePhaseSummary],
) -> Result<(), VoomError> {
    for row in rows {
        merge_phase_outcome(branch_id, history, row.phase_ordinal, row.outcome)?;
    }
    Ok(())
}

fn merge_phase_outcome(
    branch_id: &str,
    history: &mut BTreeMap<u32, FilePhaseOutcome>,
    phase_ordinal: u32,
    outcome: FilePhaseOutcome,
) -> Result<(), VoomError> {
    if let Some(existing) = history.insert(phase_ordinal, outcome)
        && existing != outcome
    {
        return Err(resume_incomplete(format!(
            "branch {branch_id} has conflicting outcomes for phase {phase_ordinal}"
        )));
    }
    Ok(())
}

fn validate_prior_row_shape(
    start: &FileRunStart,
    rows: &[&FilePhaseSummary],
    inherited: &BTreeMap<u32, FilePhaseOutcome>,
    phase_count: u32,
) -> Result<PriorBranchState, VoomError> {
    if start.starting_phase_ordinal > phase_count {
        return Err(resume_incomplete(format!(
            "branch {} starts at phase {}, beyond phase count {phase_count}",
            start.branch_id, start.starting_phase_ordinal
        )));
    }
    let mut next = start.starting_phase_ordinal;
    let mut index = 0;
    while let Some(seed) = rows
        .get(index)
        .filter(|row| row.phase_ordinal < start.starting_phase_ordinal)
    {
        validate_seed_row(start, seed, inherited, phase_count)?;
        index += 1;
    }
    for (tail_index, row) in rows[index..].iter().enumerate() {
        if row.phase_ordinal >= phase_count || row.phase_ordinal != next {
            return Err(resume_incomplete(format!(
                "branch {} has invalid phase {} while expecting {next} below {phase_count}",
                start.branch_id, row.phase_ordinal
            )));
        }
        if row.outcome == FilePhaseOutcome::Blocked && tail_index + index + 1 != rows.len() {
            return Err(resume_incomplete(format!(
                "branch {} has rows after blocked phase {}",
                start.branch_id, row.phase_ordinal
            )));
        }
        next += 1;
    }
    let recorded_tip = rows
        .iter()
        .rev()
        .find_map(|row| row.produced_file_version_id)
        .unwrap_or(start.starting_file_version_id);
    let phase_complete = rows
        .last()
        .is_some_and(|row| row.outcome == FilePhaseOutcome::Blocked)
        || next == phase_count;
    Ok(PriorBranchState {
        next_ordinal: next,
        recorded_tip,
        phase_complete,
    })
}

/// Whether an earlier resume left the file out because its result was lost or outdated. [`leave_out`]
/// put the cursor back to the first phase then, although all phases are recorded.
fn needs_new_run(progress: &FileProgress, state: &PriorBranchState) -> bool {
    progress.state == FileProgressState::Terminal
        && progress.next_phase_ordinal == 0
        && state.next_ordinal > 0
}

fn validate_prior_progress(
    start: &FileRunStart,
    progress: &FileProgress,
    state: &PriorBranchState,
) -> Result<(), VoomError> {
    if progress.next_phase_ordinal != state.next_ordinal && !needs_new_run(progress, state) {
        return Err(resume_incomplete(format!(
            "branch {} cursor {} disagrees with phase-row tail {}",
            start.branch_id, progress.next_phase_ordinal, state.next_ordinal
        )));
    }
    match progress.state {
        FileProgressState::Pending => {
            // A resume also takes in files that only need their delivery.
            if state.next_ordinal != start.starting_phase_ordinal {
                return Err(resume_incomplete(format!(
                    "pending branch {} already has completed phase work",
                    start.branch_id
                )));
            }
        }
        FileProgressState::Active => {}
        FileProgressState::Terminalizing => {
            if !state.phase_complete {
                return Err(resume_incomplete(format!(
                    "terminalizing branch {} has incomplete phases",
                    start.branch_id
                )));
            }
        }
        FileProgressState::Terminal => {
            if !state.phase_complete {
                return Err(resume_incomplete(format!(
                    "terminal branch {} has incomplete phases",
                    start.branch_id
                )));
            }
        }
    }
    Ok(())
}

fn validate_finished_tip(file: &PhaseFile, state: &PriorBranchState) -> Result<(), VoomError> {
    if state.phase_complete && file.version_id != state.recorded_tip {
        return Err(resume_incomplete(format!(
            "phase-complete branch {} changed from version {} to {}",
            file.branch_id, state.recorded_tip, file.version_id
        )));
    }
    Ok(())
}

fn validate_seed_row(
    start: &FileRunStart,
    row: &FilePhaseSummary,
    inherited: &BTreeMap<u32, FilePhaseOutcome>,
    phase_count: u32,
) -> Result<(), VoomError> {
    let valid = if row.outcome == FilePhaseOutcome::Blocked {
        start.starting_phase_ordinal == phase_count
    } else {
        inherited.get(&row.phase_ordinal) == Some(&row.outcome)
    };
    if !valid {
        return Err(resume_incomplete(format!(
            "branch {} phase {} seed {:?} does not match inherited history",
            start.branch_id, row.phase_ordinal, row.outcome
        )));
    }
    Ok(())
}

fn resume_incomplete(detail: impl std::fmt::Display) -> VoomError {
    VoomError::PolicyExecution(format!("resume state is incomplete: {detail}"))
}

#[cfg(test)]
#[path = "resume_test.rs"]
mod tests;
