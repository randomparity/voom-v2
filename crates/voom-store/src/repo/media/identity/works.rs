use super::super::Repository;
use super::super::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601, u64_from_i64};
use super::{MediaWorkKind, SqliteIdentityRepo};
use crate::StorePool;
use crate::tx::begin_write_first;
use async_trait::async_trait;
use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{MediaVariantId, MediaWorkId, VoomError};

#[derive(Debug, Clone)]
pub struct NewMediaWork {
    pub kind: MediaWorkKind,
    pub display_title: String,
    pub provisional: bool,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct MediaWork {
    pub id: MediaWorkId,
    pub kind: MediaWorkKind,
    pub display_title: String,
    pub provisional: bool,
    pub created_at: OffsetDateTime,
    pub epoch: u64,
}

#[derive(Debug, Clone)]
pub struct NewMediaVariant {
    pub media_work_id: MediaWorkId,
    pub label: String,
    pub provisional: bool,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct MediaVariant {
    pub id: MediaVariantId,
    pub media_work_id: MediaWorkId,
    pub label: String,
    pub provisional: bool,
    pub created_at: OffsetDateTime,
    pub epoch: u64,
}

#[async_trait]
pub trait MediaWorkRepo: Repository {
    async fn create_media_work_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewMediaWork,
    ) -> Result<MediaWork, VoomError>;
    async fn create_media_work(&self, input: NewMediaWork) -> Result<MediaWork, VoomError>;
    async fn get_media_work(&self, id: MediaWorkId) -> Result<Option<MediaWork>, VoomError>;
    async fn list_media_works(&self, limit: u32) -> Result<Vec<MediaWork>, VoomError>;
    async fn update_media_work_provisional_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: MediaWorkId,
        provisional: bool,
        expected_epoch: u64,
    ) -> Result<MediaWork, VoomError>;
}

#[async_trait]
pub trait MediaVariantRepo: Repository {
    async fn create_media_variant_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewMediaVariant,
    ) -> Result<MediaVariant, VoomError>;
    async fn create_media_variant(&self, input: NewMediaVariant)
    -> Result<MediaVariant, VoomError>;
    async fn get_media_variant(
        &self,
        id: MediaVariantId,
    ) -> Result<Option<MediaVariant>, VoomError>;
    async fn list_media_variants(
        &self,
        media_work_id: MediaWorkId,
    ) -> Result<Vec<MediaVariant>, VoomError>;
    async fn update_media_variant_provisional_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: MediaVariantId,
        provisional: bool,
        expected_epoch: u64,
    ) -> Result<MediaVariant, VoomError>;
}

#[async_trait]
impl MediaWorkRepo for SqliteIdentityRepo {
    async fn create_media_work_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewMediaWork,
    ) -> Result<MediaWork, VoomError> {
        let ts = iso8601(input.created_at)?;
        let res = sqlx::query(
            "INSERT INTO media_works (kind, display_title, provisional, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(input.kind.as_str())
        .bind(&input.display_title)
        .bind(i64::from(input.provisional))
        .bind(&ts)
        .execute(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("media_works insert", e))?;
        let id = MediaWorkId(u64_from_i64(
            res.last_insert_rowid(),
            concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
        )?);
        get_media_work_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("media_works post-insert get vanished: {id}"))
        })
    }

    async fn create_media_work(&self, input: NewMediaWork) -> Result<MediaWork, VoomError> {
        let mut tx =
            begin_write_first(&StorePool::wrap(&self.pool), "identity: create_media_work").await?;
        let out = self.create_media_work_in_tx(&mut tx, input).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    async fn get_media_work(&self, id: MediaWorkId) -> Result<Option<MediaWork>, VoomError> {
        let row = sqlx::query(SELECT_MEDIA_WORK_COLS)
            .bind(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| VoomError::database_context("media_works get", e))?;
        row.as_ref().map(row_to_media_work).transpose()
    }

    async fn list_media_works(&self, limit: u32) -> Result<Vec<MediaWork>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, kind, display_title, provisional, created_at, epoch \
             FROM media_works ORDER BY id ASC LIMIT ?",
        )
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("media_works list", e))?;
        rows.iter().map(row_to_media_work).collect()
    }

    async fn update_media_work_provisional_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: MediaWorkId,
        provisional: bool,
        expected_epoch: u64,
    ) -> Result<MediaWork, VoomError> {
        let res = sqlx::query(
            "UPDATE media_works SET provisional = ?, epoch = epoch + 1 \
             WHERE id = ? AND epoch = ?",
        )
        .bind(i64::from(provisional))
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
        .map_err(|e| VoomError::database_context("media_works update", e))?;
        if res.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "media_works update_provisional: id={id} expected_epoch={expected_epoch} mismatch"
            )));
        }
        get_media_work_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("media_works post-update get vanished: {id}"))
        })
    }
}

#[async_trait]
impl MediaVariantRepo for SqliteIdentityRepo {
    async fn create_media_variant_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewMediaVariant,
    ) -> Result<MediaVariant, VoomError> {
        let ts = iso8601(input.created_at)?;
        let res = sqlx::query(
            "INSERT INTO media_variants (media_work_id, label, provisional, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(i64_from_u64(
            input.media_work_id.0,
            concat!(module_path!(), ": ", stringify!(input.media_work_id.0)),
        )?)
        .bind(&input.label)
        .bind(i64::from(input.provisional))
        .bind(&ts)
        .execute(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("media_variants insert", e))?;
        let id = MediaVariantId(u64_from_i64(
            res.last_insert_rowid(),
            concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
        )?);
        get_media_variant_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("media_variants post-insert get vanished: {id}"))
        })
    }

    async fn create_media_variant(
        &self,
        input: NewMediaVariant,
    ) -> Result<MediaVariant, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(&self.pool),
            "identity: create_media_variant",
        )
        .await?;
        let out = self.create_media_variant_in_tx(&mut tx, input).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    async fn get_media_variant(
        &self,
        id: MediaVariantId,
    ) -> Result<Option<MediaVariant>, VoomError> {
        let row = sqlx::query(SELECT_MEDIA_VARIANT_COLS)
            .bind(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| VoomError::database_context("media_variants get", e))?;
        row.as_ref().map(row_to_media_variant).transpose()
    }

    async fn list_media_variants(
        &self,
        media_work_id: MediaWorkId,
    ) -> Result<Vec<MediaVariant>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, media_work_id, label, provisional, created_at, epoch \
             FROM media_variants WHERE media_work_id = ? ORDER BY id ASC",
        )
        .bind(i64_from_u64(
            media_work_id.0,
            concat!(module_path!(), ": ", stringify!(media_work_id.0)),
        )?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("media_variants list", e))?;
        rows.iter().map(row_to_media_variant).collect()
    }

    async fn update_media_variant_provisional_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: MediaVariantId,
        provisional: bool,
        expected_epoch: u64,
    ) -> Result<MediaVariant, VoomError> {
        let res = sqlx::query(
            "UPDATE media_variants SET provisional = ?, epoch = epoch + 1 \
             WHERE id = ? AND epoch = ?",
        )
        .bind(i64::from(provisional))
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
        .map_err(|e| VoomError::database_context("media_variants update", e))?;
        if res.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "media_variants update_provisional: id={id} expected_epoch={expected_epoch} mismatch"
            )));
        }
        get_media_variant_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("media_variants post-update get vanished: {id}"))
        })
    }
}

pub(super) const SELECT_MEDIA_WORK_COLS: &str = "SELECT id, kind, display_title, provisional, created_at, epoch \
     FROM media_works WHERE id = ?";

pub(super) async fn get_media_work_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: MediaWorkId,
) -> Result<Option<MediaWork>, VoomError> {
    let row = sqlx::query(SELECT_MEDIA_WORK_COLS)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("media_works get_in_tx", e))?;
    row.as_ref().map(row_to_media_work).transpose()
}

pub(super) fn row_to_media_work(row: &sqlx::sqlite::SqliteRow) -> Result<MediaWork, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("media_works", e))?;
    let kind: String = row
        .try_get("kind")
        .map_err(|e| map_row_err("media_works", e))?;
    let display_title: String = row
        .try_get("display_title")
        .map_err(|e| map_row_err("media_works", e))?;
    let provisional: i64 = row
        .try_get("provisional")
        .map_err(|e| map_row_err("media_works", e))?;
    let created_at: String = row
        .try_get("created_at")
        .map_err(|e| map_row_err("media_works", e))?;
    let epoch: i64 = row
        .try_get("epoch")
        .map_err(|e| map_row_err("media_works", e))?;
    Ok(MediaWork {
        id: MediaWorkId(u64_from_i64(
            id,
            concat!(module_path!(), ": ", stringify!(id)),
        )?),
        kind: MediaWorkKind::parse(&kind)?,
        display_title,
        provisional: provisional != 0,
        created_at: parse_iso8601(&created_at)?,
        epoch: u64_from_i64(epoch, concat!(module_path!(), ": ", stringify!(epoch)))?,
    })
}

pub(super) const SELECT_MEDIA_VARIANT_COLS: &str = "SELECT id, media_work_id, label, provisional, created_at, epoch \
     FROM media_variants WHERE id = ?";

pub(super) async fn get_media_variant_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: MediaVariantId,
) -> Result<Option<MediaVariant>, VoomError> {
    let row = sqlx::query(SELECT_MEDIA_VARIANT_COLS)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("media_variants get_in_tx", e))?;
    row.as_ref().map(row_to_media_variant).transpose()
}

pub(super) fn row_to_media_variant(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<MediaVariant, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("media_variants", e))?;
    let media_work_id: i64 = row
        .try_get("media_work_id")
        .map_err(|e| map_row_err("media_variants", e))?;
    let label: String = row
        .try_get("label")
        .map_err(|e| map_row_err("media_variants", e))?;
    let provisional: i64 = row
        .try_get("provisional")
        .map_err(|e| map_row_err("media_variants", e))?;
    let created_at: String = row
        .try_get("created_at")
        .map_err(|e| map_row_err("media_variants", e))?;
    let epoch: i64 = row
        .try_get("epoch")
        .map_err(|e| map_row_err("media_variants", e))?;
    Ok(MediaVariant {
        id: MediaVariantId(u64_from_i64(
            id,
            concat!(module_path!(), ": ", stringify!(id)),
        )?),
        media_work_id: MediaWorkId(u64_from_i64(
            media_work_id,
            concat!(module_path!(), ": ", stringify!(media_work_id)),
        )?),
        label,
        provisional: provisional != 0,
        created_at: parse_iso8601(&created_at)?,
        epoch: u64_from_i64(epoch, concat!(module_path!(), ": ", stringify!(epoch)))?,
    })
}

#[cfg(test)]
#[path = "works_test.rs"]
mod tests;
