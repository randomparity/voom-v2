//! What the agents said last about the free space of storage roots (ADR 0185).

use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{StorageRootId, VoomError};

use crate::StoreTx;
use crate::repo::common::{i64_from_u64, iso8601, parse_iso8601, u64_from_i64};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageSpace {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub reported_at: OffsetDateTime,
}

/// # Errors
/// Returns [`VoomError::Database`] when the row cannot be written.
pub async fn record_storage_space_in_tx(
    tx: &mut StoreTx<'_>,
    root: StorageRootId,
    space: StorageSpace,
) -> Result<(), VoomError> {
    let number = |value| i64_from_u64(value, module_path!());
    sqlx::query(
        "INSERT INTO storage_space (storage_root_id, total_bytes, free_bytes, reported_at) \
         VALUES (?, ?, ?, ?) ON CONFLICT (storage_root_id) DO UPDATE SET \
         total_bytes = excluded.total_bytes, free_bytes = excluded.free_bytes, \
         reported_at = excluded.reported_at",
    )
    .bind(number(root.0)?)
    .bind(number(space.total_bytes)?)
    .bind(number(space.free_bytes)?)
    .bind(iso8601(space.reported_at)?)
    .execute(tx.raw_conn())
    .await
    .map(|_| ())
    .map_err(|error| VoomError::database_context("storage_space write", error))
}

/// # Errors
/// Returns [`VoomError::Database`] when the row cannot be read.
pub async fn storage_space_in_tx(
    tx: &mut StoreTx<'_>,
    root: StorageRootId,
) -> Result<Option<StorageSpace>, VoomError> {
    let failed = |error| VoomError::database_context("storage_space read", error);
    let row = sqlx::query("SELECT * FROM storage_space WHERE storage_root_id = ?")
        .bind(i64_from_u64(root.0, module_path!())?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(failed)?;
    row.map(|row| {
        let bytes = |column: &str| -> Result<u64, VoomError> {
            u64_from_i64(row.try_get(column).map_err(failed)?, module_path!())
        };
        let reported_at: String = row.try_get("reported_at").map_err(failed)?;
        Ok(StorageSpace {
            total_bytes: bytes("total_bytes")?,
            free_bytes: bytes("free_bytes")?,
            reported_at: parse_iso8601(&reported_at)?,
        })
    })
    .transpose()
}
