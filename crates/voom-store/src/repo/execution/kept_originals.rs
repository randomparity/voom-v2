//! Video steps that ended with the original kept (ADR 0174).

use serde_json::Value;
use sqlx::Row;
use sqlx::sqlite::{SqlitePool, SqliteRow};
use time::OffsetDateTime;
use voom_core::{FileVersionId, JobId, TicketId, VoomError};

use super::Repository;
use super::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601, u64_from_i64};
use crate::{StorePool, StoreTx};

#[derive(Debug, Clone, PartialEq)]
pub struct KeptOriginalRecord {
    pub file_version_id: FileVersionId,
    /// The video settings as the policy states them.
    pub settings: Value,
    /// The reason and its numbers.
    pub kept: Value,
    pub ticket_id: TicketId,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct SqliteKeptOriginalRepo {
    pool: SqlitePool,
}

impl Repository for SqliteKeptOriginalRepo {}

impl SqliteKeptOriginalRepo {
    #[must_use]
    pub fn new(pool: StorePool) -> Self {
        Self {
            pool: pool.into_inner(),
        }
    }

    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written.
    pub async fn record_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        record: &KeptOriginalRecord,
    ) -> Result<(), VoomError> {
        sqlx::query(
            "INSERT INTO kept_originals \
             (file_version_id, settings, kept, ticket_id, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(i64_from_u64(record.file_version_id.0, module_path!())?)
        .bind(record.settings.to_string())
        .bind(record.kept.to_string())
        .bind(i64_from_u64(record.ticket_id.0, module_path!())?)
        .bind(iso8601(record.created_at)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("kept_originals insert", error))?;
        Ok(())
    }

    /// The records of these file versions, newest first; with `job` only those of that job.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn list_for_file_versions(
        &self,
        versions: &[FileVersionId],
        job: Option<JobId>,
    ) -> Result<Vec<KeptOriginalRecord>, VoomError> {
        let ids = versions.iter().map(|version| version.0).collect::<Vec<_>>();
        let job = job
            .map(|job| i64_from_u64(job.0, module_path!()))
            .transpose()?;
        sqlx::query(
            "SELECT * FROM kept_originals \
             WHERE file_version_id IN (SELECT value FROM json_each(?1)) \
               AND (?2 IS NULL OR ticket_id IN (SELECT id FROM tickets WHERE job_id = ?2)) \
             ORDER BY id DESC",
        )
        .bind(Value::from(ids).to_string())
        .bind(job)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("kept_originals list", error))?
        .iter()
        .map(decode)
        .collect()
    }
}

fn decode(row: &SqliteRow) -> Result<KeptOriginalRecord, VoomError> {
    let number = |column: &str| -> Result<u64, VoomError> {
        u64_from_i64(row.try_get(column).map_err(row_err)?, module_path!())
    };
    let text = |column: &str| row.try_get::<String, _>(column).map_err(row_err);
    let json = |column: &str| -> Result<Value, VoomError> {
        serde_json::from_str(&text(column)?)
            .map_err(|error| VoomError::database_context(format!("kept_originals {column}"), error))
    };
    Ok(KeptOriginalRecord {
        file_version_id: FileVersionId(number("file_version_id")?),
        settings: json("settings")?,
        kept: json("kept")?,
        ticket_id: TicketId(number("ticket_id")?),
        created_at: parse_iso8601(&text("created_at")?)?,
    })
}

fn row_err(error: sqlx::Error) -> VoomError {
    map_row_err("kept_originals", error)
}

#[cfg(test)]
#[path = "kept_originals_test.rs"]
mod tests;
