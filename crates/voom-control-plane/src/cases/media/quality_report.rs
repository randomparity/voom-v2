//! `voom quality report`: the scores of a run with pictures of the weakest scenes (ADR 0189).
//!
//! The `FFmpeg` worker of the node that owns the files takes the pictures, with a ticket for each scene
//! because of the size of a result. The pictures stay in the tickets, so the next report has them
//! at once.

use std::collections::BTreeMap;
use std::time::Instant;

use voom_core::quality_score::QualityVerdict;
use voom_core::{
    FailureClass, FileAssetId, FileVersionId, JobId, NodeId, OperationKind, PROTOCOL_VERSION,
    TicketId, VoomError,
};
use voom_store::StoreTx;
use voom_store::repo::execution::tickets::{Ticket, TicketState};
use voom_store::tx::{begin_read_only, begin_read_then_write};
use voom_worker_protocol::{MediaDispatch, MediaTakePicturesDispatch, TakePicturesResult};

use super::check_original::{Comparison, checking_node, ticket_kind, worker_result};
use super::score_quality::{
    POLL_INTERVAL, QualityCheck, ScoredScene, ScorerState, WAIT_FOR_WORKER, misses,
};
use crate::ControlPlane;
use crate::cases::commit_tx;
use crate::workflow::plan::artifact_access_resolution::{
    AccessResolutionError, resolve_artifact_access,
};
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;

const OPERATION: OperationKind = OperationKind::TakePictures;
/// Each has two pictures of at most 30 kB in the page.
const MOST_SCENES: usize = 3;

#[derive(Debug, Clone, PartialEq)]
pub struct QualityReport {
    /// By path.
    pub files: Vec<ReportedFile>,
    /// How many files of the job have no converted file that is still there.
    pub not_converted: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReportedFile {
    pub path: String,
    pub original_bytes: u64,
    pub converted_bytes: u64,
    /// The newest one. Absent when the file was not scored.
    pub check: Option<QualityCheck>,
    /// A few of the weakest, those of a missed limit first.
    pub scenes: Vec<ReportedScene>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReportedScene {
    pub scorer: String,
    pub scene: ScoredScene,
    /// Or why there are none.
    pub pictures: Result<TakePicturesResult, String>,
}

/// What was asked for one scene: a ticket, or why there is none.
type Requested = Result<TicketId, String>;

/// Why no worker can start a waiting ticket now.
enum Stopped {
    /// Its node or worker is not running, but can come back.
    Away(String),
    Gone(String),
}

impl ControlPlane {
    /// The scores of all converted files of a job, with pictures of their weakest scenes. Waits until
    /// the pictures are taken; other work of the node can be first. A picture that cannot be taken is
    /// no error; the scene says why.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] for an unknown job, and database errors.
    pub async fn quality_report(&self, job: JobId) -> Result<QualityReport, VoomError> {
        let mut tx = begin_read_only(&self.pool, "quality report").await?;
        let assets = self.files_of_job_in_tx(&mut tx, job).await?;
        let mut found = Vec::new();
        for asset in &assets {
            found.extend(self.reported_file_in_tx(&mut tx, *asset).await?);
        }
        drop(tx);
        found.sort_by(|(_, a), (_, b)| a.path.cmp(&b.path));
        let not_converted = assets.len() - found.len();
        // All requests first, so that the node can work on several at the same time.
        let mut requested = Vec::new();
        for (version, file) in &found {
            requested.push(self.request_pictures(*version, &file.scenes).await?);
        }
        let mut worker_gone_since = BTreeMap::new();
        let mut files = Vec::with_capacity(found.len());
        for ((_, mut file), tickets) in found.into_iter().zip(requested) {
            for (scene, ticket) in file.scenes.iter_mut().zip(tickets) {
                scene.pictures = match ticket {
                    Ok(ticket) => self.taken_pictures(ticket, &mut worker_gone_since).await?,
                    Err(reason) => Err(reason),
                };
            }
            files.push(file);
        }
        Ok(QualityReport {
            files,
            not_converted,
        })
    }

    async fn reported_file_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
    ) -> Result<Option<(FileVersionId, ReportedFile)>, VoomError> {
        let Some((id, (path, _))) = self.converted_in_tx(tx, asset).await? else {
            return Ok(None);
        };
        let converted = self.file_version_in_tx(tx, id).await?;
        let mut original = converted.clone();
        while let Some(from) = original.produced_from_version_id {
            original = self.file_version_in_tx(tx, from).await?;
        }
        // Extracted audio is made from a file too, but is not a version of it.
        if original.file_asset_id != asset {
            return Ok(None);
        }
        let check = match self.shown_check_in_tx(tx, id).await? {
            Some(check) => Some(self.explained_check_in_tx(tx, check).await?),
            None => None,
        };
        let file = ReportedFile {
            path,
            original_bytes: original.size_bytes,
            converted_bytes: converted.size_bytes,
            scenes: check.as_ref().map(weakest_scenes).unwrap_or_default(),
            check,
        };
        Ok(Some((id, file)))
    }

    /// One answer for each scene. Pictures that were taken before are used again, also when the files or
    /// the node are gone.
    async fn request_pictures(
        &self,
        version: FileVersionId,
        scenes: &[ReportedScene],
    ) -> Result<Vec<Requested>, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "request pictures").await?;
        let kind = ticket_kind(OPERATION)?;
        let mut earlier = Vec::with_capacity(scenes.len());
        let mut missing = Vec::new();
        for ReportedScene { scene, .. } in scenes {
            let at_ms = scene.middle_ms();
            let tickets = self.tickets();
            let found = tickets.at_moment_in_tx(&mut tx, &kind, version, at_ms);
            let mut found = found.await?;
            if let Some(ticket) = found
                && self
                    .end_dead_ticket_in_tx(&mut tx, ticket, false)
                    .await?
                    .is_some()
            {
                found = None;
            }
            if found.is_none() {
                missing.push(at_ms);
            }
            earlier.push(found);
        }
        let requested: Vec<Requested> = if missing.is_empty() {
            Vec::new()
        } else {
            match self
                .request_pictures_in_tx(&mut tx, version, &missing)
                .await
            {
                Ok(tickets) => tickets.into_iter().map(Ok).collect(),
                Err(
                    error
                    @ (VoomError::Config(_) | VoomError::Conflict(_) | VoomError::NotFound(_)),
                ) => vec![Err(error.to_string()); missing.len()],
                Err(error) => return Err(error),
            }
        };
        commit_tx(tx).await?;
        let mut requested = requested.into_iter();
        let answers = earlier.into_iter();
        Ok(answers
            .filter_map(|ticket| ticket.map(Ok).or_else(|| requested.next()))
            .collect())
    }

    async fn request_pictures_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
        moments: &[u64],
    ) -> Result<Vec<TicketId>, VoomError> {
        let files = self.with_original_in_tx(tx, version).await?;
        let (original, finished) = files
            .ok_or_else(|| VoomError::NotFound("the original is no longer there".to_owned()))?;
        self.require_no_move_in_tx(tx, &finished).await?;
        let owner = self.owner_of_both_in_tx(tx, &original, &finished).await?;
        self.require_worker_in_tx(tx, owner, OPERATION).await?;
        let changes = self.picture_changes_in_tx(tx, &original, &finished).await?;
        let mut tickets = Vec::with_capacity(moments.len());
        for at_ms in moments {
            let dispatch = MediaDispatch::TakePictures(MediaTakePicturesDispatch {
                schema: PROTOCOL_VERSION,
                source: finished.source(),
                source_bytes: finished.version.size_bytes,
                original: original.source(),
                original_bytes: original.version.size_bytes,
                changes,
                at_ms: *at_ms,
            });
            let work = Comparison {
                operation: OPERATION,
                name: "quality-pictures",
                owner,
                original: &original,
                finished: &finished,
            };
            tickets.push(self.ticket_to_compare_in_tx(tx, work, dispatch).await?);
        }
        Ok(tickets)
    }

    async fn why_stopped_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: &Ticket,
    ) -> Result<Option<Stopped>, VoomError> {
        let node = checking_node(ticket)?;
        if self.nodes().is_retired_in_tx(tx, node).await? {
            let reason = format!("node {node}, which had the files, was retired");
            return Ok(Some(Stopped::Gone(reason)));
        }
        let payload =
            WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload.clone())
                .map_err(|error| VoomError::database_context("ticket for pictures", error))?;
        let files = payload.declared_artifact_access.ok_or_else(|| {
            VoomError::database(format!("ticket {} for pictures names no files", ticket.id))
        })?;
        match resolve_artifact_access(&mut tx.conn(), &files).await {
            Ok(found) if u64::try_from(found.owner_node_id) == Ok(node.0) => {}
            Ok(_) => {
                let reason = format!("the files no longer belong to node {node}");
                return Ok(Some(Stopped::Gone(reason)));
            }
            Err(failure) => match failure.error {
                error @ AccessResolutionError::DatabaseError(_) => {
                    return Err(VoomError::database_context("files of a ticket", error));
                }
                // No agent of the node runs. Below is what to do about it.
                AccessResolutionError::NoActiveIncarnation { owner_node_id }
                    if u64::try_from(owner_node_id) == Ok(node.0) => {}
                error => {
                    let reason = format!("the files cannot be read any more: {error}");
                    return Ok(Some(Stopped::Gone(reason)));
                }
            },
        }
        match self.require_worker_in_tx(tx, node, OPERATION).await {
            Ok(()) => Ok(None),
            Err(VoomError::Config(reason)) => Ok(Some(Stopped::Away(reason))),
            Err(error) => Err(error),
        }
    }

    /// Ends a waiting ticket that cannot start, and says why. Otherwise it would be found, and waited
    /// for, by each later report. With `is_overdue`, also one whose worker can come back.
    async fn end_dead_ticket_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: TicketId,
        is_overdue: bool,
    ) -> Result<Option<String>, VoomError> {
        let found = self.tickets().get_in_tx(tx, ticket).await?;
        let Some(found) = found.filter(|ticket| ticket.state == TicketState::Ready) else {
            return Ok(None);
        };
        let reason = match self.why_stopped_in_tx(tx, &found).await? {
            Some(Stopped::Gone(reason)) => reason,
            Some(Stopped::Away(reason)) if is_overdue => reason,
            _ => return Ok(None),
        };
        let class = FailureClass::ArtifactUnavailable;
        self.end_waiting_ticket_in_tx(tx, &found, class, &reason)
            .await?;
        Ok(Some(reason))
    }

    /// Waits for the pictures of one scene. The inner error says why there are none. A worker that
    /// starts again is missing for a while, so each node is waited for once. Then the ticket is ended.
    async fn taken_pictures(
        &self,
        ticket: TicketId,
        gone_since: &mut BTreeMap<NodeId, Instant>,
    ) -> Result<Result<TakePicturesResult, String>, VoomError> {
        loop {
            let mut tx = begin_read_only(&self.pool, "pictures of a scene").await?;
            let found = self.tickets().get_in_tx(&mut tx, ticket).await?;
            let found =
                found.ok_or_else(|| VoomError::database(format!("ticket {ticket} vanished")))?;
            match found.state {
                TicketState::Succeeded => {
                    let result = found.result.unwrap_or_default();
                    return Ok(worker_result(&result)
                        .map_err(|error| format!("the pictures cannot be read: {error}")));
                }
                TicketState::Failed => {
                    return self.why_failed_in_tx(&mut tx, ticket).await.map(Err);
                }
                TicketState::Ready => {
                    let node = checking_node(&found)?;
                    let can_end = match self.why_stopped_in_tx(&mut tx, &found).await? {
                        None => {
                            gone_since.remove(&node);
                            false
                        }
                        Some(Stopped::Away(_)) => {
                            let since = gone_since.entry(node).or_insert_with(Instant::now);
                            since.elapsed() >= WAIT_FOR_WORKER
                        }
                        Some(Stopped::Gone(_)) => true,
                    };
                    if can_end {
                        drop(tx);
                        let mut tx = begin_read_then_write(&self.pool, "end pictures").await?;
                        let is_overdue = gone_since
                            .get(&node)
                            .is_some_and(|since| since.elapsed() >= WAIT_FOR_WORKER);
                        let ended = self
                            .end_dead_ticket_in_tx(&mut tx, ticket, is_overdue)
                            .await?;
                        commit_tx(tx).await?;
                        if let Some(reason) = ended {
                            return Ok(Err(reason));
                        }
                        continue;
                    }
                }
                TicketState::Pending | TicketState::Leased => {}
            }
            drop(tx);
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

/// The weakest scene of each measure, then the next ones. A scene that was already chosen for another
/// measure is left out.
fn weakest_scenes(check: &QualityCheck) -> Vec<ReportedScene> {
    let missed = misses(&check.limits, check).scorers;
    let is_good = |scorer: &str| {
        !missed
            .iter()
            .any(|(name, verdict)| name == scorer && *verdict == QualityVerdict::Low)
    };
    let mut lists: BTreeMap<(bool, &str, &str), Vec<&ScoredScene>> = BTreeMap::new();
    for outcome in &check.scorers {
        let ScorerState::Scored { weakest_scenes, .. } = &outcome.state else {
            continue;
        };
        let scorer = outcome.scorer.as_str();
        for scene in weakest_scenes {
            let list = (is_good(scorer), scorer, scene.measure.as_str());
            lists.entry(list).or_default().push(scene);
        }
    }
    let longest = lists.values().map(Vec::len).max().unwrap_or(0);
    let by_rank = (0..longest).flat_map(|rank| {
        let of_rank = lists.iter();
        of_rank.filter_map(move |((_, scorer, _), scenes)| Some((*scorer, *scenes.get(rank)?)))
    });
    let mut chosen: Vec<ReportedScene> = Vec::new();
    for (scorer, scene) in by_rank {
        let end = |scene: &ScoredScene| scene.start_ms.saturating_add(scene.length_ms);
        let is_new = chosen
            .iter()
            .all(|other| other.scene.start_ms >= end(scene) || end(&other.scene) <= scene.start_ms);
        if is_new && chosen.len() < MOST_SCENES {
            chosen.push(ReportedScene {
                scorer: scorer.to_owned(),
                scene: scene.clone(),
                pictures: Err("no picture was asked for".to_owned()),
            });
        }
    }
    chosen
}

#[cfg(test)]
#[path = "quality_report_test.rs"]
mod tests;
