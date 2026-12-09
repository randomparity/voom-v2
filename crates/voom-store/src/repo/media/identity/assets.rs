use super::super::Repository;
use super::super::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601, u64_from_i64};
use super::{MediaSnapshot, ProducedBy, SqliteIdentityRepo, row_to_active_snapshot};
use crate::StorePool;
use crate::tx::{begin_read_then_write, begin_write_first};
use async_trait::async_trait;
use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{FileAssetId, FileVersionId, VoomError};

#[derive(Debug, Clone)]
pub struct FileAsset {
    pub id: FileAssetId,
    pub created_at: OffsetDateTime,
    pub retired_at: Option<OffsetDateTime>,
    pub epoch: u64,
}

#[derive(Debug, Clone)]
pub struct NewFileVersion {
    pub file_asset_id: FileAssetId,
    pub content_hash: String,
    pub size_bytes: u64,
    pub produced_by: ProducedBy,
    pub produced_from_version_id: Option<FileVersionId>,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct FileVersion {
    pub id: FileVersionId,
    pub file_asset_id: FileAssetId,
    pub content_hash: String,
    pub size_bytes: u64,
    pub produced_by: ProducedBy,
    pub produced_from_version_id: Option<FileVersionId>,
    pub created_at: OffsetDateTime,
    pub retired_at: Option<OffsetDateTime>,
    pub epoch: u64,
}

#[async_trait]
pub trait FileAssetRepo: Repository {
    // Creation is implicit in record_discovered_file; this
    // is the explicit handle for the rare case where a caller wants to seed
    // an asset directly, e.g. tests).
    async fn create_file_asset_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        created_at: OffsetDateTime,
    ) -> Result<FileAsset, VoomError>;
    async fn create_file_asset(&self, created_at: OffsetDateTime) -> Result<FileAsset, VoomError>;
    async fn get_file_asset(&self, id: FileAssetId) -> Result<Option<FileAsset>, VoomError>;
    async fn retire_file_asset_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileAssetId,
        retired_at: OffsetDateTime,
        expected_epoch: u64,
    ) -> Result<FileAsset, VoomError>;
}

#[async_trait]
pub trait FileVersionRepo: Repository {
    async fn create_file_version_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewFileVersion,
    ) -> Result<FileVersion, VoomError>;
    async fn create_file_version(&self, input: NewFileVersion) -> Result<FileVersion, VoomError>;
    async fn get_file_version(&self, id: FileVersionId) -> Result<Option<FileVersion>, VoomError>;
    /// In-tx getter for `file_versions` — required by case-handler
    /// composition so reads inside a transaction see writes the same
    /// transaction made (sqlx-on-SQLite isolates pool reads from an
    /// open tx).
    async fn get_file_version_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileVersionId,
    ) -> Result<Option<FileVersion>, VoomError>;
    async fn list_file_versions_by_asset(
        &self,
        asset_id: FileAssetId,
    ) -> Result<Vec<FileVersion>, VoomError>;
    /// Read the greatest live version id for one file asset and the greatest
    /// snapshot id belonging to that exact version in one database statement.
    async fn get_active_version_with_snapshot(
        &self,
        asset_id: FileAssetId,
    ) -> Result<Option<(FileVersion, MediaSnapshot)>, VoomError>;
    /// Require each expected version to remain the greatest live version for
    /// its file asset inside the caller's transaction.
    async fn require_active_file_versions_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        expected: &[(FileAssetId, FileVersionId)],
    ) -> Result<(), VoomError>;
    /// List every live (non-retired) `file_versions` row in id order.
    ///
    /// Anchors whole-library operations that have no durable scan id:
    /// the live file-versions are the set of "currently-scanned" files.
    async fn list_live_file_versions(&self) -> Result<Vec<FileVersion>, VoomError>;
    async fn retire_file_version_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileVersionId,
        retired_at: OffsetDateTime,
        expected_epoch: u64,
    ) -> Result<FileVersion, VoomError>;
}

#[async_trait]
impl FileAssetRepo for SqliteIdentityRepo {
    async fn create_file_asset_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        created_at: OffsetDateTime,
    ) -> Result<FileAsset, VoomError> {
        let ts = iso8601(created_at)?;
        let res = sqlx::query("INSERT INTO file_assets (created_at) VALUES (?)")
            .bind(&ts)
            .execute(&mut **tx)
            .await
            .map_err(|e| VoomError::database_context("file_assets insert", e))?;
        let id = FileAssetId(u64_from_i64(
            res.last_insert_rowid(),
            concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
        )?);
        get_file_asset_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("file_assets post-insert get vanished: {id}"))
        })
    }

    async fn create_file_asset(&self, created_at: OffsetDateTime) -> Result<FileAsset, VoomError> {
        let mut tx =
            begin_write_first(&StorePool::wrap(&self.pool), "identity: create_file_asset").await?;
        let out = self.create_file_asset_in_tx(&mut tx, created_at).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    async fn get_file_asset(&self, id: FileAssetId) -> Result<Option<FileAsset>, VoomError> {
        let row = sqlx::query(SELECT_FILE_ASSET_COLS)
            .bind(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| VoomError::database_context("file_assets get", e))?;
        row.as_ref().map(row_to_file_asset).transpose()
    }

    async fn retire_file_asset_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileAssetId,
        retired_at: OffsetDateTime,
        expected_epoch: u64,
    ) -> Result<FileAsset, VoomError> {
        let ts = iso8601(retired_at)?;
        let res = sqlx::query(
            "UPDATE file_assets SET retired_at = ?, epoch = epoch + 1 \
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
        .map_err(|e| VoomError::database_context("file_assets retire", e))?;
        if res.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "file_assets retire: id={id} expected_epoch={expected_epoch} or already retired"
            )));
        }
        get_file_asset_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("file_assets post-retire get vanished: {id}"))
        })
    }
}

#[async_trait]
impl FileVersionRepo for SqliteIdentityRepo {
    async fn create_file_version_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewFileVersion,
    ) -> Result<FileVersion, VoomError> {
        // Repo-side lineage check: non-(ingest|external_observed) producers
        // require a parent; if a parent is given, validate it belongs to
        // the same FileAsset and matches the produced_from contract.
        if !input.produced_by.allows_null_parent() && input.produced_from_version_id.is_none() {
            return Err(VoomError::Conflict(format!(
                "file_versions: produced_by={} requires produced_from_version_id",
                input.produced_by.as_str()
            )));
        }
        if let Some(parent_id) = input.produced_from_version_id {
            let parent_asset: Option<i64> =
                sqlx::query_scalar("SELECT file_asset_id FROM file_versions WHERE id = ?")
                    .bind(i64_from_u64(
                        parent_id.0,
                        concat!(module_path!(), ": ", stringify!(parent_id.0)),
                    )?)
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(|e| VoomError::database_context("file_versions parent lookup", e))?;
            let parent_asset = parent_asset.ok_or_else(|| {
                VoomError::NotFound(format!("file_versions parent {parent_id} missing"))
            })?;
            if u64_from_i64(
                parent_asset,
                concat!(module_path!(), ": ", stringify!(parent_asset)),
            )? != input.file_asset_id.0
            {
                return Err(VoomError::Conflict(format!(
                    "file_versions: parent {parent_id} belongs to a different file_asset"
                )));
            }
        }
        let ts = iso8601(input.created_at)?;
        let size_i64 = i64::try_from(input.size_bytes).map_err(|_| {
            VoomError::Config(format!(
                "file_versions: size_bytes {} overflows i64",
                input.size_bytes
            ))
        })?;
        let res = sqlx::query(
            "INSERT INTO file_versions \
             (file_asset_id, content_hash, size_bytes, produced_by, \
              produced_from_version_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(i64_from_u64(
            input.file_asset_id.0,
            concat!(module_path!(), ": ", stringify!(input.file_asset_id.0)),
        )?)
        .bind(&input.content_hash)
        .bind(size_i64)
        .bind(input.produced_by.as_str())
        .bind(
            input
                .produced_from_version_id
                .map(|v| i64_from_u64(v.0, concat!(module_path!(), ": ", stringify!(v.0))))
                .transpose()?,
        )
        .bind(&ts)
        .execute(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("file_versions insert", e))?;
        let id = FileVersionId(u64_from_i64(
            res.last_insert_rowid(),
            concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
        )?);
        get_file_version_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("file_versions post-insert get vanished: {id}"))
        })
    }

    async fn create_file_version(&self, input: NewFileVersion) -> Result<FileVersion, VoomError> {
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "identity: create_file_version",
        )
        .await?;
        let out = self.create_file_version_in_tx(&mut tx, input).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    async fn get_file_version(&self, id: FileVersionId) -> Result<Option<FileVersion>, VoomError> {
        let row = sqlx::query(SELECT_FILE_VERSION_COLS)
            .bind(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| VoomError::database_context("file_versions get", e))?;
        row.as_ref().map(row_to_file_version).transpose()
    }

    async fn get_file_version_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileVersionId,
    ) -> Result<Option<FileVersion>, VoomError> {
        get_file_version_in_tx(tx, id).await
    }

    async fn list_file_versions_by_asset(
        &self,
        asset_id: FileAssetId,
    ) -> Result<Vec<FileVersion>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, file_asset_id, content_hash, size_bytes, produced_by, \
                    produced_from_version_id, created_at, retired_at, epoch \
             FROM file_versions WHERE file_asset_id = ? ORDER BY id ASC",
        )
        .bind(i64_from_u64(
            asset_id.0,
            concat!(module_path!(), ": ", stringify!(asset_id.0)),
        )?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("file_versions list", e))?;
        rows.iter().map(row_to_file_version).collect()
    }

    async fn get_active_version_with_snapshot(
        &self,
        asset_id: FileAssetId,
    ) -> Result<Option<(FileVersion, MediaSnapshot)>, VoomError> {
        let row = sqlx::query(
            "WITH active_version AS ( \
                 SELECT id, file_asset_id, content_hash, size_bytes, produced_by, \
                        produced_from_version_id, created_at, retired_at, epoch \
                 FROM file_versions \
                 WHERE file_asset_id = ? AND retired_at IS NULL \
                 ORDER BY id DESC LIMIT 1 \
             ) \
             SELECT fv.id, fv.file_asset_id, fv.content_hash, fv.size_bytes, fv.produced_by, \
                    fv.produced_from_version_id, fv.created_at, fv.retired_at, fv.epoch, \
                    ms.id AS snapshot_id, ms.file_version_id AS snapshot_file_version_id, \
                    ms.probed_by AS snapshot_probed_by, ms.probed_at AS snapshot_probed_at, \
                    ms.payload AS snapshot_payload \
             FROM active_version fv \
             JOIN media_snapshots ms ON ms.file_version_id = fv.id \
             ORDER BY ms.id DESC LIMIT 1",
        )
        .bind(i64_from_u64(
            asset_id.0,
            concat!(module_path!(), ": ", stringify!(asset_id.0)),
        )?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("active file version snapshot get", e))?;
        row.as_ref()
            .map(|row| Ok((row_to_file_version(row)?, row_to_active_snapshot(row)?)))
            .transpose()
    }

    async fn require_active_file_versions_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        expected: &[(FileAssetId, FileVersionId)],
    ) -> Result<(), VoomError> {
        for &(asset_id, expected_version_id) in expected {
            let current_id: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM file_versions \
                 WHERE file_asset_id = ? AND retired_at IS NULL \
                 ORDER BY id DESC LIMIT 1",
            )
            .bind(i64_from_u64(
                asset_id.0,
                concat!(module_path!(), ": ", stringify!(asset_id.0)),
            )?)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|error| {
                VoomError::database_context("active file version dispatch guard", error)
            })?;
            let Some(current_id) = current_id else {
                return Err(VoomError::StaleIdentityEvidence(format!(
                    "file asset {asset_id} has no live file version; \
                     expected {expected_version_id}; replan from current inputs"
                )));
            };
            let current_id = FileVersionId(u64_from_i64(
                current_id,
                concat!(module_path!(), ": ", stringify!(current_id)),
            )?);
            if current_id != expected_version_id {
                return Err(VoomError::StaleIdentityEvidence(format!(
                    "file asset {asset_id} expected active version {expected_version_id}, \
                     but current active version is {current_id}; replan from current inputs"
                )));
            }
        }
        Ok(())
    }

    async fn list_live_file_versions(&self) -> Result<Vec<FileVersion>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, file_asset_id, content_hash, size_bytes, produced_by, \
                    produced_from_version_id, created_at, retired_at, epoch \
             FROM file_versions WHERE retired_at IS NULL ORDER BY id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("file_versions list live", e))?;
        rows.iter().map(row_to_file_version).collect()
    }

    async fn retire_file_version_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: FileVersionId,
        retired_at: OffsetDateTime,
        expected_epoch: u64,
    ) -> Result<FileVersion, VoomError> {
        let ts = iso8601(retired_at)?;
        let res = sqlx::query(
            "UPDATE file_versions SET retired_at = ?, epoch = epoch + 1 \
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
        .map_err(|e| VoomError::database_context("file_versions retire", e))?;
        if res.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "file_versions retire: id={id} expected_epoch={expected_epoch} or already retired"
            )));
        }
        get_file_version_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("file_versions post-retire get vanished: {id}"))
        })
    }
}

pub(super) const SELECT_FILE_ASSET_COLS: &str =
    "SELECT id, created_at, retired_at, epoch FROM file_assets WHERE id = ?";

pub(super) async fn get_file_asset_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: FileAssetId,
) -> Result<Option<FileAsset>, VoomError> {
    let row = sqlx::query(SELECT_FILE_ASSET_COLS)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("file_assets get_in_tx", e))?;
    row.as_ref().map(row_to_file_asset).transpose()
}

pub(super) fn row_to_file_asset(row: &sqlx::sqlite::SqliteRow) -> Result<FileAsset, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("file_assets", e))?;
    let created_at: String = row
        .try_get("created_at")
        .map_err(|e| map_row_err("file_assets", e))?;
    let retired_at: Option<String> = row
        .try_get("retired_at")
        .map_err(|e| map_row_err("file_assets", e))?;
    let epoch: i64 = row
        .try_get("epoch")
        .map_err(|e| map_row_err("file_assets", e))?;
    Ok(FileAsset {
        id: FileAssetId(u64_from_i64(
            id,
            concat!(module_path!(), ": ", stringify!(id)),
        )?),
        created_at: parse_iso8601(&created_at)?,
        retired_at: retired_at.map(|s| parse_iso8601(&s)).transpose()?,
        epoch: u64_from_i64(epoch, concat!(module_path!(), ": ", stringify!(epoch)))?,
    })
}

pub(super) const SELECT_FILE_VERSION_COLS: &str = "SELECT id, file_asset_id, content_hash, size_bytes, produced_by, \
            produced_from_version_id, created_at, retired_at, epoch \
     FROM file_versions WHERE id = ?";

pub(super) async fn get_file_version_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: FileVersionId,
) -> Result<Option<FileVersion>, VoomError> {
    let row = sqlx::query(SELECT_FILE_VERSION_COLS)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("file_versions get_in_tx", e))?;
    row.as_ref().map(row_to_file_version).transpose()
}

pub(super) fn row_to_file_version(row: &sqlx::sqlite::SqliteRow) -> Result<FileVersion, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("file_versions", e))?;
    let file_asset_id: i64 = row
        .try_get("file_asset_id")
        .map_err(|e| map_row_err("file_versions", e))?;
    let content_hash: String = row
        .try_get("content_hash")
        .map_err(|e| map_row_err("file_versions", e))?;
    let size_bytes: i64 = row
        .try_get("size_bytes")
        .map_err(|e| map_row_err("file_versions", e))?;
    let produced_by: String = row
        .try_get("produced_by")
        .map_err(|e| map_row_err("file_versions", e))?;
    let produced_from: Option<i64> = row
        .try_get("produced_from_version_id")
        .map_err(|e| map_row_err("file_versions", e))?;
    let created_at: String = row
        .try_get("created_at")
        .map_err(|e| map_row_err("file_versions", e))?;
    let retired_at: Option<String> = row
        .try_get("retired_at")
        .map_err(|e| map_row_err("file_versions", e))?;
    let epoch: i64 = row
        .try_get("epoch")
        .map_err(|e| map_row_err("file_versions", e))?;
    let size = u64::try_from(size_bytes).map_err(|_| {
        VoomError::database(format!("file_versions.size_bytes negative ({size_bytes})"))
    })?;
    Ok(FileVersion {
        id: FileVersionId(u64_from_i64(
            id,
            concat!(module_path!(), ": ", stringify!(id)),
        )?),
        file_asset_id: FileAssetId(u64_from_i64(
            file_asset_id,
            concat!(module_path!(), ": ", stringify!(file_asset_id)),
        )?),
        content_hash,
        size_bytes: size,
        produced_by: ProducedBy::parse(&produced_by)?,
        produced_from_version_id: produced_from
            .map(|v| {
                u64_from_i64(v, concat!(module_path!(), ": ", stringify!(v))).map(FileVersionId)
            })
            .transpose()?,
        created_at: parse_iso8601(&created_at)?,
        retired_at: retired_at.map(|s| parse_iso8601(&s)).transpose()?,
        epoch: u64_from_i64(epoch, concat!(module_path!(), ": ", stringify!(epoch)))?,
    })
}

#[cfg(test)]
#[path = "assets_test.rs"]
mod tests;
