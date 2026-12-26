//! Hardlink inode facts captured at scan time (`scan_file_facts`, #249).
//!
//! One row per ingested local `file_locations` row, recording the physical
//! object's `(dev, ino)` and link count. Two local locations sharing a
//! `(dev, ino)` are hardlinks to one physical file, or its old and new name; the
//! scan-persist layer uses [`find_linked_location_in_tx`] to resolve such a file to the
//! already-ingested `file_version` instead of minting a second asset. `(dev,
//! ino)` is the physical-object key; the content has to match as well, because
//! filesystems recycle inode numbers.

use crate::StoreTx;
use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{
    FileAssetId, FileLocationId, FileVersionId, ProviderRelativeLocator, StorageRootId, VoomError,
};

use super::super::common::{i64_from_u64, iso8601, u64_from_i64};
use super::artifact_commit_intents::consult_artifact_intent_lock_in_tx;
use super::original_swaps::{consult_original_swap_in_tx, replacement_with_held_original_in_tx};
use super::use_leases::LeaseScope;

/// A prior local location that shares a `(dev, ino)` and the content with a
/// discovered candidate — a hardlink or a moved file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanFactMatch {
    pub file_location_id: FileLocationId,
    pub file_version_id: FileVersionId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedAddressMatch {
    pub file_asset_id: FileAssetId,
    pub file_location_id: FileLocationId,
    /// The epoch of the location.
    pub epoch: u64,
    pub file_version_id: FileVersionId,
    pub content_hash: String,
    pub size_bytes: u64,
}

/// Find the live file identity currently occupying one exact rooted address.
pub async fn find_live_scanned_address_in_tx(
    tx: &mut StoreTx<'_>,
    storage_root_id: StorageRootId,
    provider_relative_locator: &ProviderRelativeLocator,
) -> Result<Option<ScannedAddressMatch>, VoomError> {
    let row = sqlx::query(
        "SELECT fv.file_asset_id, fl.id AS file_location_id, fl.epoch, fl.file_version_id, \
                fv.content_hash, fv.size_bytes \
         FROM file_locations fl \
         JOIN file_versions fv ON fv.id = fl.file_version_id \
         WHERE fl.storage_root_id = ? AND fl.provider_relative_locator = ? \
           AND fl.address_state = 'rooted' AND fl.retired_at IS NULL \
           AND fv.retired_at IS NULL",
    )
    .bind(i64_from_u64(storage_root_id.0, "scan storage root id")?)
    .bind(provider_relative_locator.as_str())
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("scan rooted-address lookup", error))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let file_asset_id: i64 = row
        .try_get("file_asset_id")
        .map_err(|error| VoomError::database_context("scan address asset id", error))?;
    let file_location_id: i64 = row
        .try_get("file_location_id")
        .map_err(|error| VoomError::database_context("scan address location id", error))?;
    let epoch: i64 = row
        .try_get("epoch")
        .map_err(|error| VoomError::database_context("scan address location epoch", error))?;
    let file_version_id: i64 = row
        .try_get("file_version_id")
        .map_err(|error| VoomError::database_context("scan address version id", error))?;
    let content_hash: String = row
        .try_get("content_hash")
        .map_err(|error| VoomError::database_context("scan address content hash", error))?;
    let size_bytes: i64 = row
        .try_get("size_bytes")
        .map_err(|error| VoomError::database_context("scan address size bytes", error))?;
    Ok(Some(ScannedAddressMatch {
        file_asset_id: FileAssetId(u64_from_i64(file_asset_id, "scan address asset id")?),
        file_location_id: FileLocationId(u64_from_i64(
            file_location_id,
            "scan address location id",
        )?),
        epoch: u64_from_i64(epoch, "scan address location epoch")?,
        file_version_id: FileVersionId(u64_from_i64(file_version_id, "scan address version id")?),
        content_hash,
        size_bytes: u64_from_i64(size_bytes, "scan address size bytes")?,
    }))
}

/// Why the record of a file whose bytes changed has to stay for now: a delivery takes this file or
/// its content as input, the file is being replaced or put back, or its original is still held.
pub async fn changed_file_in_use_in_tx(
    tx: &mut StoreTx<'_>,
    file: &ScannedAddressMatch,
) -> Result<Option<String>, VoomError> {
    let location = LeaseScope::Location(file.file_location_id);
    for scope in [location, LeaseScope::Version(file.file_version_id)] {
        if let Some(reason) = consult_artifact_intent_lock_in_tx(tx, &scope).await? {
            return Ok(Some(reason));
        }
    }
    if let Some(reason) = consult_original_swap_in_tx(tx, &location).await? {
        return Ok(Some(reason));
    }
    let held = replacement_with_held_original_in_tx(tx, file.file_version_id).await?;
    Ok(held.map(|swap| format!("replacement {} still holds its original", swap.id)))
}

/// Record the inode facts for one ingested local `file_location`. `dev`/`ino`
/// are stored as the signed reinterpretation of the OS-reported `u64`
/// identifiers (lossless).
pub async fn record_scan_fact_in_tx(
    tx: &mut StoreTx<'_>,
    file_location_id: FileLocationId,
    dev: u64,
    ino: u64,
    nlink: u64,
    observed_at: OffsetDateTime,
) -> Result<(), VoomError> {
    let ts = iso8601(observed_at)?;
    sqlx::query(
        "INSERT INTO scan_file_facts (file_location_id, dev, ino, nlink, observed_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(i64_from_u64(
        file_location_id.0,
        concat!(module_path!(), ": ", stringify!(file_location_id.0)),
    )?)
    .bind(i64_from_u64(
        dev,
        concat!(module_path!(), ": ", stringify!(dev)),
    )?)
    .bind(i64_from_u64(
        ino,
        concat!(module_path!(), ": ", stringify!(ino)),
    )?)
    .bind(i64_from_u64(
        nlink,
        concat!(module_path!(), ": ", stringify!(nlink)),
    )?)
    .bind(&ts)
    .execute(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("scan_file_facts insert", e))?;
    Ok(())
}

/// Find the local `file_location` that shares this `(dev, ino)` and content — another name
/// of the same physical file, or the one it was moved from. Links of a file that was edited in place keep the old content until the
/// scan comes to them, so they do not match. `provider_relative_locator` is the
/// candidate's own address; excluding a live location there leaves same-location re-scans to
/// the normal ingest path. A byte-identical copy on a different inode does not match either.
///
/// The earliest live location comes first. Without one, the location that was retired last
/// counts if a scan retired it because other bytes were there. A file is deleted if a completed
/// scan did not see it (`retired_by_scan_session_id`), then or later under another name. An
/// original that VOOM replaced is held or deleted.
pub async fn find_linked_location_in_tx(
    tx: &mut StoreTx<'_>,
    dev: u64,
    ino: u64,
    storage_root_id: StorageRootId,
    provider_relative_locator: &ProviderRelativeLocator,
    (content_hash, size_bytes): (&str, u64),
) -> Result<Option<ScanFactMatch>, VoomError> {
    let row = sqlx::query(
        "SELECT sff.file_location_id, fl.file_version_id \
         FROM scan_file_facts sff \
         JOIN file_locations fl ON fl.id = sff.file_location_id \
         JOIN file_versions fv ON fv.id = fl.file_version_id \
         JOIN library_roots existing_root ON existing_root.id = fl.storage_root_id \
         JOIN library_roots candidate_root ON candidate_root.id = ? \
         WHERE sff.dev = ? AND sff.ino = ? \
           AND (fl.retired_at IS NOT NULL \
                OR fl.storage_root_id != ? OR fl.provider_relative_locator != ?) \
           AND existing_root.owner_node_id = candidate_root.owner_node_id \
           AND (fl.retired_at IS NULL \
                OR (NOT EXISTS (SELECT 1 FROM file_locations gone \
                                WHERE gone.file_version_id = fv.id \
                                  AND gone.retired_by_scan_session_id IS NOT NULL \
                                  AND gone.retired_at >= fl.retired_at) \
                    AND NOT EXISTS (SELECT 1 FROM original_swaps s \
                                    WHERE s.original_version_id = fv.id \
                                      AND s.state != 'refused' AND s.undone_at IS NULL))) \
           AND fl.address_state = 'rooted' \
         AND fv.retired_at IS NULL \
           AND fv.content_hash = ? AND fv.size_bytes = ? \
         ORDER BY fl.retired_at IS NOT NULL, fl.retired_at DESC, \
                  iif(fl.retired_at IS NULL, fl.id, -fl.id) \
         LIMIT 1",
    )
    .bind(i64_from_u64(
        storage_root_id.0,
        "candidate storage root id",
    )?)
    .bind(i64_from_u64(
        dev,
        concat!(module_path!(), ": ", stringify!(dev)),
    )?)
    .bind(i64_from_u64(
        ino,
        concat!(module_path!(), ": ", stringify!(ino)),
    )?)
    .bind(i64_from_u64(
        storage_root_id.0,
        "candidate storage root id",
    )?)
    .bind(provider_relative_locator.as_str())
    .bind(content_hash)
    .bind(i64_from_u64(size_bytes, "candidate size bytes")?)
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("scan_file_facts hardlink lookup", e))?;

    let Some(row) = row else {
        return Ok(None);
    };
    let file_location_id: i64 = row
        .try_get("file_location_id")
        .map_err(|e| VoomError::database_context("scan_file_facts location id", e))?;
    let file_version_id: i64 = row
        .try_get("file_version_id")
        .map_err(|e| VoomError::database_context("scan_file_facts version id", e))?;
    Ok(Some(ScanFactMatch {
        file_location_id: FileLocationId(u64_from_i64(
            file_location_id,
            concat!(module_path!(), ": ", stringify!(file_location_id)),
        )?),
        file_version_id: FileVersionId(u64_from_i64(
            file_version_id,
            concat!(module_path!(), ": ", stringify!(file_version_id)),
        )?),
    }))
}

#[cfg(test)]
#[path = "scan_facts_test.rs"]
mod tests;
