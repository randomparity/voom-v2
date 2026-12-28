//! The scores of converted files against their originals (ADR 0189).

use serde_json::Value;
use sqlx::Row;
use sqlx::sqlite::{SqliteQueryResult, SqliteRow};
use time::{Duration, OffsetDateTime};
use voom_core::{FileVersionId, TicketId, VoomError};

use super::Repository;
use super::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601, u64_from_i64};
use crate::{StorePool, StoreTx};

const LONGEST_WAIT: Duration = Duration::days(7);

#[derive(Debug, Clone, PartialEq)]
pub struct QualityCheckRecord {
    pub id: u64,
    pub file_version_id: FileVersionId,
    pub original_version_id: FileVersionId,
    pub requested_at: OffsetDateTime,
    /// Sorted by name.
    pub scorers: Vec<CheckScorerRecord>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckScorerRecord {
    pub scorer: String,
    pub ticket_id: TicketId,
    /// Absent while the scorer has no result.
    pub scores: Option<ScoresRecord>,
    /// Why this scorer has none, when the worker said so.
    pub failed: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScoresRecord {
    pub version: String,
    /// Each measure with its value, range and meaning.
    pub measures: Value,
    pub scenes: Value,
    pub scored_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct SqliteQualityCheckRepo;

impl Repository for SqliteQualityCheckRepo {}

impl SqliteQualityCheckRepo {
    #[must_use]
    pub fn new(_pool: StorePool) -> Self {
        Self
    }

    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written.
    pub async fn create_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        file_version: FileVersionId,
        original_version: FileVersionId,
        now: OffsetDateTime,
    ) -> Result<u64, VoomError> {
        let result = sqlx::query(
            "INSERT INTO quality_checks (file_version_id, original_version_id, requested_at) \
             VALUES (?, ?, ?)",
        )
        .bind(i64_from_u64(file_version.0, module_path!())?)
        .bind(i64_from_u64(original_version.0, module_path!())?)
        .bind(iso8601(now)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("quality_checks insert", error))?;
        u64_from_i64(result.last_insert_rowid(), module_path!())
    }

    /// Notes that `ticket` gets the scores of `scorer` for a check.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written.
    pub async fn add_scorer_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        check: u64,
        scorer: &str,
        ticket: TicketId,
    ) -> Result<(), VoomError> {
        sqlx::query(
            "INSERT INTO quality_check_scorers (check_id, scorer, ticket_id) VALUES (?, ?, ?)",
        )
        .bind(i64_from_u64(check, module_path!())?)
        .bind(scorer)
        .bind(i64_from_u64(ticket.0, module_path!())?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("quality_check_scorers insert", error))?;
        Ok(())
    }

    /// # Errors
    /// Returns [`VoomError::Conflict`] when no check waits for these scores, and
    /// [`VoomError::Database`] when the row cannot be written.
    pub async fn record_scores_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: TicketId,
        scorer: &str,
        scores: &ScoresRecord,
    ) -> Result<(), VoomError> {
        let result = sqlx::query(
            "UPDATE quality_check_scorers \
             SET scorer_version = ?, measures = ?, scenes = ?, scored_at = ? \
             WHERE ticket_id = ? AND scorer = ? AND scored_at IS NULL AND failed IS NULL",
        )
        .bind(&scores.version)
        .bind(scores.measures.to_string())
        .bind(scores.scenes.to_string())
        .bind(iso8601(scores.scored_at)?)
        .bind(i64_from_u64(ticket.0, module_path!())?)
        .bind(scorer)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("quality_check_scorers update", error))?;
        was_waiting(&result, ticket, scorer)
    }

    /// Records why a scorer has no scores.
    ///
    /// # Errors
    /// Returns [`VoomError::Conflict`] when no check waits for these scores, and
    /// [`VoomError::Database`] when the row cannot be written.
    pub async fn record_failure_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: TicketId,
        scorer: &str,
        reason: &str,
    ) -> Result<(), VoomError> {
        let result = sqlx::query(
            "UPDATE quality_check_scorers SET failed = ? \
             WHERE ticket_id = ? AND scorer = ? AND scored_at IS NULL AND failed IS NULL",
        )
        .bind(reason)
        .bind(i64_from_u64(ticket.0, module_path!())?)
        .bind(scorer)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("quality_check_scorers failure", error))?;
        was_waiting(&result, ticket, scorer)
    }

    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn get_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: u64,
    ) -> Result<Option<QualityCheckRecord>, VoomError> {
        let row = sqlx::query("SELECT * FROM quality_checks WHERE id = ?")
            .bind(i64_from_u64(id, module_path!())?)
            .fetch_optional(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("quality_checks get", error))?;
        match row {
            Some(row) => with_scorers(tx, &row).await.map(Some),
            None => Ok(None),
        }
    }

    /// The number of a check that still has to read this version as its original. A check that no
    /// worker started within a week does not count.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn waiting_for_original_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        original: FileVersionId,
        now: OffsetDateTime,
    ) -> Result<Option<u64>, VoomError> {
        let id: Option<i64> = sqlx::query_scalar(
            "SELECT checks.id FROM quality_checks AS checks \
             JOIN quality_check_scorers AS scorers ON scorers.check_id = checks.id \
             JOIN tickets ON tickets.id = scorers.ticket_id \
             WHERE checks.original_version_id = ? \
               AND (tickets.state = 'leased' \
                    OR (tickets.state IN ('pending', 'ready') AND checks.requested_at > ?)) \
             LIMIT 1",
        )
        .bind(i64_from_u64(original.0, module_path!())?)
        .bind(iso8601(now - LONGEST_WAIT)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("quality checks of an original", error))?;
        id.map(|id| u64_from_i64(id, module_path!())).transpose()
    }

    /// The newest check of each file version that is still in use, or only of `version`, oldest check
    /// first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn newest_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: Option<FileVersionId>,
    ) -> Result<Vec<QualityCheckRecord>, VoomError> {
        let rows = sqlx::query(
            "SELECT * FROM quality_checks WHERE id IN (\
                 SELECT MAX(checks.id) FROM quality_checks AS checks \
                 JOIN file_versions AS versions ON versions.id = checks.file_version_id \
                 WHERE versions.retired_at IS NULL \
                     AND (?1 IS NULL OR checks.file_version_id = ?1) GROUP BY checks.file_version_id) \
             ORDER BY id",
        )
        .bind(version.map(|id| i64_from_u64(id.0, module_path!())).transpose()?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("quality_checks newest", error))?;
        let mut checks = Vec::with_capacity(rows.len());
        for row in &rows {
            checks.push(with_scorers(tx, row).await?);
        }
        Ok(checks)
    }
}

fn was_waiting(
    result: &SqliteQueryResult,
    ticket: TicketId,
    scorer: &str,
) -> Result<(), VoomError> {
    if result.rows_affected() == 1 {
        return Ok(());
    }
    Err(VoomError::Conflict(format!(
        "no quality check waits for scores of `{scorer}` from ticket {ticket}"
    )))
}

async fn with_scorers(
    tx: &mut StoreTx<'_>,
    row: &SqliteRow,
) -> Result<QualityCheckRecord, VoomError> {
    let id = number(row, "id")?;
    let scorers =
        sqlx::query("SELECT * FROM quality_check_scorers WHERE check_id = ? ORDER BY scorer")
            .bind(i64_from_u64(id, module_path!())?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("quality_check_scorers list", error))?
            .iter()
            .map(scorer)
            .collect::<Result<_, _>>()?;
    Ok(QualityCheckRecord {
        id,
        file_version_id: FileVersionId(number(row, "file_version_id")?),
        original_version_id: FileVersionId(number(row, "original_version_id")?),
        requested_at: parse_iso8601(&row.try_get::<String, _>("requested_at").map_err(row_err)?)?,
        scorers,
    })
}

fn scorer(row: &SqliteRow) -> Result<CheckScorerRecord, VoomError> {
    let text = |column: &str| row.try_get::<String, _>(column).map_err(row_err);
    let json = |column: &str| -> Result<Value, VoomError> {
        serde_json::from_str(&text(column)?).map_err(|error| {
            VoomError::database_context(format!("quality_check_scorers {column}"), error)
        })
    };
    let scored_at: Option<String> = row.try_get("scored_at").map_err(row_err)?;
    let scores = match scored_at {
        Some(at) => Some(ScoresRecord {
            version: text("scorer_version")?,
            measures: json("measures")?,
            scenes: json("scenes")?,
            scored_at: parse_iso8601(&at)?,
        }),
        None => None,
    };
    Ok(CheckScorerRecord {
        scorer: text("scorer")?,
        ticket_id: TicketId(number(row, "ticket_id")?),
        scores,
        failed: row.try_get("failed").map_err(row_err)?,
    })
}

fn number(row: &SqliteRow, column: &str) -> Result<u64, VoomError> {
    u64_from_i64(row.try_get(column).map_err(row_err)?, module_path!())
}

fn row_err(error: sqlx::Error) -> VoomError {
    map_row_err("quality_checks", error)
}

#[cfg(test)]
#[path = "quality_checks_test.rs"]
mod tests;
