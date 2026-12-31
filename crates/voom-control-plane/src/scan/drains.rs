//! Root-scoped controls and bounded selection for ADR 0193.
use time::OffsetDateTime;
use voom_core::{InventoryEntryId, ScanScope, ScanSessionId, StorageRootId, VoomError};
use voom_store::repo::scan::sessions::{
    InventoryCoverage, InventoryDrain, InventoryFilter, InventoryItem, NewScanRequest,
    SqliteScanSessionRepo as Repo, VerificationLimits,
};
use voom_store::{
    StoreTx,
    tx::{begin_read_only, begin_read_then_write},
};

use super::RootBlockReason;
use crate::{ControlPlane, cases::commit_tx};

impl ControlPlane {
    pub async fn drain_inventory(
        &self,
        root: StorageRootId,
        inventory: ScanSessionId,
        budget: u64,
        seconds: u32,
    ) -> Result<InventoryDrain, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "select inventory").await?;
        let limits = VerificationLimits::new(root, budget, seconds, self.clock().now())?;
        let repo = self.scan_session_repo();
        let current = Repo::limits_in_tx(&mut tx, root).await?;
        let result = if let Some(previous) = repo.drain_in_tx(&mut tx, inventory).await? {
            if previous.storage_root_id != root
                || previous.original_budget != budget
                || current.as_ref().is_none_or(|l| l.window_seconds != seconds)
            {
                return Err(VoomError::Conflict(
                    "replay requires the original root, budget and window".into(),
                ));
            }
            previous
        } else {
            let latest = repo.latest_drain_in_tx(&mut tx, root).await?;
            if current
                .as_ref()
                .is_some_and(|l| l.budget_bytes != budget || l.window_seconds != seconds)
                || latest.is_some_and(|d| d.visited < d.total)
            {
                return Err(VoomError::Conflict(
                    "finish paging the existing selection and reuse the configured limits".into(),
                ));
            }
            let source = repo.get_in_tx(&mut tx, inventory).await?.ok_or_else(|| {
                VoomError::NotFound(format!("inventory session {inventory} not found"))
            })?;
            let effective = self
                .libraries()
                .effective_library_root_in_tx(&mut tx, root)
                .await?
                .ok_or_else(|| VoomError::NotFound(format!("library root {root} not found")))?;
            if source.storage_root_id != root
                || effective.root.root_epoch != source.root_epoch
                || effective.root.owner_node_id != Some(source.owner_node_id)
                || RootBlockReason::from_availability(effective.reason).is_some()
                || repo
                    .active_for_root_in_tx(&mut tx, root)
                    .await?
                    .is_some_and(|s| !matches!(s.scope, ScanScope::Verify(_)))
            {
                return Err(VoomError::Conflict(
                    "select an available root with current inventory after traversal".into(),
                ));
            }
            repo.capture_inventory_in_tx(&mut tx, &source, &limits)
                .await?
        };
        commit_tx(tx).await?;
        Ok(result)
    }

    pub async fn pause_inventory(
        &self,
        root: StorageRootId,
        paused: bool,
        budget: Option<u64>,
    ) -> Result<VerificationLimits, VoomError> {
        let mut tx = begin_read_then_write(&self.pool, "set inventory limits").await?;
        let mut limits = Repo::limits_in_tx(&mut tx, root)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("root {root} has no configured drain")))?;
        if let Some(cap) = budget {
            if paused || cap < limits.budget_bytes || i64::try_from(cap).is_err() {
                return Err(VoomError::Config(
                    "resume can only raise the current budget, up to i64::MAX".into(),
                ));
            }
            if cap > limits.budget_bytes {
                limits.reset();
                limits.budget_bytes = cap;
            }
        }
        limits.paused = paused;
        limits.save_in_tx(&mut tx).await?;
        commit_tx(tx).await?;
        Ok(limits)
    }

    pub async fn inventory_coverage(
        &self,
        root: StorageRootId,
    ) -> Result<InventoryCoverage, VoomError> {
        let mut tx = begin_read_only(&self.pool, "inventory coverage").await?;
        let result = self
            .scan_session_repo()
            .coverage_in_tx(&mut tx, root, self.clock().now())
            .await?;
        commit_tx(tx).await?;
        Ok(result)
    }

    pub async fn inventory_listing(
        &self,
        root: StorageRootId,
        after: Option<InventoryEntryId>,
        limit: u32,
        path: Option<&str>,
        state: Option<&str>,
    ) -> Result<Vec<InventoryItem>, VoomError> {
        let mut tx = begin_read_only(&self.pool, "inventory listing").await?;
        let result = self
            .scan_session_repo()
            .listing_in_tx(
                &mut tx,
                root,
                after,
                limit,
                InventoryFilter { path, state },
                self.clock().now(),
            )
            .await?;
        commit_tx(tx).await?;
        Ok(result)
    }

    pub(super) async fn select_page_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let repo = self.scan_session_repo();
        let Some(mut drain) = repo.latest_drain_in_tx(tx, root).await? else {
            return Err(VoomError::database("missing drain for configured root"));
        };
        if drain.visited == drain.total {
            return Ok(());
        }
        for (item, included) in repo.drain_page_in_tx(tx, &drain).await? {
            drain.cursor = Some(item.provider_relative_locator.clone());
            drain.visited += 1;
            if included {
                continue;
            }
            if item.membership_session_id != Some(drain.inventory_id) {
                drain.superseded += 1;
            } else if item.verified_at.is_some() {
                drain.verified += 1;
            } else {
                let input = NewScanRequest {
                    root,
                    scope: ScanScope::Verify(item.provider_relative_locator),
                    entry: Some(item.id),
                    revision: Some(drain.inventory_id),
                    walk: drain.walk_id,
                    idle: 600,
                };
                let (request, new) = repo.enqueue_in_tx(tx, &input).await?;
                Repo::set_priority_in_tx(tx, &request, new).await?;
                if new {
                    self.append_request_event_in_tx(tx, &request, now).await?;
                }
            }
        }
        drain.advance_in_tx(tx).await
    }
}
