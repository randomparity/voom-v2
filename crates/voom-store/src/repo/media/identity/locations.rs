use super::super::Repository;
use super::super::common::{
    i64_from_u64, iso8601, map_row_err, parse_iso8601, serialize_json, u64_from_i64,
};
use super::{LocationProof, SqliteIdentityRepo};
use async_trait::async_trait;
use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{
    FileAssetId, FileLocationId, FileVersionId, ProviderRelativeLocator, ScanSessionId,
    StorageRootId, VoomError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFileLocation {
    pub file_version_id: FileVersionId,
    pub storage_root_id: StorageRootId,
    pub provider_relative_locator: ProviderRelativeLocator,
    pub proof: Option<LocationProof>,
    pub observed_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileLocationAddress {
    Rooted {
        storage_root_id: StorageRootId,
        provider_relative_locator: ProviderRelativeLocator,
    },
    UnassignedLegacy {
        legacy_kind: String,
        legacy_locator: String,
    },
}

#[derive(Debug, Clone)]
pub struct FileLocation {
    pub id: FileLocationId,
    pub file_version_id: FileVersionId,
    pub address: FileLocationAddress,
    pub proof_kind: Option<String>,
    pub proof_value: Option<String>,
    pub observed_at: OffsetDateTime,
    pub retired_at: Option<OffsetDateTime>,
    pub retired_by_scan_session_id: Option<ScanSessionId>,
    pub epoch: u64,
}

impl FileLocation {
    /// Return the typed usable address, rejecting quarantined migration rows.
    pub fn rooted_address(&self) -> Result<(StorageRootId, &ProviderRelativeLocator), VoomError> {
        match &self.address {
            FileLocationAddress::Rooted {
                storage_root_id,
                provider_relative_locator,
            } => Ok((*storage_root_id, provider_relative_locator)),
            FileLocationAddress::UnassignedLegacy { .. } => Err(VoomError::Config(format!(
                "file_location {} is quarantined legacy data and has no usable rooted address",
                self.id
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveChainTipLocation {
    pub location_id: FileLocationId,
    pub file_asset_id: FileAssetId,
    pub storage_root_id: StorageRootId,
    pub provider_relative_locator: ProviderRelativeLocator,
    pub epoch: u64,
}

#[async_trait]
pub trait FileLocationRepo: Repository {
    async fn create_file_location_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewFileLocation,
    ) -> Result<FileLocation, VoomError>;
    async fn get_file_location(
        &self,
        id: FileLocationId,
    ) -> Result<Option<FileLocation>, VoomError>;
    /// In-tx getter — see `get_file_version_in_tx` for rationale.
    async fn get_file_location_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileLocationId,
    ) -> Result<Option<FileLocation>, VoomError>;
    async fn list_file_locations_by_version(
        &self,
        version_id: FileVersionId,
    ) -> Result<Vec<FileLocation>, VoomError>;
    async fn list_live_file_locations_by_version(
        &self,
        version_id: FileVersionId,
    ) -> Result<Vec<FileLocation>, VoomError>;
    async fn live_local_chain_tips(
        &self,
        location_ids: &[FileLocationId],
    ) -> Result<Vec<LiveChainTipLocation>, VoomError>;
    /// In-tx variant of `list_live_file_locations_by_version`.
    /// Required by the commit-safety-gate closure walker (commit 4 /
    /// Phase A): the walker runs inside an IMMEDIATE tx and must see
    /// writes from the same tx, which the pool-reading variant
    /// cannot do (sqlx-on-SQLite isolates pool reads from open
    /// transactions). Returns IDs only — the closure walker folds
    /// them into a `BTreeSet<FileLocationId>` and does not consume
    /// the full row body.
    async fn list_live_file_locations_by_version_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        version_id: FileVersionId,
    ) -> Result<Vec<FileLocationId>, VoomError>;
    async fn retire_file_location_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileLocationId,
        retired_at: OffsetDateTime,
        expected_epoch: u64,
    ) -> Result<FileLocation, VoomError>;
    /// Update a live file location's rooted address in place under an epoch
    /// guard, bumping its epoch and `observed_at`.
    ///
    /// Returns `Conflict` when the row is missing, already retired, or its
    /// `expected_epoch` is stale.
    async fn update_file_location_address_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileLocationId,
        expected_epoch: u64,
        storage_root_id: StorageRootId,
        provider_relative_locator: ProviderRelativeLocator,
        observed_at: OffsetDateTime,
    ) -> Result<FileLocation, VoomError>;
}

#[async_trait]
impl FileLocationRepo for SqliteIdentityRepo {
    async fn create_file_location_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewFileLocation,
    ) -> Result<FileLocation, VoomError> {
        let id = insert_file_location(
            tx,
            input.file_version_id,
            input.storage_root_id,
            &input.provider_relative_locator,
            input.proof.as_ref(),
            input.observed_at,
        )
        .await?;
        get_file_location_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("file_locations post-insert get vanished: {id}"))
        })
    }

    async fn get_file_location(
        &self,
        id: FileLocationId,
    ) -> Result<Option<FileLocation>, VoomError> {
        let row = sqlx::query(SELECT_FILE_LOCATION_COLS)
            .bind(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| VoomError::database_context("file_locations get", e))?;
        row.as_ref().map(row_to_file_location).transpose()
    }

    async fn get_file_location_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileLocationId,
    ) -> Result<Option<FileLocation>, VoomError> {
        get_file_location_in_tx(tx, id).await
    }

    async fn list_file_locations_by_version(
        &self,
        version_id: FileVersionId,
    ) -> Result<Vec<FileLocation>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, file_version_id, address_state, storage_root_id, \
                    provider_relative_locator, legacy_kind, legacy_locator, \
                    proof_kind, proof_value, \
                    observed_at, retired_at, retired_by_scan_session_id, epoch \
             FROM file_locations WHERE file_version_id = ? ORDER BY id ASC",
        )
        .bind(i64_from_u64(
            version_id.0,
            concat!(module_path!(), ": ", stringify!(version_id.0)),
        )?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("file_locations list", e))?;
        rows.iter().map(row_to_file_location).collect()
    }

    async fn list_live_file_locations_by_version(
        &self,
        version_id: FileVersionId,
    ) -> Result<Vec<FileLocation>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, file_version_id, address_state, storage_root_id, \
                    provider_relative_locator, legacy_kind, legacy_locator, \
                    proof_kind, proof_value, \
                    observed_at, retired_at, retired_by_scan_session_id, epoch \
             FROM file_locations WHERE file_version_id = ? AND retired_at IS NULL \
             ORDER BY id ASC",
        )
        .bind(i64_from_u64(
            version_id.0,
            concat!(module_path!(), ": ", stringify!(version_id.0)),
        )?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("file_locations list live", e))?;
        rows.iter().map(row_to_file_location).collect()
    }

    async fn live_local_chain_tips(
        &self,
        location_ids: &[FileLocationId],
    ) -> Result<Vec<LiveChainTipLocation>, VoomError> {
        if location_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = location_ids
            .iter()
            .map(|id| {
                i64::try_from(id.0).map_err(|error| {
                    VoomError::database_context("live chain tip location id", error)
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let ids = serialize_json(&ids, "live chain tip location ids")?;
        let rows: Vec<(i64, i64, i64, String, i64)> = sqlx::query_as(
            "SELECT fl.id, fv.file_asset_id, fl.storage_root_id, \
                    fl.provider_relative_locator, fl.epoch \
             FROM file_locations fl JOIN file_versions fv ON fv.id = fl.file_version_id \
             WHERE fl.id IN (SELECT value FROM json_each(?)) \
               AND fl.retired_at IS NULL AND fl.address_state = 'rooted' \
               AND fv.retired_at IS NULL \
               AND NOT EXISTS (SELECT 1 FROM file_versions newer \
                   WHERE newer.file_asset_id = fv.file_asset_id \
                     AND newer.retired_at IS NULL AND newer.id > fv.id) \
             ORDER BY fl.id ASC",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("live local chain tip locations", error))?;
        rows.into_iter()
            .map(
                |(location_id, file_asset_id, storage_root_id, locator, epoch)| {
                    Ok(LiveChainTipLocation {
                        location_id: FileLocationId(checked_identity_u64(
                            location_id,
                            "live chain tip location id",
                        )?),
                        file_asset_id: FileAssetId(checked_identity_u64(
                            file_asset_id,
                            "live chain tip file asset id",
                        )?),
                        storage_root_id: StorageRootId(checked_identity_u64(
                            storage_root_id,
                            "live chain tip storage root id",
                        )?),
                        provider_relative_locator: ProviderRelativeLocator::parse_database(
                            "file_locations.provider_relative_locator",
                            &locator,
                        )?,
                        epoch: checked_identity_u64(epoch, "live chain tip location epoch")?,
                    })
                },
            )
            .collect()
    }

    async fn list_live_file_locations_by_version_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        version_id: FileVersionId,
    ) -> Result<Vec<FileLocationId>, VoomError> {
        let rows: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM file_locations \
             WHERE file_version_id = ? AND retired_at IS NULL \
             ORDER BY id ASC",
        )
        .bind(i64_from_u64(
            version_id.0,
            concat!(module_path!(), ": ", stringify!(version_id.0)),
        )?)
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("file_locations list live in_tx", e))?;
        rows.into_iter()
            .map(|id| u64_from_i64(id, "file_locations.id").map(FileLocationId))
            .collect()
    }

    async fn retire_file_location_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileLocationId,
        retired_at: OffsetDateTime,
        expected_epoch: u64,
    ) -> Result<FileLocation, VoomError> {
        let ts = iso8601(retired_at)?;
        let res = sqlx::query(
            "UPDATE file_locations SET retired_at = ?, epoch = epoch + 1 \
             WHERE id = ? AND epoch = ? AND retired_at IS NULL",
        )
        .bind(&ts)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .bind(i64_from_u64(
            expected_epoch,
            concat!(module_path!(), ": ", stringify!(expected_epoch)),
        )?)
        .execute(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("file_locations retire", e))?;
        if res.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "file_locations retire: id={id} expected_epoch={expected_epoch} or already retired"
            )));
        }
        get_file_location_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("file_locations post-retire get vanished: {id}"))
        })
    }

    async fn update_file_location_address_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileLocationId,
        expected_epoch: u64,
        storage_root_id: StorageRootId,
        provider_relative_locator: ProviderRelativeLocator,
        observed_at: OffsetDateTime,
    ) -> Result<FileLocation, VoomError> {
        let ts = iso8601(observed_at)?;
        let res = sqlx::query(
            "UPDATE file_locations SET storage_root_id = ?, provider_relative_locator = ?, \
                 observed_at = ?, epoch = epoch + 1 \
             WHERE id = ? AND epoch = ? AND retired_at IS NULL",
        )
        .bind(i64_from_u64(
            storage_root_id.0,
            "file_locations.storage_root_id",
        )?)
        .bind(provider_relative_locator.as_str())
        .bind(&ts)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .bind(i64_from_u64(
            expected_epoch,
            concat!(module_path!(), ": ", stringify!(expected_epoch)),
        )?)
        .execute(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("file_locations address update", e))?;
        if res.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                concat!(
                    "file_locations address update: id={} expected_epoch={} ",
                    "or already retired"
                ),
                id, expected_epoch
            )));
        }
        get_file_location_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("file_locations post-update get vanished: {id}"))
        })
    }
}

pub(super) fn checked_identity_u64(value: i64, field: &str) -> Result<u64, VoomError> {
    u64::try_from(value)
        .map_err(|error| VoomError::database_context(format!("{field} is negative"), error))
}

pub(super) async fn insert_file_location(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    file_version_id: FileVersionId,
    storage_root_id: StorageRootId,
    provider_relative_locator: &ProviderRelativeLocator,
    proof: Option<&LocationProof>,
    observed_at: OffsetDateTime,
) -> Result<FileLocationId, VoomError> {
    let (proof_kind, proof_value) = match proof {
        None => (None, None),
        Some(p) => (Some(p.proof_kind()), Some(p.proof_value())),
    };
    insert_file_location_with_raw_proof(
        tx,
        file_version_id,
        storage_root_id,
        provider_relative_locator,
        proof_kind,
        proof_value.as_deref(),
        observed_at,
    )
    .await
}

pub(super) async fn insert_file_location_with_raw_proof(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    file_version_id: FileVersionId,
    storage_root_id: StorageRootId,
    provider_relative_locator: &ProviderRelativeLocator,
    proof_kind: Option<&str>,
    proof_value: Option<&str>,
    observed_at: OffsetDateTime,
) -> Result<FileLocationId, VoomError> {
    let ts = iso8601(observed_at)?;
    let res = sqlx::query(
        "INSERT INTO file_locations \
         (file_version_id, address_state, storage_root_id, provider_relative_locator, \
          proof_kind, proof_value, observed_at) \
         VALUES (?, 'rooted', ?, ?, ?, ?, ?)",
    )
    .bind(i64_from_u64(
        file_version_id.0,
        concat!(module_path!(), ": ", stringify!(file_version_id.0)),
    )?)
    .bind(i64_from_u64(
        storage_root_id.0,
        "file_locations.storage_root_id",
    )?)
    .bind(provider_relative_locator.as_str())
    .bind(proof_kind)
    .bind(proof_value)
    .bind(&ts)
    .execute(&mut **tx)
    .await
    .map_err(|e| VoomError::database_context("file_locations insert", e))?;
    Ok(FileLocationId(u64_from_i64(
        res.last_insert_rowid(),
        concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
    )?))
}

pub(super) const SELECT_FILE_LOCATION_COLS: &str = concat!(
    "SELECT id, file_version_id, address_state, storage_root_id, ",
    "provider_relative_locator, legacy_kind, legacy_locator, proof_kind, proof_value, ",
    "observed_at, retired_at, retired_by_scan_session_id, epoch FROM file_locations WHERE id = ?"
);

pub(super) async fn get_file_location_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: FileLocationId,
) -> Result<Option<FileLocation>, VoomError> {
    let row = sqlx::query(SELECT_FILE_LOCATION_COLS)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("file_locations get_in_tx", e))?;
    row.as_ref().map(row_to_file_location).transpose()
}

pub(super) fn row_to_file_location(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<FileLocation, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("file_locations", e))?;
    let file_version_id: i64 = row
        .try_get("file_version_id")
        .map_err(|e| map_row_err("file_locations", e))?;
    let address_state: String = row
        .try_get("address_state")
        .map_err(|e| map_row_err("file_locations", e))?;
    let storage_root_id: Option<i64> = row
        .try_get("storage_root_id")
        .map_err(|e| map_row_err("file_locations", e))?;
    let provider_relative_locator: Option<String> = row
        .try_get("provider_relative_locator")
        .map_err(|e| map_row_err("file_locations", e))?;
    let legacy_kind: Option<String> = row
        .try_get("legacy_kind")
        .map_err(|e| map_row_err("file_locations", e))?;
    let legacy_locator: Option<String> = row
        .try_get("legacy_locator")
        .map_err(|e| map_row_err("file_locations", e))?;
    let proof_kind: Option<String> = row
        .try_get("proof_kind")
        .map_err(|e| map_row_err("file_locations", e))?;
    let proof_value: Option<String> = row
        .try_get("proof_value")
        .map_err(|e| map_row_err("file_locations", e))?;
    let observed_at: String = row
        .try_get("observed_at")
        .map_err(|e| map_row_err("file_locations", e))?;
    let retired_at: Option<String> = row
        .try_get("retired_at")
        .map_err(|e| map_row_err("file_locations", e))?;
    let retired_by_scan_session_id: Option<i64> = row
        .try_get("retired_by_scan_session_id")
        .map_err(|e| map_row_err("file_locations", e))?;
    let epoch: i64 = row
        .try_get("epoch")
        .map_err(|e| map_row_err("file_locations", e))?;
    let retired_at = retired_at.map(|value| parse_iso8601(&value)).transpose()?;
    let retired_by_scan_session_id = retired_by_scan_session_id
        .map(|value| {
            u64_from_i64(value, "file_locations.retired_by_scan_session_id").map(ScanSessionId)
        })
        .transpose()?;
    if retired_by_scan_session_id.is_some() && retired_at.is_none() {
        return Err(VoomError::database(
            "file_locations live row carries scan retirement provenance".to_owned(),
        ));
    }
    let address = decode_location_address(
        &address_state,
        storage_root_id,
        provider_relative_locator,
        legacy_kind,
        legacy_locator,
    )?;
    Ok(FileLocation {
        id: FileLocationId(u64_from_i64(
            id,
            concat!(module_path!(), ": ", stringify!(id)),
        )?),
        file_version_id: FileVersionId(u64_from_i64(
            file_version_id,
            concat!(module_path!(), ": ", stringify!(file_version_id)),
        )?),
        address,
        proof_kind,
        proof_value,
        observed_at: parse_iso8601(&observed_at)?,
        retired_at,
        retired_by_scan_session_id,
        epoch: u64_from_i64(epoch, concat!(module_path!(), ": ", stringify!(epoch)))?,
    })
}

pub(super) fn decode_location_address(
    address_state: &str,
    storage_root_id: Option<i64>,
    provider_relative_locator: Option<String>,
    legacy_kind: Option<String>,
    legacy_locator: Option<String>,
) -> Result<FileLocationAddress, VoomError> {
    match address_state {
        "rooted" => {
            let root_id = storage_root_id.ok_or_else(|| {
                VoomError::database("rooted file location has no storage root".to_owned())
            })?;
            let locator = provider_relative_locator.ok_or_else(|| {
                VoomError::database("rooted file location has no relative locator".to_owned())
            })?;
            if legacy_kind.is_some() || legacy_locator.is_some() {
                return Err(VoomError::database(
                    "rooted file location contains legacy address fields".to_owned(),
                ));
            }
            Ok(FileLocationAddress::Rooted {
                storage_root_id: StorageRootId(u64_from_i64(
                    root_id,
                    "file_locations.storage_root_id",
                )?),
                provider_relative_locator: ProviderRelativeLocator::parse_database(
                    "file_locations.provider_relative_locator",
                    &locator,
                )?,
            })
        }
        "unassigned_legacy" => {
            if storage_root_id.is_some() || provider_relative_locator.is_some() {
                return Err(VoomError::database(
                    "legacy file location contains rooted address fields".to_owned(),
                ));
            }
            Ok(FileLocationAddress::UnassignedLegacy {
                legacy_kind: legacy_kind.ok_or_else(|| {
                    VoomError::database("legacy file location has no kind".to_owned())
                })?,
                legacy_locator: legacy_locator.ok_or_else(|| {
                    VoomError::database("legacy file location has no locator".to_owned())
                })?,
            })
        }
        other => Err(VoomError::database(format!(
            "file_locations.address_state {other:?} not in vocab"
        ))),
    }
}

#[cfg(test)]
#[path = "locations_test.rs"]
mod tests;
