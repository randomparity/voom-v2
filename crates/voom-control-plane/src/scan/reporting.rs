//! Read one snapshot per inventory report (ADR 0193).
use crate::{ControlPlane, cases::commit_tx};
use voom_core::{InventoryEntryId, StorageRootId, VoomError};
use voom_store::repo::scan::sessions::{InventoryCoverage, InventoryFilter, InventoryItem};
use voom_store::tx::begin_read_only;

impl ControlPlane {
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
}
