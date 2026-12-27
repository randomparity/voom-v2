//! Set-based reads that feed policy input-set construction and tool preflight.
//!
//! Each method answers for a whole set of file versions in one statement, so
//! the caller's query count does not grow with the number of versions (#1037).

use std::collections::HashMap;

use sqlx::Row;
use voom_core::{FileLocationId, FileVersionId, StorageRootId, VoomError};

use super::common::{i64_from_u64, map_row_err, serialize_json, u64_from_i64};
use super::policy_inputs::SqlitePolicyInputRepo;
use crate::repo::media::identity::{MediaSnapshot, SnapshotDecode, row_to_media_snapshot};

/// One live rooted `file_location`, reduced to the ids planning needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRootedLocation {
    pub file_version_id: FileVersionId,
    pub file_location_id: FileLocationId,
    pub storage_root_id: StorageRootId,
}

fn encode_version_ids(versions: &[FileVersionId]) -> Result<String, VoomError> {
    let ids = versions
        .iter()
        .map(|id| i64_from_u64(id.0, concat!(module_path!(), ": ", stringify!(id.0))))
        .collect::<Result<Vec<_>, _>>()?;
    serialize_json(&ids, "policy planning file version ids")
}

impl SqlitePolicyInputRepo {
    /// Live rooted locations for every version in `versions`, ordered by
    /// location id (the order `list_live_file_locations_by_version` yields per
    /// version). Versions without one are absent from the result.
    ///
    /// # Errors
    /// Returns Database for query failures or malformed persisted rows.
    pub async fn list_live_rooted_locations_for_versions(
        &self,
        versions: &[FileVersionId],
    ) -> Result<Vec<LiveRootedLocation>, VoomError> {
        if versions.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT id, file_version_id, storage_root_id, provider_relative_locator \
             FROM file_locations \
             WHERE retired_at IS NULL AND address_state = 'rooted' \
               AND file_version_id IN (SELECT value FROM json_each(?)) \
               AND NOT EXISTS (SELECT 1 FROM inventory_entries i WHERE i.withheld_location_id = file_locations.id) \
             ORDER BY id ASC",
        )
        .bind(encode_version_ids(versions)?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("file_locations live rooted for versions", e))?;
        rows.iter().map(row_to_live_rooted_location).collect()
    }

    /// Apply the same inventory exclusion for single-version policy selection.
    pub async fn inventory_withholds_location_in_tx(
        tx: &mut crate::StoreTx<'_>,
        id: FileLocationId,
    ) -> Result<bool, VoomError> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM inventory_entries WHERE withheld_location_id = ?)",
        )
        .bind(i64_from_u64(id.0, "file location ID")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("inventory location eligibility", e))
    }

    /// The highest-id media snapshot of each version in `versions` that has
    /// one, keyed by version.
    ///
    /// # Errors
    /// Returns Database for query failures or malformed persisted rows.
    pub async fn latest_media_snapshots_for_versions(
        &self,
        versions: &[FileVersionId],
    ) -> Result<HashMap<FileVersionId, MediaSnapshot>, VoomError> {
        if versions.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query(
            "SELECT s.id, s.file_version_id, s.probed_by, s.probed_at, s.payload \
             FROM media_snapshots s \
             WHERE s.file_version_id IN (SELECT value FROM json_each(?)) \
               AND s.id = (SELECT MAX(id) FROM media_snapshots \
                           WHERE file_version_id = s.file_version_id)",
        )
        .bind(encode_version_ids(versions)?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("media_snapshots latest for versions", e))?;
        rows.iter()
            .map(|row| {
                row_to_media_snapshot(row, SnapshotDecode::ScanCandidates)
                    .map(|s| (s.file_version_id, s))
            })
            .collect()
    }
}

fn row_to_live_rooted_location(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<LiveRootedLocation, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("file_locations", e))?;
    let version: i64 = row
        .try_get("file_version_id")
        .map_err(|e| map_row_err("file_locations", e))?;
    let root: Option<i64> = row
        .try_get("storage_root_id")
        .map_err(|e| map_row_err("file_locations", e))?;
    let locator: Option<String> = row
        .try_get("provider_relative_locator")
        .map_err(|e| map_row_err("file_locations", e))?;
    let (Some(root), Some(_)) = (root, locator) else {
        return Err(VoomError::database(format!(
            "file_location {id} is rooted but lacks a storage root or locator"
        )));
    };
    let field = concat!(module_path!(), ": file_locations");
    Ok(LiveRootedLocation {
        file_version_id: FileVersionId(u64_from_i64(version, field)?),
        file_location_id: FileLocationId(u64_from_i64(id, field)?),
        storage_root_id: StorageRootId(u64_from_i64(root, field)?),
    })
}

#[cfg(test)]
#[path = "scan_candidates_test.rs"]
mod tests;
