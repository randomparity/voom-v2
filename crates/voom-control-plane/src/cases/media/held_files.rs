//! `voom original purge`: held files are deleted when their holding time is over, and what is known
//! about the space of storage roots (ADR 0185).

use std::collections::BTreeSet;

use serde::Serialize;
use time::{Duration, OffsetDateTime};
use voom_core::ids::OriginalSwapId;
use voom_core::{
    FileVersionId, NodeId, ProviderRelativeLocator, StorageRootId, VoomError, format_iso8601,
};
use voom_store::StoreTx;
use voom_store::repo::library::storage_space::{
    StorageSpace, record_storage_space_in_tx, storage_space_in_tx,
};
use voom_store::repo::media::original_swaps::{HeldFiles, OriginalSwap, OriginalSwapState};
use voom_store::tx::{begin_read_only, begin_read_then_write};
use voom_worker_protocol::{HeldFileDeletion, LocatedFile, OriginalSwapsOpenRequest};

use crate::ControlPlane;
use crate::artifact::commit::evaluate_commit_safety_gate;
use crate::cases::commit_tx;

/// An unchanged report is written again after this time.
const SPACE_REPORT_INTERVAL: Duration = Duration::minutes(1);
/// An agent does not report while it copies or reads a file.
const MAX_SPACE_REPORT_AGE: Duration = Duration::hours(1);

/// What the held files of a storage root need, and what is free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldStorage {
    pub storage_root: u64,
    /// How many days originals are held. Without it none is replaced and no held file is deleted.
    pub hold_originals_days: Option<u32>,
    pub held_bytes: u64,
    /// Absent until the agent of the owner node has reported it.
    pub total_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub reported_at: Option<String>,
}

/// A storage root with less than 5 % free space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LowStorage {
    pub(crate) root: StorageRootId,
    pub(crate) space: StorageSpace,
    pub(crate) held: HeldFiles,
    /// Whether files are being deleted there, or were since the report.
    pub(crate) is_being_freed: bool,
}

impl ControlPlane {
    /// Ask the agents to delete every held file whose holding time is over. One that was tried
    /// within `retry_after` is left out. Returns the replacements that are tried now. Whether a file
    /// can be deleted is decided when its turn comes; one that stays has the reason then.
    ///
    /// # Errors
    /// Returns database errors.
    pub async fn request_due_deletions(
        &self,
        retry_after: Duration,
    ) -> Result<Vec<OriginalSwapId>, VoomError> {
        let now = self.clock().now();
        let is_asked = |swap: &OriginalSwap| {
            swap.state == OriginalSwapState::Deleting || swap.deletion_requested
        };
        let is_wanted = |swap: &OriginalSwap| {
            is_asked(swap)
                || swap
                    .deletion_tried_at
                    .is_none_or(|tried| tried + retry_after <= now)
        };
        // A run asks often, and mostly there is nothing to write.
        let mut tx = begin_read_only(&self.pool, "due held files").await?;
        let mut due = self.original_swaps().due_in_tx(&mut tx, now).await?;
        drop(tx);
        due.retain(is_wanted);
        if due.iter().all(is_asked) {
            return Ok(due.iter().map(|swap| swap.id).collect());
        }
        let mut tx = begin_read_then_write(&self.pool, "delete held files").await?;
        let mut due = self.original_swaps().due_in_tx(&mut tx, now).await?;
        due.retain(is_wanted);
        for swap in due.iter_mut().filter(|swap| !is_asked(swap)) {
            swap.deletion_tried_at = Some(now);
            swap.deletion_requested = true;
            swap.reason = None;
            self.original_swaps().update_in_tx(&mut tx, swap).await?;
        }
        commit_tx(tx).await?;
        Ok(due.iter().map(|swap| swap.id).collect())
    }

    async fn why_not_deleted_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        swap: &OriginalSwap,
        now: OffsetDateTime,
    ) -> Result<Option<String>, VoomError> {
        let root = self.root_in_tx(tx, swap.storage_root_id).await?;
        let until = swap.held_until(root.hold_originals_days);
        if until.is_none_or(|until| until > now) {
            return Ok(Some(
                "the held file was not deleted: its holding time was changed and is not over"
                    .to_owned(),
            ));
        }
        let asset = swap.file_asset_id;
        let newest = self.original_swaps().latest_in_tx(tx, asset).await?;
        if let Some(newest) = newest.filter(|newest| newest.state.is_moving()) {
            return Ok(Some(format!(
                "the held file was not deleted: replacement {} is moving the files",
                newest.id
            )));
        }
        let checks = self.quality_checks();
        let original = swap.original_version_id;
        if let Some(check) = checks.waiting_for_original_in_tx(tx, original, now).await? {
            return Ok(Some(format!(
                "the held file was not deleted: quality check {check} still needs it"
            )));
        }
        let converted = swap.converted_version_id;
        if swap.undone_at.is_none()
            && let Some(check) = self.undecided_check_in_tx(tx, converted).await?
        {
            return Ok(Some(format!(
                "the held file was not deleted: the converted file did not pass quality check \
                 {check}; accept it with `voom quality accept`, or put the original back with \
                 `voom original undo`"
            )));
        }
        for version in [swap.original_version_id, swap.converted_version_id] {
            match evaluate_commit_safety_gate(self, tx, asset, version, now).await {
                Ok(_) => {}
                Err(VoomError::BlockedByUseLease(reason)) => {
                    return Ok(Some(format!("the held file was not deleted: {reason}")));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// The held file that the agent of `node` is to delete now. Until then its owner can change the
    /// holding time, lock the file or put it back, so all that is looked at here.
    pub(super) async fn next_deletion_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        node: NodeId,
    ) -> Result<Option<HeldFileDeletion>, VoomError> {
        let now = self.clock().now();
        let swaps = self.original_swaps();
        let swap = loop {
            let Some(mut swap) = swaps.deleting_for_owner_in_tx(tx, node).await? else {
                return Ok(None);
            };
            // The agent was stopped while it deleted this file.
            if swap.state == OriginalSwapState::Deleting {
                break swap;
            }
            let reason = self.why_not_deleted_in_tx(tx, &swap, now).await?;
            if reason.is_none() {
                break self
                    .start_moving_in_tx(tx, swap, OriginalSwapState::Deleting)
                    .await?;
            }
            swap.deletion_requested = false;
            swap.reason = reason;
            swaps.update_in_tx(tx, &swap).await?;
        };
        let kept = self.kept_file_in_tx(tx, &swap).await?;
        let (version, locator) = match swap.undone_at {
            None => (swap.original_version_id, swap.held_locator),
            Some(_) => (swap.converted_version_id, swap.undone_locator),
        };
        Ok(Some(HeldFileDeletion {
            swap_id: swap.id,
            epoch: swap.epoch,
            storage_root_id: swap.storage_root_id,
            held: LocatedFile {
                locator,
                file: self.swapped_file_in_tx(tx, version).await?,
            },
            kept,
        }))
    }

    /// The other file of a replacement, without which the held one is not deleted.
    async fn kept_file_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        swap: &OriginalSwap,
    ) -> Result<LocatedFile, VoomError> {
        let root = swap.storage_root_id;
        if swap.undone_at.is_none() {
            return self
                .known_file_in_tx(tx, swap.converted_version_id, root, &swap.title_locator)
                .await;
        }
        // The original can have been replaced again since it was put back.
        let newest = self
            .original_swaps()
            .latest_in_tx(tx, swap.file_asset_id)
            .await?
            .filter(OriginalSwap::is_replaced);
        match newest {
            Some(newest) if newest.state == OriginalSwapState::Held => Ok(LocatedFile {
                file: self
                    .swapped_file_in_tx(tx, newest.original_version_id)
                    .await?,
                locator: newest.held_locator,
            }),
            Some(newest) => {
                let version = newest.converted_version_id;
                self.known_file_in_tx(tx, version, root, &newest.title_locator)
                    .await
            }
            None => {
                let version = swap.original_version_id;
                self.known_file_in_tx(tx, version, root, &swap.original_locator)
                    .await
            }
        }
    }

    /// A version at `expected`, or where a scan found it since.
    async fn known_file_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
        root: StorageRootId,
        expected: &ProviderRelativeLocator,
    ) -> Result<LocatedFile, VoomError> {
        let mut locator = None;
        for location in self.live_in_tx(tx, version).await? {
            let (found_in, found) = location.rooted_address()?;
            if found_in == root && (locator.is_none() || found == expected) {
                locator = Some(found.clone());
            }
        }
        Ok(LocatedFile {
            locator: locator.unwrap_or_else(|| expected.clone()),
            file: self.swapped_file_in_tx(tx, version).await?,
        })
    }

    pub(super) async fn record_storage_space_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        request: &OriginalSwapsOpenRequest,
    ) -> Result<(), VoomError> {
        let now = self.clock().now();
        let owned = self
            .libraries()
            .list_owned_library_roots_in_tx(tx, request.node_id)
            .await?;
        for report in &request.storage {
            let root = report.storage_root_id;
            if !owned.iter().any(|owned| owned.id == root) {
                continue;
            }
            // The database has signed numbers.
            let limit = i64::MAX.unsigned_abs();
            let new = StorageSpace {
                total_bytes: report.total_bytes.min(limit),
                free_bytes: report.free_bytes.min(limit),
                reported_at: now,
            };
            if let Some(old) = storage_space_in_tx(tx, root).await? {
                let difference = old.free_bytes.abs_diff(new.free_bytes);
                let deleted = self.original_swaps().last_deletion_in_tx(tx, root).await?;
                if old.total_bytes == new.total_bytes
                    && difference < new.total_bytes / 1000
                    && now - old.reported_at < SPACE_REPORT_INTERVAL
                    && deleted.is_none_or(|deleted| deleted < old.reported_at)
                {
                    continue;
                }
            }
            record_storage_space_in_tx(tx, root, new).await?;
        }
        Ok(())
    }

    /// The first of these storage roots that has less than 5 % free space. One whose agent has not
    /// reported for an hour does not count, because nothing is known about it.
    pub(crate) async fn low_storage(
        &self,
        roots: &[StorageRootId],
    ) -> Result<Option<LowStorage>, VoomError> {
        let now = self.clock().now();
        let mut tx = begin_read_only(&self.pool, "low storage").await?;
        for &root in roots {
            let space = storage_space_in_tx(&mut tx, root).await?.filter(|space| {
                now - space.reported_at < MAX_SPACE_REPORT_AGE
                    && space.free_bytes < space.total_bytes / 20
            });
            let Some(space) = space else {
                continue;
            };
            let swaps = self.original_swaps();
            let held = swaps.held_in_root_in_tx(&mut tx, root).await?;
            let deleted = swaps.last_deletion_in_tx(&mut tx, root).await?;
            return Ok(Some(LowStorage {
                root,
                space,
                held,
                is_being_freed: held.deleting > 0
                    || deleted.is_some_and(|deleted| deleted >= space.reported_at),
            }));
        }
        Ok(None)
    }

    /// The storage roots that hold files or are allowed to.
    ///
    /// # Errors
    /// Returns database errors.
    pub async fn held_storage(&self) -> Result<Vec<HeldStorage>, VoomError> {
        let roots = self.libraries().list_library_roots(None).await?;
        let mut tx = begin_read_only(&self.pool, "held storage").await?;
        let mut storage = Vec::new();
        for root in roots {
            let held = self
                .original_swaps()
                .held_in_root_in_tx(&mut tx, root.id)
                .await?;
            if held.bytes == 0 && root.hold_originals_days.is_none() {
                continue;
            }
            let space = storage_space_in_tx(&mut tx, root.id).await?;
            storage.push(HeldStorage {
                storage_root: root.id.0,
                hold_originals_days: root.hold_originals_days,
                held_bytes: held.bytes,
                total_bytes: space.map(|space| space.total_bytes),
                free_bytes: space.map(|space| space.free_bytes),
                reported_at: space.map(|space| format_iso8601(space.reported_at)),
            });
        }
        Ok(storage)
    }

    /// The replacement of this version, when it is an original that is not at its place any more.
    pub(crate) async fn replacement_of_original(
        &self,
        version: FileVersionId,
    ) -> Result<Option<OriginalSwap>, VoomError> {
        let mut tx = begin_read_only(&self.pool, "replacement of an original").await?;
        let asset = self
            .file_version_in_tx(&mut tx, version)
            .await?
            .file_asset_id;
        let swap = self.original_swaps().latest_in_tx(&mut tx, asset).await?;
        Ok(swap.filter(|swap| swap.is_replaced() && swap.original_version_id == version))
    }

    /// The storage roots with the originals of these files, and those of them that do not hold
    /// replaced originals.
    pub(crate) async fn roots_of_originals(
        &self,
        versions: &BTreeSet<FileVersionId>,
    ) -> Result<OriginalRoots, VoomError> {
        let versions = versions.iter().copied().collect::<Vec<_>>();
        let mut tx = begin_read_only(&self.pool, "roots of originals").await?;
        let all = self
            .original_swaps()
            .roots_of_originals_in_tx(&mut tx, &versions)
            .await?;
        let mut without_holding = Vec::new();
        for &root in &all {
            let days = self.root_in_tx(&mut tx, root).await?.hold_originals_days;
            if days.is_none() {
                without_holding.push(root);
            }
        }
        Ok(OriginalRoots {
            all,
            without_holding,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OriginalRoots {
    pub(crate) all: Vec<StorageRootId>,
    pub(crate) without_holding: Vec<StorageRootId>,
}

#[cfg(test)]
#[path = "held_files_test.rs"]
mod tests;
