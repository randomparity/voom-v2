//! `voom original replace`, `undo` and `list` (ADR 0184). See `held_files` for deleting.
//!
//! The control plane decides whether files may be moved and records where they belong. The agent
//! of the node that owns them moves them and reports what became of it.

use std::path::PathBuf;

use secrecy::SecretString;
use serde::Serialize;
use time::OffsetDateTime;
use voom_core::ids::OriginalSwapId;
use voom_core::{
    FileAssetId, FileVersionId, JobId, NodeId, NodeIncarnationId, OperationKind,
    ProviderRelativeLocator, StorageRootId, TicketId, VoomError, format_iso8601,
};
use voom_store::StoreTx;
use voom_store::repo::execution::tickets::TicketState;
use voom_store::repo::library::library_roots::LibraryRoot;
use voom_store::repo::media::identity::{FileLocation, NewFileLocation, SqliteIdentityRepo};
use voom_store::repo::media::original_swaps::{NewOriginalSwap, OriginalSwap, OriginalSwapState};
use voom_store::tx::{begin_read_only, begin_read_then_write};
use voom_worker_protocol::{
    CheckFinishedFileResult, OriginalSwapAction, OriginalSwapReport, OriginalSwapReportOutcome,
    OriginalSwapResult, OriginalSwapTask, OriginalSwapsOpenOutcome, OriginalSwapsOpenRequest,
    StreamKind, SwappedFile,
};

use super::check_original::{Located, OriginalCheckRequested, stored_check, ticket_kind};
use super::explain::versions_at_path;
use crate::ControlPlane;
use crate::artifact::commit::evaluate_commit_safety_gate;
use crate::cases::commit_tx;
use crate::cases::execution::remote_execution::validate_remote_node_live;
use crate::operation_source::select_location_in_tx;
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;

/// What a request to replace an original started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplacementRequested {
    /// The converted file is checked first.
    /// [`ControlPlane::replace_checked_original`] continues with its record.
    Check(OriginalCheckRequested),
    /// An earlier replacement of this file goes on.
    Swap(OriginalSwapId),
}

/// A path and the storage root it is in.
pub type RootedPath = (String, StorageRootId);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OriginalSwapInfo {
    pub replacement: u64,
    pub state: &'static str,
    /// The files were left neither here nor there. None is lost.
    pub stuck: bool,
    /// The held file waits to be deleted. Until its turn comes it can be locked or put back.
    pub deletion_requested: bool,
    /// Why the files were left as they are.
    pub reason: Option<String>,
    pub original: PathBuf,
    pub held_original: PathBuf,
    /// Where the converted file is held since the original was put back. The states `deleting` and
    /// `deleted` speak of this file then, and otherwise of the original.
    pub held_converted: Option<PathBuf>,
    /// Where the converted file belongs after the replacement.
    pub title: PathBuf,
    pub original_size_bytes: u64,
    pub converted_size_bytes: u64,
    /// The record of the check that allowed the replacement.
    pub check_record: u64,
    pub requested_at: String,
    pub changed_at: String,
    /// Until when the original, or the converted file after an undo, is held at least. Absent when
    /// neither is held, or when originals of its library root are not replaced any more.
    pub held_until: Option<String>,
}

impl ControlPlane {
    /// Begin to replace an original by its converted file. `path` names either.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] when no such pair of files is there, [`VoomError::Config`]
    /// when originals of the library root are not to be replaced, [`VoomError::Conflict`] and
    /// [`VoomError::BlockedByUseLease`] when the files are in use, and database errors.
    pub async fn request_original_replacement(
        &self,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<ReplacementRequested, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "request replacement").await?;
        if let Some(swap) = self.latest_swap_at_path_in_tx(&mut tx, path, root).await?
            && (swap.state.is_moving() || swap.is_replaced())
        {
            if swap.is_replaced() {
                return Err(VoomError::Conflict(format!(
                    "the original of {path} was replaced already (replacement {})",
                    swap.id
                )));
            }
            if swap.state == OriginalSwapState::Undoing {
                return Err(VoomError::Conflict(format!(
                    "the original of {path} is being put back (replacement {})",
                    swap.id
                )));
            }
            if swap.stuck {
                self.require_replacing_allowed_in_tx(&mut tx, swap.storage_root_id)
                    .await?;
                self.require_swap_unused_in_tx(&mut tx, &swap).await?;
                self.start_moving_in_tx(&mut tx, swap.clone(), OriginalSwapState::Replacing)
                    .await?;
                commit_tx(tx).await?;
            }
            return Ok(ReplacementRequested::Swap(swap.id));
        }
        // A check takes long, so what would refuse the replacement anyway is found first.
        let (original, converted) = self
            .original_and_finished_in_tx(&mut tx, path, root, false)
            .await?;
        self.require_replaceable_in_tx(&mut tx, &original, &converted)
            .await?;
        drop(tx);
        self.request_original_check(path, root)
            .await
            .map(ReplacementRequested::Check)
    }

    /// Let the agent replace an original whose converted file passed the check `record`.
    ///
    /// # Errors
    /// Returns [`VoomError::Conflict`] when the check found a problem, and the errors of
    /// [`Self::request_original_replacement`].
    pub async fn replace_checked_original(&self, record: u64) -> Result<OriginalSwapId, VoomError> {
        let ticket = self
            .tickets()
            .get(TicketId(record))
            .await?
            .filter(|ticket| {
                ticket_kind(OperationKind::CheckFinishedFile).is_ok_and(|kind| ticket.kind == kind)
            })
            .ok_or_else(|| VoomError::NotFound(format!("record {record} is not a check")))?;
        let result = match (ticket.state, &ticket.result) {
            (TicketState::Succeeded, Some(result)) => stored_check(result)?,
            _ => {
                return Err(VoomError::Conflict(format!(
                    "the check {record} has not finished"
                )));
            }
        };
        if let Some(problem) = result.problems.first() {
            return Err(VoomError::Conflict(format!(
                "the converted file did not pass its check: {problem}"
            )));
        }
        let payload = WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload)
            .map_err(|error| VoomError::database_context("payload of a check", error))?;
        let version = |name: &str| {
            payload.rendered_payload[name]
                .as_u64()
                .map(FileVersionId)
                .ok_or_else(|| VoomError::database(format!("check {record} has no {name}")))
        };
        let (original, converted) = (
            version("original_file_version_id")?,
            version("source_file_version_id")?,
        );

        let mut tx = begin_read_then_write(&self.pool, "replace original").await?;
        let asset = self
            .file_version_in_tx(&mut tx, original)
            .await?
            .file_asset_id;
        // Two commands can wait for the same check.
        if let Some(swap) = self.original_swaps().latest_in_tx(&mut tx, asset).await?
            && (swap.state.is_moving() || swap.is_replaced())
        {
            if swap.check_ticket_id == ticket.id {
                return Ok(swap.id);
            }
            return Err(VoomError::Conflict(format!(
                "the original is being replaced or was replaced already (replacement {})",
                swap.id
            )));
        }
        let original = self.current_file_in_tx(&mut tx, original).await?;
        let converted = self.current_file_in_tx(&mut tx, converted).await?;
        let title = self
            .require_replaceable_in_tx(&mut tx, &original, &converted)
            .await?;
        if let Some(lost) = lost_tracks(&result)
            && !self
                .original_swaps()
                .was_remuxed_in_tx(&mut tx, converted.version.id)
                .await?
        {
            return Err(VoomError::Conflict(format!(
                "{lost}, and no step chose which tracks to keep"
            )));
        }
        let (storage_root_id, original_locator) = (original.root, &original.locator);
        let (converted_root_id, converted_locator) = (converted.root, &converted.locator);
        let new = NewOriginalSwap {
            file_asset_id: asset,
            original_version_id: original.version.id,
            converted_version_id: converted.version.id,
            check_ticket_id: ticket.id,
            storage_root_id,
            original_locator: original_locator.clone(),
            converted_root_id,
            converted_locator: converted_locator.clone(),
            title_locator: title,
        };
        let swap = self
            .original_swaps()
            .insert_in_tx(&mut tx, &new, self.clock().now())
            .await?;
        commit_tx(tx).await?;
        Ok(swap.id)
    }

    /// Let the agent put a held original back. `path` names any file of the replacement.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] when no original is held for the path,
    /// [`VoomError::Conflict`] when the original was deleted or another file is in the way,
    /// [`VoomError::Conflict`] and [`VoomError::BlockedByUseLease`] when the files are in use, and
    /// database errors.
    pub async fn request_original_undo(
        &self,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<OriginalSwapId, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "undo replacement").await?;
        let swap = self.swap_to_undo_in_tx(&mut tx, path, root).await?;
        if swap.state.is_moving() && !swap.stuck {
            if swap.state == OriginalSwapState::Undoing {
                return Ok(swap.id);
            }
            return Err(VoomError::Conflict(format!(
                "the original of {path} is being replaced (replacement {}); try again when that \
                 is done",
                swap.id
            )));
        }
        if swap.state == OriginalSwapState::Held {
            let versions = [swap.original_version_id, swap.converted_version_id];
            let title = (swap.storage_root_id, &swap.title_locator);
            if let Some(reason) = taken_by_other_in_tx(&mut tx, title, &versions).await? {
                return Err(VoomError::Conflict(format!(
                    "{reason}, where the converted file of replacement {} was; move it away, scan \
                     the library root and try again",
                    swap.id
                )));
            }
        }
        let reason = "the original was put back before the file was scored";
        self.end_waiting_checks_in_tx(&mut tx, swap.file_asset_id, reason)
            .await?;
        self.require_swap_unused_in_tx(&mut tx, &swap).await?;
        let id = swap.id;
        self.start_moving_in_tx(&mut tx, swap, OriginalSwapState::Undoing)
            .await?;
        commit_tx(tx).await?;
        Ok(id)
    }

    async fn swap_to_undo_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<OriginalSwap, VoomError> {
        let swap = self.latest_swap_at_path_in_tx(tx, path, root).await?;
        if let Some(swap) = swap.filter(|swap| swap.state.is_moving() || swap.is_replaced()) {
            let what = match swap.state {
                OriginalSwapState::Deleting => "is being deleted".to_owned(),
                OriginalSwapState::Deleted => {
                    format!("was deleted on {}", swap.changed_at.date())
                }
                _ => return Ok(swap),
            };
            return Err(VoomError::Conflict(format!(
                "the original of {path} {what}: its holding time was over (replacement {})",
                swap.id
            )));
        }
        // The path can have a new file, while the one that was there is held.
        for file in self
            .file_history()
            .files_at_path_in_tx(tx, path, root)
            .await?
        {
            let asset = self
                .file_version_in_tx(tx, file.file_version_id)
                .await?
                .file_asset_id;
            if let Some(swap) = self.original_swaps().latest_in_tx(tx, asset).await?
                && (swap.state.is_moving() || swap.state == OriginalSwapState::Held)
            {
                return Err(VoomError::Conflict(format!(
                    "a new file is at {path}, and replacement {} holds the original of the file \
                     that was there; move the new file away, scan the library root and try again",
                    swap.id
                )));
            }
        }
        Err(VoomError::NotFound(format!(
            "no original is held for {path}"
        )))
    }

    /// # Errors
    /// Returns [`VoomError::NotFound`] for an unknown replacement, and database errors.
    pub async fn original_swap(&self, id: OriginalSwapId) -> Result<OriginalSwapInfo, VoomError> {
        let mut tx = begin_read_only(&self.pool, "original swap").await?;
        let swap = self.original_swaps().get_in_tx(&mut tx, id).await?;
        let swap = swap.ok_or_else(|| VoomError::NotFound(format!("replacement {id}")))?;
        self.swap_info_in_tx(&mut tx, swap).await
    }

    /// Every replacement, oldest first.
    ///
    /// # Errors
    /// Returns database errors.
    pub async fn list_original_swaps(&self) -> Result<Vec<OriginalSwapInfo>, VoomError> {
        let mut tx = begin_read_only(&self.pool, "original swaps").await?;
        self.swap_infos_in_tx(&mut tx, None).await
    }

    /// The files of a job that have a converted file and an original that can still be replaced,
    /// also those whose replacement got stuck. The originals that were put back and are still there are
    /// named too, so that their refusal says why.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] for an unknown job, and database errors.
    pub async fn job_files_to_replace(&self, job: JobId) -> Result<Vec<RootedPath>, VoomError> {
        let mut tx = begin_read_only(&self.pool, "files to replace").await?;
        let mut files = Vec::new();
        for asset in self.files_of_job_in_tx(&mut tx, job).await? {
            let mut file = self.file_to_replace_in_tx(&mut tx, asset, None).await?;
            if file.is_none()
                && let Some(swap) = self.original_swaps().latest_in_tx(&mut tx, asset).await?
                && swap.undone_at.is_some()
                && let Ok(location) =
                    select_location_in_tx(self, &mut tx, swap.original_version_id).await
            {
                let (root, locator) = location.rooted_address()?;
                file = Some(self.path_in_tx(&mut tx, root, locator).await?);
            }
            files.extend(file);
        }
        Ok(files)
    }

    /// A path of the file, when it has a converted file and an original that can still be replaced.
    /// With `made_by_run`, the converted file must be one of these.
    pub(super) async fn file_to_replace_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
        made_by_run: Option<&[FileVersionId]>,
    ) -> Result<Option<RootedPath>, VoomError> {
        let is_wanted = |version| made_by_run.is_none_or(|made| made.contains(&version));
        match self.original_swaps().latest_in_tx(tx, asset).await? {
            Some(swap) if swap.state.is_moving() && is_wanted(swap.converted_version_id) => {
                let root = swap.storage_root_id;
                return self
                    .path_in_tx(tx, root, &swap.original_locator)
                    .await
                    .map(Some);
            }
            Some(swap) if swap.is_replaced() || swap.state.is_moving() => return Ok(None),
            _ => {}
        }
        let versions = self
            .identity()
            .list_file_versions_by_asset_in_tx(tx, asset)
            .await?;
        let converted = versions.iter().rev().find(|version| {
            version.retired_at.is_none() && version.produced_from_version_id.is_some()
        });
        let Some(converted) = converted.filter(|version| is_wanted(version.id)) else {
            return Ok(None);
        };
        // A file that is no longer there is left out.
        let Ok(location) = select_location_in_tx(self, tx, converted.id).await else {
            return Ok(None);
        };
        let (root, locator) = location.rooted_address()?;
        self.path_in_tx(tx, root, locator).await.map(Some)
    }

    /// The files of a job whose original is held or whose replacement got stuck.
    ///
    /// # Errors
    /// Returns [`VoomError::NotFound`] for an unknown job, and database errors.
    pub async fn job_files_to_undo(&self, job: JobId) -> Result<Vec<RootedPath>, VoomError> {
        let mut tx = begin_read_only(&self.pool, "files to put back").await?;
        let mut files = Vec::new();
        for asset in self.files_of_job_in_tx(&mut tx, job).await? {
            if let Some(swap) = self.original_swaps().latest_in_tx(&mut tx, asset).await?
                && (swap.state.is_moving() || swap.state == OriginalSwapState::Held)
            {
                let root = swap.storage_root_id;
                files.push(
                    self.path_in_tx(&mut tx, root, &swap.original_locator)
                        .await?,
                );
            }
        }
        Ok(files)
    }

    /// The files that a node's agent is to move, or to delete when there is nothing to move.
    ///
    /// # Errors
    /// Returns an authentication error, and database errors.
    pub async fn remote_open_original_swaps(
        &self,
        token: &SecretString,
        request: &OriginalSwapsOpenRequest,
    ) -> Result<OriginalSwapsOpenOutcome, VoomError> {
        let mut tx = self
            .begin_swap_tx(
                "open original swaps",
                token,
                request.node_id,
                request.incarnation_id,
            )
            .await?;
        self.record_storage_space_in_tx(&mut tx, request).await?;
        let open = self
            .original_swaps()
            .moving_for_owner_in_tx(&mut tx, request.node_id)
            .await?;
        let mut swaps = Vec::with_capacity(open.len());
        for swap in open {
            swaps.push(self.swap_task_in_tx(&mut tx, swap).await?);
        }
        let deletion = if swaps.is_empty() {
            self.next_deletion_in_tx(&mut tx, request.node_id).await?
        } else {
            None
        };
        commit_tx(tx).await?;
        Ok(OriginalSwapsOpenOutcome { swaps, deletion })
    }

    /// Record what an agent did. A report for something that is no longer asked for changes
    /// nothing, so an agent can repeat it.
    ///
    /// # Errors
    /// Returns an authentication error, [`VoomError::NotFound`] for an unknown replacement,
    /// [`VoomError::Conflict`] when another node owns the files, and database errors.
    pub async fn remote_report_original_swap(
        &self,
        token: &SecretString,
        id: OriginalSwapId,
        report: OriginalSwapReport,
    ) -> Result<OriginalSwapReportOutcome, VoomError> {
        let mut tx = self
            .begin_swap_tx(
                "report original swap",
                token,
                report.node_id,
                report.incarnation_id,
            )
            .await?;
        let swap = self.original_swaps().get_in_tx(&mut tx, id).await?;
        let mut swap = swap.ok_or_else(|| VoomError::NotFound(format!("replacement {id}")))?;
        let root = self.root_in_tx(&mut tx, swap.storage_root_id).await?;
        if root.owner_node_id != Some(report.node_id) {
            return Err(VoomError::Conflict(format!(
                "node {} does not own the files of replacement {id}",
                report.node_id
            )));
        }
        let outcome = OriginalSwapReportOutcome { swap_id: id };
        let is_deleting = swap.state == OriginalSwapState::Deleting;
        if swap.epoch != report.epoch || !(swap.state.is_moving() || is_deleting) || swap.stuck {
            return Ok(outcome);
        }
        let now = self.clock().now();
        let was_held = swap.held_at.is_some();
        (swap.state, swap.stuck, swap.reason) = match (swap.state, report.result) {
            (OriginalSwapState::Deleting, OriginalSwapResult::Done) => {
                (OriginalSwapState::Deleted, false, None)
            }
            (
                OriginalSwapState::Deleting,
                OriginalSwapResult::Unchanged(reason) | OriginalSwapResult::Stuck(reason),
            ) => {
                let state = match swap.undone_at {
                    None => OriginalSwapState::Held,
                    Some(_) => OriginalSwapState::Undone,
                };
                (state, false, Some(reason))
            }
            (state, OriginalSwapResult::Stuck(reason)) => (state, true, Some(reason)),
            (OriginalSwapState::Replacing, OriginalSwapResult::Unchanged(reason)) => {
                (OriginalSwapState::Refused, false, Some(reason))
            }
            (_, OriginalSwapResult::Unchanged(reason)) if was_held => {
                (OriginalSwapState::Held, false, Some(reason))
            }
            // The replacement that was to be undone had got stuck, and it still is.
            (_, OriginalSwapResult::Unchanged(reason)) => {
                (OriginalSwapState::Replacing, true, Some(reason))
            }
            (OriginalSwapState::Replacing, OriginalSwapResult::Done) => {
                let failure = self.record_replaced_in_tx(&mut tx, &swap, now).await?;
                match failure {
                    None => {
                        swap.held_at = Some(now);
                        (OriginalSwapState::Held, false, None)
                    }
                    Some(reason) => (OriginalSwapState::Replacing, true, Some(reason)),
                }
            }
            (_, OriginalSwapResult::Done) => {
                let failure = self.record_undone_in_tx(&mut tx, &swap, now).await?;
                match failure {
                    None => {
                        swap.undone_at = Some(now);
                        (OriginalSwapState::Undone, false, None)
                    }
                    Some(reason) => (OriginalSwapState::Undoing, true, Some(reason)),
                }
            }
        };
        swap.changed_at = now;
        self.original_swaps().update_in_tx(&mut tx, &swap).await?;
        self.commit_and_wake(tx).await?;
        Ok(outcome)
    }

    /// The original is held and the converted file is at its title. Returns why that cannot be
    /// recorded.
    async fn record_replaced_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        swap: &OriginalSwap,
        now: OffsetDateTime,
    ) -> Result<Option<String>, VoomError> {
        let title = (swap.storage_root_id, &swap.title_locator);
        let versions = [swap.original_version_id, swap.converted_version_id];
        if let Some(reason) = taken_by_other_in_tx(tx, title, &versions).await? {
            return Ok(Some(reason));
        }
        let original = (swap.storage_root_id, &swap.original_locator);
        for location in self.live_in_tx(tx, swap.original_version_id).await? {
            if location.rooted_address()? == original {
                self.identity()
                    .retire_file_location_in_tx(tx, location.id, now, location.epoch)
                    .await?;
            }
        }
        let converted = (swap.converted_root_id, &swap.converted_locator);
        let mut moved = false;
        for location in self.live_in_tx(tx, swap.converted_version_id).await? {
            if location.rooted_address()? == converted {
                let (root, locator) = (title.0, title.1.clone());
                self.identity()
                    .update_file_location_address_in_tx(
                        tx,
                        location.id,
                        location.epoch,
                        root,
                        locator,
                        now,
                    )
                    .await?;
                moved = true;
            }
        }
        if !moved {
            self.add_location_in_tx(tx, swap.converted_version_id, title, now)
                .await?;
        }
        Ok(None)
    }

    /// The original is back at its place and the converted file is not at its title. Returns why
    /// that cannot be recorded.
    async fn record_undone_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        swap: &OriginalSwap,
        now: OffsetDateTime,
    ) -> Result<Option<String>, VoomError> {
        let original = (swap.storage_root_id, &swap.original_locator);
        let versions = [swap.original_version_id, swap.converted_version_id];
        if let Some(reason) = taken_by_other_in_tx(tx, original, &versions).await? {
            return Ok(Some(reason));
        }
        self.retire_conversions_in_tx(tx, swap.original_version_id, swap.file_asset_id, now)
            .await?;
        let known = self.live_in_tx(tx, swap.original_version_id).await?;
        if known.is_empty() {
            self.add_location_in_tx(tx, swap.original_version_id, original, now)
                .await?;
        }
        Ok(None)
    }

    /// The newest version that is not retired is the one that later runs work on. Every step of the
    /// conversion made one, and a later run may have converted the converted file again. A file that
    /// stays in the output folder is no longer known, so the next scan can take it in as a new one.
    pub(super) async fn retire_conversions_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        original: FileVersionId,
        asset: FileAssetId,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let history = self.file_history();
        let made = history.versions_in_tx(tx, &[original], true).await?;
        for record in made {
            let version = self.file_version_in_tx(tx, record.id).await?;
            // Extracted audio is made from the file too, but is a file of its own.
            if version.file_asset_id != asset || version.id == original {
                continue;
            }
            self.issues()
                .resolve_low_quality_in_tx(tx, version.id, now)
                .await?;
            for location in self.live_in_tx(tx, version.id).await? {
                self.identity()
                    .retire_file_location_in_tx(tx, location.id, now, location.epoch)
                    .await?;
            }
            if version.retired_at.is_none() {
                self.identity()
                    .retire_file_version_in_tx(tx, version.id, now, version.epoch)
                    .await?;
            }
        }
        Ok(())
    }

    async fn add_location_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
        (root, locator): (StorageRootId, &ProviderRelativeLocator),
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let location = NewFileLocation {
            file_version_id: version,
            storage_root_id: root,
            provider_relative_locator: locator.clone(),
            proof: None,
            observed_at: now,
        };
        self.identity()
            .create_file_location_in_tx(tx, location)
            .await
            .map(|_| ())
    }

    pub(super) async fn live_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Vec<FileLocation>, VoomError> {
        let identity = self.identity();
        let mut live = Vec::new();
        for id in identity
            .list_live_file_locations_by_version_in_tx(tx, version)
            .await?
        {
            live.extend(identity.get_file_location_in_tx(tx, id).await?);
        }
        Ok(live)
    }

    /// Refuses a replacement for everything that is known without reading the files. Returns where
    /// the converted file belongs.
    async fn require_replaceable_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        original: &Located,
        converted: &Located,
    ) -> Result<ProviderRelativeLocator, VoomError> {
        let (root_id, original_locator) = (original.root, &original.locator);
        let (converted_root, converted_locator) = (converted.root, &converted.locator);
        self.require_replacing_allowed_in_tx(tx, root_id).await?;
        let swaps = self.original_swaps();
        if !swaps
            .is_result_of_job_in_tx(tx, converted.version.id)
            .await?
        {
            return Err(VoomError::Conflict(format!(
                "{} is not a finished file: the job that made it did not get through all phases \
                 of its policy",
                converted.path
            )));
        }
        self.require_good_quality_in_tx(tx, converted).await?;
        let asset = original.version.file_asset_id;
        let versions = [original.version.id, converted.version.id];
        let reason = "the original was replaced before the file was scored; score it again";
        Box::pin(self.end_waiting_checks_in_tx(tx, asset, reason)).await?;
        self.require_unused_in_tx(tx, asset, &versions, [root_id, converted_root])
            .await?;
        let title = title_for(original_locator, converted_locator)?;
        if let Some(reason) = taken_by_other_in_tx(tx, (root_id, &title), &versions).await? {
            return Err(VoomError::Conflict(reason));
        }
        Ok(title)
    }

    async fn require_replacing_allowed_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: StorageRootId,
    ) -> Result<(), VoomError> {
        let root = self.root_in_tx(tx, id).await?;
        if root.hold_originals_days.is_some() {
            return Ok(());
        }
        Err(originals_are_not_replaced(id))
    }

    async fn require_swap_unused_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        swap: &OriginalSwap,
    ) -> Result<(), VoomError> {
        let versions = [swap.original_version_id, swap.converted_version_id];
        let roots = [swap.storage_root_id, swap.converted_root_id];
        self.require_unused_in_tx(tx, swap.file_asset_id, &versions, roots)
            .await
    }

    async fn require_unused_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
        versions: &[FileVersionId],
        roots: [StorageRootId; 2],
    ) -> Result<(), VoomError> {
        if self.owner_in_tx(tx, roots[0]).await? != self.owner_in_tx(tx, roots[1]).await? {
            return Err(VoomError::Config(format!(
                "library roots {} and {} belong to different nodes, so no node can move files \
                 between them",
                roots[0], roots[1]
            )));
        }
        for root in roots {
            let scan = self
                .scan_session_repo()
                .active_for_root_in_tx(tx, root)
                .await?;
            if let Some(scan) = scan {
                return Err(VoomError::Conflict(format!(
                    "library root {root} is being scanned (scan session {}); try again when that \
                     is done",
                    scan.id
                )));
            }
        }
        let swaps = self.original_swaps();
        if let Some(work) = swaps.work_on_file_in_tx(tx, asset).await? {
            return Err(VoomError::Conflict(format!(
                "{work} still works on this file; try again when that is done"
            )));
        }
        let now = self.clock().now();
        for version in versions {
            evaluate_commit_safety_gate(self, tx, asset, *version, now).await?;
        }
        Ok(())
    }

    pub(super) async fn start_moving_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        mut swap: OriginalSwap,
        state: OriginalSwapState,
    ) -> Result<OriginalSwap, VoomError> {
        swap.state = state;
        swap.stuck = false;
        swap.reason = None;
        swap.deletion_requested = false;
        swap.epoch += 1;
        swap.changed_at = self.clock().now();
        self.original_swaps().update_in_tx(tx, &swap).await?;
        Ok(swap)
    }

    /// The newest replacement of the file at `path`, or of a file that was there when none is now.
    async fn latest_swap_at_path_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<Option<OriginalSwap>, VoomError> {
        let mut found = self
            .file_history()
            .files_at_path_in_tx(tx, path, root)
            .await?;
        if found.iter().any(|file| file.is_there) {
            found.retain(|file| file.is_there);
        }
        let mut latest: Option<OriginalSwap> = None;
        for version in versions_at_path(path, &found)? {
            let asset = self.file_version_in_tx(tx, version).await?.file_asset_id;
            let swap = self.original_swaps().latest_in_tx(tx, asset).await?;
            latest = latest.into_iter().chain(swap).max_by_key(|swap| swap.id);
        }
        Ok(latest)
    }

    pub(super) async fn current_file_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: FileVersionId,
    ) -> Result<Located, VoomError> {
        let version = self.file_version_in_tx(tx, id).await?;
        let location = select_location_in_tx(self, tx, id).await?;
        let (root, locator) = location.rooted_address()?;
        let (path, _) = self.path_in_tx(tx, root, locator).await?;
        Located::new(version, &location, path)
    }

    pub(super) async fn files_of_job_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        job: JobId,
    ) -> Result<Vec<FileAssetId>, VoomError> {
        if self.jobs().get_in_tx(tx, job).await?.is_none() {
            return Err(VoomError::NotFound(format!("job {job}")));
        }
        self.original_swaps().files_of_job_in_tx(tx, job).await
    }

    pub(super) async fn root_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: StorageRootId,
    ) -> Result<LibraryRoot, VoomError> {
        self.libraries()
            .effective_library_root_in_tx(tx, id)
            .await?
            .map(|root| root.root)
            .ok_or_else(|| VoomError::NotFound(format!("library root {id}")))
    }

    pub(super) async fn path_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        locator: &ProviderRelativeLocator,
    ) -> Result<RootedPath, VoomError> {
        let folder = self.root_in_tx(tx, root).await?.provider_locator;
        let folder = folder.as_str().trim_end_matches('/');
        Ok((format!("{folder}/{}", locator.as_str()), root))
    }

    async fn begin_swap_tx(
        &self,
        context: &'static str,
        token: &SecretString,
        node: NodeId,
        incarnation: NodeIncarnationId,
    ) -> Result<StoreTx<'static>, VoomError> {
        let mut tx = self
            .begin_authenticated_remote_tx(context, node, token)
            .await?;
        let auth = self
            .require_remote_incarnation_fence_in_tx(&mut tx, node, token, incarnation, None)
            .await?;
        validate_remote_node_live(&auth, node, self.clock().now(), false)?;
        Ok(tx)
    }

    async fn swap_task_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        swap: OriginalSwap,
    ) -> Result<OriginalSwapTask, VoomError> {
        Ok(OriginalSwapTask {
            swap_id: swap.id,
            epoch: swap.epoch,
            action: match swap.state {
                OriginalSwapState::Undoing => OriginalSwapAction::Undo,
                _ => OriginalSwapAction::Replace,
            },
            storage_root_id: swap.storage_root_id,
            original: self
                .swapped_file_in_tx(tx, swap.original_version_id)
                .await?,
            original_locator: swap.original_locator,
            held_locator: swap.held_locator,
            converted: self
                .swapped_file_in_tx(tx, swap.converted_version_id)
                .await?,
            converted_root_id: swap.converted_root_id,
            converted_locator: swap.converted_locator,
            title_locator: swap.title_locator,
            undone_locator: swap.undone_locator,
        })
    }

    pub(super) async fn swapped_file_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<SwappedFile, VoomError> {
        let version = self.file_version_in_tx(tx, version).await?;
        Ok(SwappedFile {
            size_bytes: version.size_bytes,
            content_hash: version.content_hash,
        })
    }

    /// The replacements of these files, or of all files, oldest first.
    pub(super) async fn swap_infos_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        assets: Option<&[FileAssetId]>,
    ) -> Result<Vec<OriginalSwapInfo>, VoomError> {
        let mut infos = Vec::new();
        for swap in self.original_swaps().list_in_tx(tx, assets).await? {
            infos.push(self.swap_info_in_tx(tx, swap).await?);
        }
        Ok(infos)
    }

    async fn swap_info_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        swap: OriginalSwap,
    ) -> Result<OriginalSwapInfo, VoomError> {
        let root = self.root_in_tx(tx, swap.storage_root_id).await?;
        let folder = PathBuf::from(root.provider_locator.as_str());
        let held_until = swap
            .held_until(root.hold_originals_days)
            .map(format_iso8601);
        let original = self
            .file_version_in_tx(tx, swap.original_version_id)
            .await?;
        let converted = self
            .file_version_in_tx(tx, swap.converted_version_id)
            .await?;
        Ok(OriginalSwapInfo {
            replacement: swap.id.0,
            state: swap.state.as_str(),
            stuck: swap.stuck,
            deletion_requested: swap.deletion_requested,
            reason: swap.reason,
            original: folder.join(swap.original_locator.as_str()),
            held_original: folder.join(swap.held_locator.as_str()),
            held_converted: swap
                .undone_at
                .map(|_| folder.join(swap.undone_locator.as_str())),
            title: folder.join(swap.title_locator.as_str()),
            original_size_bytes: original.size_bytes,
            converted_size_bytes: converted.size_bytes,
            check_record: swap.check_ticket_id.0,
            requested_at: format_iso8601(swap.requested_at),
            changed_at: format_iso8601(swap.changed_at),
            held_until,
        })
    }
}

/// The original's address with the file name extension of the converted file.
fn title_for(
    original: &ProviderRelativeLocator,
    converted: &ProviderRelativeLocator,
) -> Result<ProviderRelativeLocator, VoomError> {
    let extension = PathBuf::from(converted.as_str());
    let title = match extension.extension() {
        Some(extension) => PathBuf::from(original.as_str()).with_extension(extension),
        None => PathBuf::from(original.as_str()),
    };
    ProviderRelativeLocator::new(title.to_string_lossy().into_owned())
}

/// Why a file that is none of `versions` stands in the way at an address.
async fn taken_by_other_in_tx(
    tx: &mut StoreTx<'_>,
    (root, locator): (StorageRootId, &ProviderRelativeLocator),
    versions: &[FileVersionId],
) -> Result<Option<String>, VoomError> {
    let found = SqliteIdentityRepo::find_live_file_location_at_in_tx(tx, root, locator).await?;
    Ok(found
        .filter(|location| !versions.contains(&location.file_version_id))
        .map(|_| {
            format!(
                "another file is already at {} in library root {root}",
                locator.as_str()
            )
        }))
}

/// Says when the converted file has fewer audio or subtitle tracks than its original.
fn lost_tracks(check: &CheckFinishedFileResult) -> Option<String> {
    let (original, finished) = (check.original.as_ref()?, check.finished.as_ref()?);
    [
        (StreamKind::Audio, "audio"),
        (StreamKind::Subtitle, "subtitle"),
    ]
    .into_iter()
    .find_map(|(kind, name)| {
        let count = |streams: &[voom_worker_protocol::StreamContent]| {
            streams.iter().filter(|stream| stream.kind == kind).count()
        };
        let (old, new) = (count(&original.streams), count(&finished.streams));
        (new < old)
            .then(|| format!("the converted file has {new} {name} tracks, the original has {old}"))
    })
}

pub(crate) fn originals_are_not_replaced(root: StorageRootId) -> VoomError {
    VoomError::Config(format!(
        "originals of library root {root} are not replaced; `voom library root update --root-id \
         {root} --hold-originals-days` allows it and holds every replaced original for 30 days, or \
         for the number of days you add"
    ))
}

#[cfg(test)]
#[path = "original_swaps_test.rs"]
pub(crate) mod tests;
