//! Identity repository capabilities — own `media_works`, `media_variants`, `file_assets`,
//! `file_versions`, `file_locations`, `identity_evidence`, and
//! `media_snapshots`. The ingest entry point is
//! `record_discovered_file_in_tx`; rename reconciliation is
//! `reconcile_rename_in_tx`. Both are documented in spec §8.7.
//!
//! `asset_bundles` / `asset_bundle_members` live in their own repo
//! (`SqliteBundleRepo`) because the membership UNIQUE constraint and the
//! variant scoping make the surface noticeably different.

mod assets;
mod evidence;
mod ingest;
mod locations;
mod snapshots;
mod vocab;
mod works;

pub use assets::*;
pub use evidence::{AcceptedPin, IdentityEvidence, NewIdentityEvidence};
pub use ingest::*;
pub use locations::*;
pub use snapshots::*;
pub(crate) use snapshots::{SnapshotDecode, row_to_media_snapshot};
pub use vocab::*;
pub use works::*;

#[cfg(any(test, feature = "test"))]
pub(crate) use evidence::{SELECT_IDENTITY_EVIDENCE_COLS, row_to_identity_evidence};

use super::Repository;
use super::common::i64_from_u64;
use crate::StorePool;
use crate::StoreTx;
use sqlx::SqlitePool;
use voom_core::{ProviderRelativeLocator, StorageRootId, VoomError};

#[derive(Debug, Clone)]
pub struct SqliteIdentityRepo {
    pool: SqlitePool,
}

impl SqliteIdentityRepo {
    #[must_use]
    pub fn new(pool: StorePool) -> Self {
        Self {
            pool: pool.into_inner(),
        }
    }

    #[cfg(any(test, feature = "test"))]
    pub(crate) fn pool_for_test(&self) -> &SqlitePool {
        &self.pool
    }

    /// Resolve the live location at one rooted address in the caller's transaction.
    ///
    /// # Errors
    /// Returns Database for query failures or malformed persisted location data.
    pub async fn find_live_file_location_at_in_tx(
        tx: &mut StoreTx<'_>,
        storage_root_id: StorageRootId,
        provider_relative_locator: &ProviderRelativeLocator,
    ) -> Result<Option<FileLocation>, VoomError> {
        let row = sqlx::query(
            "SELECT id, file_version_id, address_state, storage_root_id, \
                    provider_relative_locator, legacy_kind, legacy_locator, proof_kind, proof_value, \
                    observed_at, retired_at, retired_by_scan_session_id, epoch \
             FROM file_locations WHERE storage_root_id = ? AND provider_relative_locator = ? \
               AND address_state = 'rooted' AND retired_at IS NULL",
        )
        .bind(i64_from_u64(storage_root_id.0, "live location storage root")?)
        .bind(provider_relative_locator.as_str())
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("live rooted location lookup", error))?;
        row.as_ref().map(row_to_file_location).transpose()
    }
}

impl Repository for SqliteIdentityRepo {}

#[cfg(test)]
mod identity_test_support;
