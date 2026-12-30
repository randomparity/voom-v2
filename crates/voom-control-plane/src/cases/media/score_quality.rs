//! `voom quality`: score converted files against their originals (ADR 0189).
//!
//! A check is a row for each scorer. The scorers of one worker share a ticket without a job, so that
//! the worker reads the files once.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use voom_core::quality_score::{QualityLimit, QualityVerdict};
use voom_core::{
    DeinterlaceMode, FileAssetId, FileVersionId, JobId, NodeId, OperationKind, PROTOCOL_VERSION,
    StorageRootId, TicketId, TicketOperation, VoomError, WorkerId, format_iso8601,
};
use voom_store::StoreTx;
use voom_store::repo::execution::tickets::{Ticket, TicketState};
use voom_store::repo::media::quality_checks::{
    CheckLimits, CheckScorerRecord, NewQualityCheck, QualityCheckRecord, ScoresRecord,
};
use voom_store::tx::{begin_read_only, begin_read_then_write};
use voom_worker_protocol::{
    Better, Hundredths, MeasureDescription, MediaDispatch, MediaScoreQualityDispatch,
    PictureChanges, PictureSize, ScoreQualityResult, ScorerDescription, ScorerFailure, WeakScene,
    check_scores,
};

use super::check_original::{Comparison, Located, checking_node, ticket_kind, worker_result};
use super::original_swaps::RootedPath;
use crate::ControlPlane;
use crate::cases::commit_tx;

const OPERATION: OperationKind = OperationKind::ScoreQuality;
pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// An agent that starts again tests its tools first.
pub(super) const WAIT_FOR_WORKER: Duration = Duration::from_mins(2);
/// Where a worker's capability has the scorers it listed.
pub(crate) const SCORERS: &str = "scorers";

/// The scores of one converted file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QualityCheck {
    pub check: u64,
    pub file_version_id: u64,
    pub original_version_id: u64,
    /// Where the converted file is. Absent when it is no longer there.
    pub path: Option<String>,
    pub requested_at: String,
    /// The job whose policy asked for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// The limits of the policy that made the file.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<QualityLimit>,
    /// Whether the file can replace its original only when it passed or was accepted.
    pub needs_review: bool,
    /// What the limits say. Absent without limits, and while a scorer is not done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<QualityVerdict>,
    /// What the user decided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
    /// Why no scorer could be asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// What can be done about a file that did not pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advice: Option<String>,
    /// The limits that these scores do not keep: those of the policy, or those that were asked for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missed: Vec<String>,
    pub scorers: Vec<ScorerOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub accepted: bool,
    pub decided_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScorerOutcome {
    pub scorer: String,
    #[serde(flatten)]
    pub state: ScorerState,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ScorerState {
    Waiting,
    Scored {
        version: String,
        scored_at: String,
        measures: Vec<ScoredMeasure>,
        /// The weakest first.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        weakest_scenes: Vec<ScoredScene>,
    },
    Failed {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScoredMeasure {
    pub name: String,
    pub value: f64,
    pub better: Better,
    pub min: i32,
    pub max: i32,
    pub meaning: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScoredScene {
    pub measure: String,
    pub start_ms: u64,
    pub length_ms: u64,
    pub value: f64,
}

impl ScoredScene {
    #[must_use]
    pub fn middle_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.length_ms / 2)
    }
}

/// A file of a job that could not be scored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileNotScored {
    pub path: String,
    pub reason: String,
}

/// How a measure is stored: it can be read when no worker has the scorer any more.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMeasure {
    name: String,
    better: Better,
    min: i32,
    max: i32,
    meaning: String,
    value: Hundredths,
}

impl StoredMeasure {
    fn new(measure: &MeasureDescription, value: Hundredths) -> Self {
        Self {
            name: measure.name.clone(),
            better: measure.better,
            min: measure.min,
            max: measure.max,
            meaning: measure.meaning.clone(),
            value,
        }
    }
}

pub(super) fn was_not_scored(path: &str) -> VoomError {
    VoomError::NotFound(format!(
        "{path} was not scored; `voom quality score` does it"
    ))
}

/// A converted file to score, and what for.
pub(super) struct CheckRequest {
    pub(super) original: Located,
    pub(super) finished: Located,
    /// Empty for all that the node offers.
    pub(super) wanted: Vec<String>,
    /// The job whose policy asks.
    pub(super) job: Option<JobId>,
    pub(super) limits: Option<CheckLimits>,
}

impl ControlPlane {
    /// Ask the owner node to score a converted file against its original. `path` names either.
    /// Without `named` it uses all scorers that the running workers of the node offer. The limits of
    /// the policy that made the file apply, so their scorers are always used.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] when no such pair of files is there, [`VoomError::Config`]
    /// when no running worker has a wanted scorer, [`VoomError::Conflict`] when the files are being
    /// moved, and database errors.
    pub async fn request_quality_check(
        &self,
        path: &str,
        root: Option<StorageRootId>,
        named: &[String],
    ) -> Result<u64, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "request quality check").await?;
        let (original, finished) = self
            .original_and_finished_in_tx(&mut tx, path, root, true)
            .await?;
        let limits = self.limits_of_in_tx(&mut tx, finished.version.id).await?;
        let limits = limits.map(|(_, limits)| limits);
        let mut wanted = named.to_vec();
        if let Some(limits) = &limits {
            // The verdict needs them.
            wanted.extend(limits.require.iter().map(|limit| limit.scorer.clone()));
            if named.is_empty() {
                let owner = self
                    .owner_of_both_in_tx(&mut tx, &original, &finished)
                    .await?;
                let offers = self.scorers_of_node_in_tx(&mut tx, owner).await?;
                wanted.extend(offers.into_iter().flatten().map(|scorer| scorer.name));
            }
        }
        let request = CheckRequest {
            original,
            finished,
            wanted,
            job: None,
            limits,
        };
        let check = self.request_check_in_tx(&mut tx, &request).await??;
        commit_tx(tx).await?;
        Ok(check)
    }

    /// Asks for the scores of one converted file. The inner error says that no running worker of the
    /// node has a scorer now; another one can still start.
    pub(super) async fn request_check_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        request: &CheckRequest,
    ) -> Result<Result<u64, VoomError>, VoomError> {
        let CheckRequest {
            original, finished, ..
        } = request;
        self.require_no_move_in_tx(tx, finished).await?;
        let owner = self.owner_of_both_in_tx(tx, original, finished).await?;
        let offers = self.scorers_of_node_in_tx(tx, owner).await?;
        let groups = match groups(owner, &request.wanted, &offers) {
            Ok(groups) => groups,
            Err(no_worker) => return Ok(Err(no_worker)),
        };
        let changes = self.picture_changes_in_tx(tx, original, finished).await?;
        let check = self.create_check_in_tx(tx, request, None).await?;
        for scorers in groups {
            let dispatch = MediaDispatch::ScoreQuality(MediaScoreQualityDispatch {
                schema: PROTOCOL_VERSION,
                source: finished.source(),
                expected: finished.facts(),
                original: original.source(),
                original_expected: original.facts(),
                scorers: scorers.clone(),
                changes,
            });
            let work = Comparison {
                operation: OPERATION,
                name: "quality-check",
                owner,
                original,
                finished,
            };
            let ticket = self.ticket_to_compare_in_tx(tx, work, dispatch).await?;
            for scorer in &scorers {
                self.quality_checks()
                    .add_scorer_in_tx(tx, check, scorer, ticket)
                    .await?;
            }
        }
        Ok(Ok(check))
    }

    pub(super) async fn require_no_move_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        finished: &Located,
    ) -> Result<(), VoomError> {
        let asset = finished.version.file_asset_id;
        let swap = self.original_swaps().latest_in_tx(tx, asset).await?;
        match swap.filter(|swap| swap.state.is_moving()) {
            None => Ok(()),
            Some(swap) => Err(VoomError::Conflict(format!(
                "replacement {} is moving the files of {}",
                swap.id, finished.path
            ))),
        }
    }

    /// With `failed`, no scorer can be asked, and this is why.
    pub(super) async fn create_check_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        request: &CheckRequest,
        failed: Option<String>,
    ) -> Result<u64, VoomError> {
        let check = NewQualityCheck {
            file_version: request.finished.version.id,
            original_version: request.original.version.id,
            job: request.job,
            limits: request.limits.clone(),
            failed,
        };
        self.quality_checks()
            .create_in_tx(tx, &check, self.clock().now())
            .await
    }

    /// The converted files of a job that are still there, by path.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] for an unknown job, and database errors.
    pub async fn job_files_to_score(&self, job: JobId) -> Result<Vec<RootedPath>, VoomError> {
        let mut tx = begin_read_only(&self.pool, "files to score").await?;
        let mut files = Vec::new();
        for asset in self.files_of_job_in_tx(&mut tx, job).await? {
            let converted = self.converted_in_tx(&mut tx, asset).await?;
            files.extend(converted.map(|(_, path)| path));
        }
        files.sort();
        Ok(files)
    }

    /// The newest converted file of an asset that is still there.
    pub(super) async fn converted_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
    ) -> Result<Option<(FileVersionId, RootedPath)>, VoomError> {
        let versions = self
            .identity()
            .list_file_versions_by_asset_in_tx(tx, asset)
            .await?;
        for version in versions.iter().rev() {
            if version.retired_at.is_some() || version.produced_from_version_id.is_none() {
                continue;
            }
            if let Some(path) = self.live_path_in_tx(tx, version.id).await? {
                return Ok(Some((version.id, path)));
            }
        }
        Ok(None)
    }

    pub(super) async fn live_path_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Option<RootedPath>, VoomError> {
        let records = self
            .file_history()
            .versions_in_tx(tx, &[version], false)
            .await?;
        Ok(records
            .into_iter()
            .find(|record| record.id == version)
            .and_then(|record| record.paths.into_iter().find(|p| p.retired_at.is_none()))
            .map(|path| (path.path, path.storage_root_id)))
    }

    /// The path of this version, or of the newest file that was made from it when it is gone.
    async fn current_path_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Option<String>, VoomError> {
        if let Some((path, _)) = self.live_path_in_tx(tx, version).await? {
            return Ok(Some(path));
        }
        // Ids ascend, so each version comes after the one it was made from. Sound that was extracted
        // from the file is another asset.
        let asset = self.file_version_in_tx(tx, version).await?.file_asset_id;
        let mut family = BTreeSet::from([version]);
        for made in self
            .identity()
            .list_file_versions_by_asset_in_tx(tx, asset)
            .await?
        {
            if (made.produced_from_version_id).is_some_and(|from| family.contains(&from)) {
                family.insert(made.id);
            }
        }
        for made in family.into_iter().rev() {
            if let Some((path, _)) = self.live_path_in_tx(tx, made).await? {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    /// How far a check is.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] for an unknown check, [`VoomError::Config`] when no worker is
    /// left to start it, and database errors.
    pub async fn quality_check(&self, check: u64) -> Result<QualityCheck, VoomError> {
        let mut tx = begin_read_only(&self.pool, "quality check").await?;
        let record = self.quality_checks().get_in_tx(&mut tx, check).await?;
        let record = record.ok_or_else(|| VoomError::NotFound(format!("quality check {check}")))?;
        let tickets: BTreeSet<TicketId> = record.scorers.iter().map(|s| s.ticket_id).collect();
        for ticket in tickets {
            let ticket = self.tickets().get_in_tx(&mut tx, ticket).await?;
            if let Some(ticket) = ticket.filter(|ticket| ticket.state == TicketState::Ready) {
                let node = checking_node(&ticket)?;
                let offers = self.scorers_of_node_in_tx(&mut tx, node).await?;
                groups(node, &wanted_scorers(&ticket.payload), &offers)?;
            }
        }
        self.explained_check_in_tx(&mut tx, record).await
    }

    /// Waits until each scorer of the check has scored or failed. There is no limit: other work of
    /// the node can be first. A worker that starts again is missing for a while; `gone_since` says
    /// since when, so that a caller with many checks on a node waits for it only once.
    ///
    /// # Errors
    /// Returns the errors of [`Self::quality_check`].
    pub async fn finished_quality_check(
        &self,
        check: u64,
        gone_since: &mut Option<Instant>,
    ) -> Result<QualityCheck, VoomError> {
        loop {
            let found = match self.quality_check(check).await {
                Err(VoomError::Config(_))
                    if gone_since.get_or_insert_with(Instant::now).elapsed() < WAIT_FOR_WORKER =>
                {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
                found => found?,
            };
            let mut states = found.scorers.iter().map(|scorer| &scorer.state);
            if !states.any(|state| *state == ScorerState::Waiting) {
                return Ok(found);
            }
            *gone_since = None;
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// The newest check of the file at `path`, which names it or its original.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] when the file was not scored, and database errors.
    pub async fn newest_quality_check(
        &self,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<QualityCheck, VoomError> {
        let mut tx = begin_read_only(&self.pool, "newest quality check").await?;
        let version = self.finished_version_in_tx(&mut tx, path, root).await?;
        let check = self.shown_check_in_tx(&mut tx, version).await?;
        let check = check.ok_or_else(|| was_not_scored(path))?;
        self.explained_check_in_tx(&mut tx, check).await
    }

    /// The newest check of a file, or the one that counts for it when it was not scored itself. One that
    /// only recorded scores does not hide that the user still has to decide about the file.
    pub(super) async fn shown_check_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Option<QualityCheckRecord>, VoomError> {
        let checks = self.quality_checks();
        let newest = checks.newest_in_tx(tx, Some(version), false).await?.pop();
        if newest.as_ref().is_some_and(|check| check.limits.is_some()) {
            return Ok(newest);
        }
        let counts = self.check_that_counts_in_tx(tx, version, false).await?;
        let is_open = |check: &QualityCheckRecord| {
            check.decision.is_none() && check.verdict != Some(QualityVerdict::Passed)
        };
        Ok(match newest {
            Some(newest) => Some(counts.filter(is_open).unwrap_or(newest)),
            None => counts,
        })
    }

    /// The check of each file that has one, by path: the one that is shown for it, or with `limits` the
    /// newest one with all their scorers. With `limits`, only those that miss one of them or have no
    /// value for it, and with `verdict` only those that have it; both the worst first. Without
    /// `verdict`, files that are gone are left out.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] for an unknown job, and database errors.
    pub async fn list_quality_checks(
        &self,
        job: Option<JobId>,
        limits: &[QualityLimit],
        verdict: Option<QualityVerdict>,
    ) -> Result<Vec<QualityCheck>, VoomError> {
        let mut tx = begin_read_only(&self.pool, "quality checks").await?;
        let of_job: Option<BTreeSet<_>> = match job {
            Some(job) => Some(
                self.files_of_job_in_tx(&mut tx, job)
                    .await?
                    .into_iter()
                    .collect(),
            ),
            None => None,
        };
        let mut records = Vec::new();
        // A newer check without limits says nothing about an earlier verdict.
        let with_limits = verdict.is_some();
        let checks = self.quality_checks();
        for record in checks.newest_in_tx(&mut tx, None, with_limits).await? {
            if verdict.is_some() && record.verdict != verdict {
                continue;
            }
            if let Some(assets) = &of_job {
                let version = record.file_version_id;
                let version = self.file_version_in_tx(&mut tx, version).await?;
                if !assets.contains(&version.file_asset_id) {
                    continue;
                }
            }
            records.push(record);
        }
        // The check of an earlier version may be shown for a later one, but each only once.
        let mut listed: BTreeSet<_> = records.iter().map(|check| check.file_version_id).collect();
        let mut found = Vec::new();
        for record in records {
            let version = record.file_version_id;
            let better = if verdict.is_some() {
                None
            } else if limits.is_empty() {
                let shown = self.shown_check_in_tx(&mut tx, version).await?;
                shown.filter(|check| {
                    check.file_version_id == version || listed.insert(check.file_version_id)
                })
            } else {
                let has = |check: &QualityCheckRecord, limit: &QualityLimit| {
                    let mut scorers = check.scorers.iter();
                    scorers.any(|scorer| scorer.scorer == limit.scorer)
                };
                let earlier = checks.of_version_in_tx(&mut tx, version).await?;
                let mut earlier = earlier.into_iter();
                earlier.find(|check| limits.iter().all(|limit| has(check, limit)))
            };
            let record = better.unwrap_or(record);
            found.push(self.explained_check_in_tx(&mut tx, record).await?);
        }
        if verdict.is_none() {
            // Neither the file nor one that was made from it is there any more.
            found.retain(|check| check.path.is_some());
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        if !limits.is_empty() {
            for check in &mut found {
                check.missed = misses(limits, check).text;
            }
            found.retain(|check| !check.missed.is_empty());
        }
        if verdict.is_some() || !limits.is_empty() {
            sort_worst_first(&mut found, limits);
        }
        Ok(found)
    }

    pub(super) async fn finished_version_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<FileVersionId, VoomError> {
        // The original can be gone, so this does not look for both files.
        let history = self.file_history();
        let found = history.files_at_path_in_tx(tx, path, root).await?;
        let seeds = super::explain::versions_at_path(path, &found)?;
        let versions = history.versions_in_tx(tx, &seeds, true).await?;
        let named = versions
            .iter()
            .find(|version| {
                seeds.contains(&version.id)
                    && version
                        .paths
                        .iter()
                        .any(|live| live.retired_at.is_none() && live.path == path)
            })
            .ok_or_else(|| VoomError::NotFound(format!("the file at {path} is no longer there")))?;
        if named.produced_from.is_some() {
            return Ok(named.id);
        }
        let asset = self.file_version_in_tx(tx, named.id).await?.file_asset_id;
        self.converted_in_tx(tx, asset)
            .await?
            .map(|(version, _)| version)
            .ok_or_else(|| VoomError::NotFound(format!("no file made from {path} is there")))
    }

    pub(super) async fn explained_check_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        record: QualityCheckRecord,
    ) -> Result<QualityCheck, VoomError> {
        let path = self.current_path_in_tx(tx, record.file_version_id).await?;
        let mut scorers = Vec::with_capacity(record.scorers.len());
        for scorer in record.scorers {
            scorers.push(ScorerOutcome {
                state: self.scorer_state_in_tx(tx, &scorer).await?,
                scorer: scorer.scorer,
            });
        }
        let (limits, needs_review) = record.limits.map_or_else(Default::default, |limits| {
            (limits.require, limits.needs_review)
        });
        let mut check = QualityCheck {
            check: record.id,
            file_version_id: record.file_version_id.0,
            original_version_id: record.original_version_id.0,
            path,
            requested_at: format_iso8601(record.requested_at),
            job: record.job_id.map(|job| job.0),
            limits,
            needs_review,
            verdict: record.verdict,
            decision: record.decision.map(Into::into),
            failed: record.failed,
            advice: None,
            missed: Vec::new(),
            scorers,
        };
        if check.verdict.is_some() {
            check.missed = misses(&check.limits, &check).text;
        }
        check.advice = self.advice_in_tx(tx, &check).await?;
        Ok(check)
    }

    async fn scorer_state_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        scorer: &CheckScorerRecord,
    ) -> Result<ScorerState, VoomError> {
        if let Some(scores) = &scorer.scores {
            return scored(scores);
        }
        if let Some(reason) = scorer.failed.clone() {
            return Ok(ScorerState::Failed { reason });
        }
        let ticket = self.tickets().get_in_tx(tx, scorer.ticket_id).await?;
        Ok(match ticket.map(|ticket| ticket.state) {
            Some(TicketState::Pending | TicketState::Ready | TicketState::Leased) => {
                ScorerState::Waiting
            }
            Some(TicketState::Failed) => ScorerState::Failed {
                reason: self.why_failed_in_tx(tx, scorer.ticket_id).await?,
            },
            Some(TicketState::Succeeded) | None => ScorerState::Failed {
                reason: "the scores were not recorded".to_owned(),
            },
        })
    }

    /// The scorers of each running worker of a node.
    pub(super) async fn scorers_of_node_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node: NodeId,
    ) -> Result<Vec<Vec<ScorerDescription>>, VoomError> {
        let operation = TicketOperation::from(OPERATION);
        let mut offers = Vec::new();
        for candidate in self
            .workers()
            .operation_candidates_in_tx(tx, &operation)
            .await?
        {
            let worker = self.workers().get_in_tx(tx, candidate.worker_id).await?;
            if worker.is_some_and(|worker| worker.node_id == Some(node)) {
                offers.push(listed_scorers(&candidate.capability_extra)?);
            }
        }
        Ok(offers)
    }

    /// What the worker listed when it started.
    pub(crate) async fn scorers_of_worker_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        worker: WorkerId,
    ) -> Result<Vec<ScorerDescription>, VoomError> {
        let operation = TicketOperation::from(OPERATION);
        let (_, extra) = self
            .workers()
            .operation_capability_details_in_tx(tx, worker, &operation)
            .await?;
        listed_scorers(&extra)
    }

    pub(super) async fn picture_changes_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        original: &Located,
        finished: &Located,
    ) -> Result<PictureChanges, VoomError> {
        let before = self.first_video_in_tx(tx, original).await?;
        let after = self.first_video_in_tx(tx, finished).await?;
        let size = |video: &Value| -> Result<PictureSize, VoomError> {
            let side = |name| {
                video[name]
                    .as_u64()
                    .and_then(|side| u32::try_from(side).ok())
            };
            Ok(PictureSize {
                width: side("width").ok_or_else(unknown_size)?,
                height: side("height").ok_or_else(unknown_size)?,
            })
        };
        let new_size = size(&after)?;
        let encodes = self
            .file_history()
            .encode_profiles_in_tx(tx, finished.version.id)
            .await?;
        // An earlier encode can have done it. `auto` leaves a progressive video alone.
        let wanted = |mode| encodes.iter().any(|encode| encode["deinterlace"] == mode);
        let deinterlace = if wanted("film") {
            DeinterlaceMode::Film
        } else if wanted("auto") && before["interlaced"] != false {
            DeinterlaceMode::Auto
        } else {
            DeinterlaceMode::Off
        };
        Ok(PictureChanges {
            deinterlace,
            new_size: (new_size != size(&before)?).then_some(new_size),
        })
    }

    async fn first_video_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        file: &Located,
    ) -> Result<Value, VoomError> {
        let snapshot = self
            .file_history()
            .newest_facts_in_tx(tx, file.version.id)
            .await?;
        let streams = snapshot
            .as_ref()
            .and_then(|facts| facts["streams"].as_array());
        streams
            .into_iter()
            .flatten()
            .find(|stream| {
                stream["kind"] == "video" && stream["disposition"]["attached_pic"] != true
            })
            .cloned()
            .ok_or_else(|| {
                VoomError::Config(format!("no video is known in {}; scan it again", file.path))
            })
    }
}

fn unknown_size() -> VoomError {
    VoomError::Config("the size of the video is not known; scan the file again".to_owned())
}

pub(super) fn listed_scorers(extra: &[Value]) -> Result<Vec<ScorerDescription>, VoomError> {
    let mut listed = Vec::new();
    for scorers in extra.iter().filter_map(|extra| extra.get(SCORERS)) {
        let scorers: Vec<ScorerDescription> = serde_json::from_value(scorers.clone())
            .map_err(|error| VoomError::database_context("scorers of a worker", error))?;
        listed.extend(scorers);
    }
    Ok(listed)
}

pub(crate) fn is_score(kind: &TicketOperation) -> bool {
    ticket_kind(OPERATION).is_ok_and(|score| *kind == score)
}

/// The scorers that a ticket names.
fn wanted_scorers(payload: &Value) -> Vec<String> {
    payload["rendered_payload"]["media_dispatch"][SCORERS]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Whether a worker can take a ticket: it has all scorers that the ticket names.
pub(crate) fn has_scorers(offered: &[ScorerDescription], ticket: &Ticket) -> bool {
    wanted_scorers(&ticket.payload)
        .iter()
        .all(|wanted| offered.iter().any(|scorer| scorer.name == *wanted))
}

/// The wanted scorers, or all, as groups that one worker each can do.
fn groups(
    node: NodeId,
    wanted: &[String],
    offers: &[Vec<ScorerDescription>],
) -> Result<Vec<Vec<String>>, VoomError> {
    let mut left: BTreeSet<&str> = if wanted.is_empty() {
        let offered = offers.iter().flatten();
        offered.map(|scorer| scorer.name.as_str()).collect()
    } else {
        wanted.iter().map(String::as_str).collect()
    };
    if left.is_empty() {
        return Err(VoomError::Config(format!(
            "node {node} has no running worker that scores quality: start its agent, and add \
             score_quality to the operations of its FFmpeg worker if it is not there"
        )));
    }
    let mut groups = Vec::new();
    for offer in offers {
        let names = offer.iter().map(|scorer| scorer.name.as_str());
        let group: Vec<_> = names.filter(|name| left.remove(name)).collect();
        if !group.is_empty() {
            groups.push(group.into_iter().map(str::to_owned).collect());
        }
    }
    if left.is_empty() {
        return Ok(groups);
    }
    let left: Vec<_> = left.into_iter().collect();
    let offered: BTreeSet<_> = offers.iter().flatten().map(|s| s.name.as_str()).collect();
    let offered: Vec<_> = offered.into_iter().collect();
    Err(VoomError::Config(format!(
        "no running worker of node {node} has scorer `{}`; it has: {}",
        left.join("`, `"),
        if offered.is_empty() {
            "none".to_owned()
        } else {
            offered.join(", ")
        }
    )))
}

fn scored(scores: &ScoresRecord) -> Result<ScorerState, VoomError> {
    let unreadable = |error| VoomError::database_context("scores of a quality check", error);
    let measures: Vec<StoredMeasure> =
        Deserialize::deserialize(&scores.measures).map_err(unreadable)?;
    let scenes: Vec<WeakScene> = Deserialize::deserialize(&scores.scenes).map_err(unreadable)?;
    let scenes = scenes.into_iter().map(|scene| ScoredScene {
        value: scene.value.decimal(),
        measure: scene.measure,
        start_ms: scene.start_ms,
        length_ms: scene.length_ms,
    });
    let measures = measures.into_iter().map(|measure| ScoredMeasure {
        value: measure.value.decimal(),
        name: measure.name,
        better: measure.better,
        min: measure.min,
        max: measure.max,
        meaning: measure.meaning,
    });
    Ok(ScorerState::Scored {
        version: scores.version.clone(),
        scored_at: format_iso8601(scores.scored_at),
        measures: measures.collect(),
        weakest_scenes: scenes.collect(),
    })
}

/// The limits that a check misses.
pub(super) struct Misses {
    /// By which part of its range the worst measure misses its limit. A scorer without a value is
    /// worse than any other.
    worst: f64,
    pub(super) text: Vec<String>,
    /// The verdict of each scorer that has a limit.
    pub(super) scorers: Vec<(String, QualityVerdict)>,
}

pub(super) fn misses(limits: &[QualityLimit], check: &QualityCheck) -> Misses {
    let mut found = Misses {
        worst: 0.0,
        text: Vec::new(),
        scorers: Vec::new(),
    };
    for limit in limits {
        let verdict = match missed_by(limit, check) {
            None => QualityVerdict::Passed,
            Some((by, text)) => {
                found.worst = found.worst.max(by);
                found.text.push(text);
                if by.is_finite() {
                    QualityVerdict::Low
                } else {
                    QualityVerdict::NotScored
                }
            }
        };
        let known = found.scorers.iter_mut().find(|(s, _)| *s == limit.scorer);
        match known {
            Some((_, so_far)) => *so_far = together([*so_far, verdict]),
            None => found.scorers.push((limit.scorer.clone(), verdict)),
        }
    }
    found
}

/// A limit that is known to be missed tells more than one that nobody could check.
pub(super) fn together(verdicts: impl IntoIterator<Item = QualityVerdict>) -> QualityVerdict {
    let verdicts: Vec<_> = verdicts.into_iter().collect();
    [QualityVerdict::Low, QualityVerdict::NotScored]
        .into_iter()
        .find(|bad| verdicts.contains(bad))
        .unwrap_or(QualityVerdict::Passed)
}

/// By the given limits, or by those of the policy when none are given.
pub(super) fn sort_worst_first(checks: &mut [QualityCheck], limits: &[QualityLimit]) {
    let worst = |check: &QualityCheck| {
        let own = &check.limits;
        misses(if limits.is_empty() { own } else { limits }, check).worst
    };
    checks.sort_by(|a, b| worst(b).total_cmp(&worst(a)));
}

/// By which part of its range the measure misses this limit, and how to say so.
fn missed_by(limit: &QualityLimit, check: &QualityCheck) -> Option<(f64, String)> {
    let name = format!("{}.{}", limit.scorer, limit.measure);
    let scorer = check.scorers.iter().find(|s| s.scorer == limit.scorer);
    let mut why = check.failed.as_ref();
    let measure = scorer.and_then(|scorer| match &scorer.state {
        ScorerState::Scored { measures, .. } => measures.iter().find(|m| m.name == limit.measure),
        ScorerState::Waiting => None,
        ScorerState::Failed { reason } => {
            why = Some(reason);
            None
        }
    });
    let Some(measure) = measure else {
        let why = why.map_or_else(String::new, |why| format!(": {why}"));
        return Some((f64::INFINITY, format!("{name} has no value{why}")));
    };
    let wanted = limit.value.decimal();
    let (missing, word) = if limit.at_least {
        (wanted - measure.value, "least")
    } else {
        (measure.value - wanted, "most")
    };
    let range = f64::from(measure.max) - f64::from(measure.min);
    (missing > 0.0).then(|| {
        (
            missing / range,
            format!("{name} is {}, wanted at {word} {wanted}", measure.value),
        )
    })
}

/// A result that a worker sent, compared with what its ticket wanted and what the worker listed.
pub(crate) struct ReceivedScores {
    scores: Vec<(String, ScoresToStore)>,
    not_scored: Vec<ScorerFailure>,
}

struct ScoresToStore {
    version: String,
    measures: Value,
    scenes: Value,
}

impl ReceivedScores {
    /// # Errors
    /// Returns [`VoomError::Conflict`] with the first problem of the result.
    pub(crate) fn new(
        ticket: &Ticket,
        offered: &[ScorerDescription],
        result: &Value,
    ) -> Result<Self, VoomError> {
        let refused =
            |error: String| VoomError::Conflict(format!("the scores were refused: {error}"));
        let result: ScoreQualityResult =
            worker_result(result).map_err(|error| refused(error.to_string()))?;
        check_scores(&result, &wanted_scorers(&ticket.payload), offered).map_err(refused)?;
        let mut stored = Vec::with_capacity(result.scores.len());
        for scores in result.scores {
            let listed = offered.iter().find(|scorer| scorer.name == scores.scorer);
            let measures: Vec<StoredMeasure> = listed
                .into_iter()
                .flat_map(|scorer| &scorer.measures)
                .filter_map(|measure| {
                    let value = scores.values.get(&measure.name)?;
                    Some(StoredMeasure::new(measure, *value))
                })
                .collect();
            let encode = |error: serde_json::Error| {
                VoomError::Internal(format!("encode the scores of a check: {error}"))
            };
            let to_store = ScoresToStore {
                version: scores.version,
                measures: serde_json::to_value(measures).map_err(encode)?,
                scenes: serde_json::to_value(scores.weakest_scenes).map_err(encode)?,
            };
            stored.push((scores.scorer, to_store));
        }
        Ok(Self {
            scores: stored,
            not_scored: result.not_scored,
        })
    }

    pub(crate) async fn store_in_tx(
        self,
        cp: &ControlPlane,
        tx: &mut StoreTx<'_>,
        ticket: TicketId,
    ) -> Result<(), VoomError> {
        for (scorer, scores) in self.scores {
            let scores = ScoresRecord {
                version: scores.version,
                measures: scores.measures,
                scenes: scores.scenes,
                scored_at: cp.clock().now(),
            };
            cp.quality_checks()
                .record_scores_in_tx(tx, ticket, &scorer, &scores)
                .await?;
        }
        for failure in self.not_scored {
            cp.quality_checks()
                .record_failure_in_tx(tx, ticket, &failure.scorer, &failure.reason)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "score_quality_test.rs"]
pub(crate) mod tests;
