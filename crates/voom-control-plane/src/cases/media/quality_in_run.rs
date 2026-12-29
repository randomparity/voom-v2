//! `score video` in a run: which files it scores, on which node, and the wait for the scores
//! (ADR 0189).

use std::collections::btree_map::{BTreeMap, Entry};
use std::time::Instant;

use voom_core::quality_score::{QualityLimit, ScorerDescription};
use voom_core::{
    FileVersionId, JobId, NodeId, OperationKind, StorageRootId, TicketOperation, VoomError,
};
use voom_plan::VideoScoring;
use voom_policy::{CompiledPolicy, CompiledScoreVideoOperation};
use voom_store::StoreTx;
use voom_store::repo::execution::workers::WorkerStatus;
use voom_store::repo::library::library_roots::RootAvailabilityReason;
use voom_store::repo::media::quality_checks::{CheckLimits, QualityCheckRecord};
use voom_store::tx::{begin_read_only, begin_read_then_write};

use super::check_original::{Located, checking_node};
use super::score_quality::{CheckRequest, POLL_INTERVAL, SCORERS, ScorerState, listed_scorers};
use crate::ControlPlane;
use crate::cases::commit_tx;
use crate::cases::policy::tool_preflight::{PolicyToolTarget, TargetOwner};

/// The limits of a statement, if it has some.
pub(super) fn limits(score: &CompiledScoreVideoOperation) -> Option<CheckLimits> {
    (!score.require.is_empty()).then(|| CheckLimits {
        require: score.require.clone(),
        needs_review: score.needs_review(),
    })
}

/// What a file still needs for a `score video` statement.
enum Scoring {
    /// It was not converted, its original is gone, or it has a result.
    Nothing,
    /// An earlier run or command asked for the scores already.
    Wait(u64),
    Request(Box<(Located, Located)>),
}

/// The scorers that the workers of a node listed when its agent was last ready.
struct NodeScorers {
    node: NodeId,
    has_workers: bool,
    listed: Vec<ScorerDescription>,
    /// A worker that was not ready yet can have more.
    can_have_more: bool,
}

impl ControlPlane {
    /// What the planner has to know about these files; empty for a policy without `score video`.
    pub(crate) async fn video_scoring_for_planning(
        &self,
        policy: &CompiledPolicy,
        versions: &[FileVersionId],
    ) -> Result<Vec<VideoScoring>, VoomError> {
        let Some(score) = policy.score_video() else {
            return Ok(Vec::new());
        };
        let targets: Vec<_> = (0..)
            .zip(versions)
            .map(|(ordinal, version)| PolicyToolTarget {
                ordinal,
                file_version_id: *version,
            })
            .collect();
        let owners = self.resolve_target_owners(&targets).await?;
        let mut missing_on = BTreeMap::new();
        let mut found = Vec::new();
        for (version, owner) in versions.iter().zip(owners) {
            let missing = match owner {
                TargetOwner::Owned(node) => match missing_on.entry(node) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(new) => {
                        let scorers = self.scorers_of(node).await?;
                        new.insert(scorers.missing(&score.scorers(), &score.require))
                    }
                }
                .clone(),
                // Planning already says that such a file cannot run.
                TargetOwner::Unavailable(_) => None,
            };
            let mut tx = begin_read_only(&self.pool, "file to score").await?;
            let scoring = self.scoring_in_tx(&mut tx, *version, score).await?;
            let due = !matches!(scoring, Scoring::Nothing);
            if due || missing.is_some() {
                found.push(VideoScoring {
                    file_version_id: *version,
                    due,
                    missing,
                });
            }
        }
        Ok(found)
    }

    /// Like the proven GPUs, only the last start whose workers reported counts, because the scorers
    /// can change between two starts.
    async fn scorers_of(&self, node: NodeId) -> Result<NodeScorers, VoomError> {
        let workers: BTreeMap<_, _> = self
            .workers()
            .list_by_node(node)
            .await?
            .into_iter()
            .map(|worker| (worker.id, worker))
            .collect();
        let operation = TicketOperation::from(OperationKind::ScoreQuality);
        let mut capabilities = self
            .workers()
            .operation_capability_history(&operation)
            .await?;
        capabilities.retain(|capability| workers.contains_key(&capability.worker_id));
        let has_workers = !capabilities.is_empty();
        let (reported, silent): (Vec<_>, Vec<_>) = capabilities
            .into_iter()
            .partition(|capability| capability.extra.get(SCORERS).is_some());
        let last_start = reported
            .iter()
            .map(|capability| capability.worker_id)
            .max()
            .map(|newest| workers[&newest].node_incarnation_id);
        let mut listed = Vec::new();
        for capability in reported {
            if Some(workers[&capability.worker_id].node_incarnation_id) == last_start {
                listed.extend(listed_scorers(&[capability.extra])?);
            }
        }
        let can_have_more = silent
            .iter()
            .any(|silent| workers[&silent.worker_id].status != WorkerStatus::Retired);
        Ok(NodeScorers {
            node,
            has_workers,
            listed,
            can_have_more,
        })
    }

    async fn scoring_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
        score: &CompiledScoreVideoOperation,
    ) -> Result<Scoring, VoomError> {
        let Some(files) = self.with_original_in_tx(tx, version).await? else {
            return Ok(Scoring::Nothing);
        };
        let newest = self
            .quality_checks()
            .newest_in_tx(tx, Some(version), false)
            .await?
            .pop();
        let request = Scoring::Request(Box::new(files));
        let Some(newest) = newest.filter(|check| answers(check, score)) else {
            return Ok(request);
        };
        let id = newest.id;
        let check = self.explained_check_in_tx(tx, newest).await?;
        let mut states = check.scorers.iter().map(|scorer| &scorer.state);
        Ok(if states.any(|state| *state == ScorerState::Waiting) {
            Scoring::Wait(id)
        } else {
            Scoring::Nothing
        })
    }

    /// A converted file and its original, when both are there. The original can be a held one.
    pub(super) async fn with_original_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Option<(Located, Located)>, VoomError> {
        let converted = self.file_version_in_tx(tx, version).await?;
        let asset = converted.file_asset_id;
        let mut original = converted.clone();
        while let Some(from) = original.produced_from_version_id {
            original = self.file_version_in_tx(tx, from).await?;
        }
        // Extracted audio is made from a file too, but is not a version of it.
        if original.id == version
            || original.file_asset_id != asset
            || converted.retired_at.is_some()
            || self.live_in_tx(tx, version).await?.is_empty()
        {
            return Ok(None);
        }
        let original = if self.live_in_tx(tx, original.id).await?.is_empty() {
            self.held_original_in_tx(tx, asset).await?
        } else {
            Some(self.current_file_in_tx(tx, original.id).await?)
        };
        let converted = self.current_file_in_tx(tx, version).await?;
        Ok(original.map(|original| (original, converted)))
    }

    /// Has a file of a run scored, and waits until that is done. There is no time limit: other work of
    /// the node can be first, and a worker that is missing can come back. That the scores are bad or
    /// could not be found is no error; the check tells it.
    pub(crate) async fn score_in_run(
        &self,
        job: JobId,
        version: FileVersionId,
        score: &CompiledScoreVideoOperation,
    ) -> Result<(), VoomError> {
        tokio::select! {
            scored = self.scored(job, version, score) => scored,
            ended = self.job_ended(job) => ended.and_then(|()| {
                Err(VoomError::UserCancellation(format!(
                    "job {job} ended before the file was scored; `voom quality score` does it"
                )))
            }),
        }
    }

    async fn scored(
        &self,
        job: JobId,
        version: FileVersionId,
        score: &CompiledScoreVideoOperation,
    ) -> Result<(), VoomError> {
        let mut was_told = false;
        let check = loop {
            match self.check_for_run(job, version, score).await? {
                Ok(None) => return Ok(()),
                Ok(Some(check)) => break check,
                Err(no_worker) => {
                    if !was_told {
                        tracing::warn!(%job, %version, %no_worker, "a file waits for its scores");
                        was_told = true;
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            }
        };
        self.wait_for_check(check, None).await
    }

    /// Waits until a check has ended. Its worker is missing since `gone_since`.
    async fn wait_for_check(
        &self,
        check: u64,
        mut gone_since: Option<Instant>,
    ) -> Result<(), VoomError> {
        loop {
            match self.finished_quality_check(check, &mut gone_since).await {
                // Its worker is still missing.
                Err(VoomError::Config(_)) => self.end_check_without_scorer(check).await?,
                finished => return finished.map(|_| ()),
            }
            gone_since = None;
        }
    }

    /// Ends a check whose scorer was removed since it was asked. A worker or node that is only away
    /// can come back, so it is waited for.
    async fn end_check_without_scorer(&self, check: u64) -> Result<(), VoomError> {
        let mut tx = begin_read_only(&self.pool, "check without a scorer").await?;
        let Some(record) = self.quality_checks().get_in_tx(&mut tx, check).await? else {
            return Ok(());
        };
        let Some(first) = record.scorers.first() else {
            return Ok(());
        };
        let ticket = self.tickets().get_in_tx(&mut tx, first.ticket_id).await?;
        let ticket = ticket.ok_or_else(|| {
            VoomError::database(format!("ticket {} of a check vanished", first.ticket_id))
        })?;
        let version = self
            .file_version_in_tx(&mut tx, record.file_version_id)
            .await?;
        drop(tx);
        let scorers: Vec<_> = record.scorers.into_iter().map(|s| s.scorer).collect();
        let require = record.limits.map(|limits| limits.require);
        let offered = self.scorers_of(checking_node(&ticket)?).await?;
        if let Some(reason) = offered.missing(&scorers, &require.unwrap_or_default()) {
            let mut tx = begin_read_then_write(&self.pool, "check without a scorer").await?;
            self.end_waiting_checks_in_tx(&mut tx, version.file_asset_id, &reason)
                .await?;
            commit_tx(tx).await?;
        }
        Ok(())
    }

    /// The check that has or gets the scores, or `None` when the file needs none. The inner error says
    /// that no running worker has a scorer now.
    pub(super) async fn check_for_run(
        &self,
        job: JobId,
        version: FileVersionId,
        score: &CompiledScoreVideoOperation,
    ) -> Result<Result<Option<u64>, VoomError>, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "score a file of a run").await?;
        let (original, finished) = match self.scoring_in_tx(&mut tx, version, score).await? {
            Scoring::Nothing => return Ok(Ok(None)),
            Scoring::Wait(check) => return Ok(Ok(Some(check))),
            Scoring::Request(files) => *files,
        };
        let root = finished.root;
        if let Some(away) = self.away_in_tx(&mut tx, root).await? {
            return Ok(Err(away));
        }
        let mut request = CheckRequest {
            original,
            finished,
            wanted: score.scorers(),
            job: Some(job),
            limits: limits(score),
        };
        self.add_earlier_limits_in_tx(&mut tx, &mut request).await?;
        let reason = match self.request_check_in_tx(&mut tx, &request).await {
            Ok(Ok(check)) => {
                commit_tx(tx).await?;
                return Ok(Ok(Some(check)));
            }
            Ok(Err(no_worker)) => {
                let node = self.owner_in_tx(&mut tx, root).await?;
                drop(tx);
                let require = request.limits.as_ref().map(|limits| &limits.require[..]);
                let scorers = self.scorers_of(node).await?;
                match scorers.missing(&request.wanted, require.unwrap_or_default()) {
                    Some(missing) => missing,
                    None => return Ok(Err(no_worker)),
                }
            }
            Err(
                error @ (VoomError::Config(_) | VoomError::Conflict(_) | VoomError::NotFound(_)),
            ) => {
                drop(tx);
                error.to_string()
            }
            Err(error) => return Err(error),
        };
        let mut tx = begin_read_then_write(&self.pool, "file that cannot be scored").await?;
        let check = self
            .create_check_in_tx(&mut tx, &request, Some(reason))
            .await?;
        if let Some(record) = self.quality_checks().get_in_tx(&mut tx, check).await? {
            self.settle_check_in_tx(&mut tx, record).await?;
        }
        commit_tx(tx).await?;
        Ok(Ok(Some(check)))
    }

    /// Why nothing can run on a root now, when its node is only away and can come back.
    async fn away_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
    ) -> Result<Option<VoomError>, VoomError> {
        let roots = self.libraries();
        let found = roots.effective_library_root_in_tx(tx, root).await?;
        let is_away = found.is_some_and(|root| {
            matches!(
                root.reason,
                RootAvailabilityReason::OwnerRegistered | RootAvailabilityReason::OwnerStale
            )
        });
        Ok(match self.owner_in_tx(tx, root).await {
            Err(error) if is_away => Some(error),
            _ => None,
        })
    }

    /// Lets a request without limits keep those of an earlier policy, so that the newest check still
    /// tells whether the file is good enough. The policy does not name the scorers for them, so when
    /// one is not there now, nothing waits for it: the earlier check keeps its verdict.
    async fn add_earlier_limits_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        request: &mut CheckRequest,
    ) -> Result<(), VoomError> {
        if request.limits.is_some() {
            return Ok(());
        }
        let version = request.finished.version.id;
        let Some((_, limits)) = self.limits_of_in_tx(tx, version).await? else {
            return Ok(());
        };
        let node = match self.owner_in_tx(tx, request.finished.root).await {
            Ok(node) => node,
            // The request says why.
            Err(VoomError::Config(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let offers = self.scorers_of_node_in_tx(tx, node).await?;
        let is_there = |limit: &QualityLimit| {
            let mut offered = offers.iter().flatten();
            offered.any(|scorer| scorer.name == limit.scorer)
        };
        if limits.require.iter().all(is_there) {
            let required = limits.require.iter().map(|limit| limit.scorer.clone());
            request.wanted.extend(required);
            request.limits = Some(limits);
        }
        Ok(())
    }
}

/// Whether a check has or will have what the statement asks for. The limits may be others: a changed
/// limit alone does not score a file again.
fn answers(check: &QualityCheckRecord, score: &CompiledScoreVideoOperation) -> bool {
    let has_limits = check.limits.is_some() || score.require.is_empty();
    let has = |wanted: &String| check.scorers.iter().any(|scorer| scorer.scorer == *wanted);
    has_limits && (check.failed.is_some() || score.scorers().iter().all(has))
}

impl NodeScorers {
    /// Why no worker of the node can score a file with all these scorers and limits.
    fn missing(&self, wanted: &[String], require: &[QualityLimit]) -> Option<String> {
        let node = self.node;
        if !self.has_workers {
            return Some(format!(
                "node {node} has no worker that scores quality, so the video cannot be scored after \
                 its conversion; add score_quality to the operations of its FFmpeg worker"
            ));
        }
        for name in wanted {
            let limits = || require.iter().filter(|limit| limit.scorer == *name);
            let offered = self.listed.iter().filter(|scorer| scorer.name == *name);
            let checked: Vec<_> = offered
                .map(|scorer| limits().try_for_each(|limit| limit.check(scorer)))
                .collect();
            if checked.iter().any(Result::is_ok) {
                continue;
            }
            if let Some(Err(problem)) = checked.first() {
                return Some(format!("node {node} cannot check a limit: {problem}"));
            }
            if !self.can_have_more {
                let names: Vec<_> = self.listed.iter().map(|s| s.name.as_str()).collect();
                return Some(format!(
                    "no worker of node {node} has scorer `{name}`, so the video cannot be scored \
                     after its conversion; it has: {}",
                    names.join(", ")
                ));
            }
        }
        None
    }
}

#[cfg(test)]
#[path = "quality_in_run_test.rs"]
pub(crate) mod tests;
