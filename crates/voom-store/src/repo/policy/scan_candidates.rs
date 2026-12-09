//! Set-based reads that feed policy input-set construction and tool preflight.
//!
//! Each method answers for a whole set of file versions in one statement, so
//! the caller's query count does not grow with the number of versions (#1037).

use std::collections::HashMap;

use sqlx::Row;
use voom_core::{
    FileLocationId, FileVersionId, MediaSnapshotId, StorageRootId, VoomError, WorkerId,
};

use super::common::{i64_from_u64, map_row_err, parse_iso8601, serialize_json, u64_from_i64};
use super::policy_inputs::SqlitePolicyInputRepo;
use crate::repo::media::identity::MediaSnapshot;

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
             ORDER BY id ASC",
        )
        .bind(encode_version_ids(versions)?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("file_locations live rooted for versions", e))?;
        rows.iter().map(row_to_live_rooted_location).collect()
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
            .map(|row| row_to_snapshot(row).map(|s| (s.file_version_id, s)))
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

/// Duplicates `identity.rs::row_to_media_snapshot` to stay clear of the #1021
/// split of that file; fold the two together once it lands.
fn row_to_snapshot(row: &sqlx::sqlite::SqliteRow) -> Result<MediaSnapshot, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let version: i64 = row
        .try_get("file_version_id")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let probed_by: Option<i64> = row
        .try_get("probed_by")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let probed_at: String = row
        .try_get("probed_at")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let payload: String = row
        .try_get("payload")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let field = concat!(module_path!(), ": media_snapshots");
    Ok(MediaSnapshot {
        id: MediaSnapshotId(u64_from_i64(id, field)?),
        file_version_id: FileVersionId(u64_from_i64(version, field)?),
        probed_by: probed_by
            .map(|v| u64_from_i64(v, field).map(WorkerId))
            .transpose()?,
        probed_at: parse_iso8601(&probed_at)?,
        payload: serde_json::from_str(&payload)
            .map_err(|e| VoomError::database_context("parse media_snapshots.payload", e))?,
    })
}

#[cfg(test)]
#[path = "scan_candidates_test.rs"]
mod tests;
