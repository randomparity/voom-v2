//! The scores of converted files against their originals (ADR 0189).

use serde_json::{Value, json};
use sqlx::Row;
use sqlx::sqlite::{SqlitePool, SqliteQueryResult, SqliteRow};
use time::{Duration, OffsetDateTime};
use voom_core::quality_score::{QualityLimit, QualityVerdict};
use voom_core::{FileAssetId, FileVersionId, JobId, TicketId, VoomError};

use super::Repository;
use super::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601, u64_from_i64};
use crate::{StorePool, StoreTx};

const LONGEST_WAIT: Duration = Duration::days(7);

#[derive(Debug, Clone, PartialEq)]
pub struct QualityCheckRecord {
    pub id: u64,
    pub file_version_id: FileVersionId,
    pub original_version_id: FileVersionId,
    /// The job whose policy asked for it.
    pub job_id: Option<JobId>,
    pub limits: Option<CheckLimits>,
    pub requested_at: OffsetDateTime,
    /// Why no scorer could be asked.
    pub failed: Option<String>,
    /// Absent without limits, and while a scorer is not done.
    pub verdict: Option<QualityVerdict>,
    /// The newest decision of the user.
    pub decision: Option<QualityDecision>,
    /// Sorted by name.
    pub scorers: Vec<CheckScorerRecord>,
}

/// The limits that were in force when a check was requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLimits {
    pub require: Vec<QualityLimit>,
    /// Whether the user decides about a file that misses one.
    pub needs_review: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityDecision {
    pub accepted: bool,
    pub decided_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewQualityCheck {
    pub file_version: FileVersionId,
    pub original_version: FileVersionId,
    pub job: Option<JobId>,
    pub limits: Option<CheckLimits>,
    pub failed: Option<String>,
}

/// A converted file that the user did not want.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectedConversion {
    pub original_version_id: FileVersionId,
    pub decided_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckScorerRecord {
    pub scorer: String,
    pub ticket_id: TicketId,
    /// Absent while the scorer has no result.
    pub scores: Option<ScoresRecord>,
    /// Why this scorer has none, when the worker said so.
    pub failed: Option<String>,
    /// Only a scorer with a limit gets one.
    pub verdict: Option<QualityVerdict>,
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
pub struct SqliteQualityCheckRepo {
    pool: SqlitePool,
}

impl Repository for SqliteQualityCheckRepo {}

impl SqliteQualityCheckRepo {
    #[must_use]
    pub fn new(pool: StorePool) -> Self {
        Self {
            pool: pool.into_inner(),
        }
    }

    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written.
    pub async fn create_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        check: &NewQualityCheck,
        now: OffsetDateTime,
    ) -> Result<u64, VoomError> {
        let limits = check.limits.as_ref();
        let result = sqlx::query(
            "INSERT INTO quality_checks (file_version_id, original_version_id, requested_at, \
                 job_id, limits, needs_review, failed) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(i64_from_u64(check.file_version.0, module_path!())?)
        .bind(i64_from_u64(check.original_version.0, module_path!())?)
        .bind(iso8601(now)?)
        .bind(
            check
                .job
                .map(|job| i64_from_u64(job.0, module_path!()))
                .transpose()?,
        )
        .bind(limits.map(|limits| json!(limits.require).to_string()))
        .bind(limits.is_some_and(|limits| limits.needs_review))
        .bind(&check.failed)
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

    /// The check that gets the scores of `ticket`.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn of_ticket_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket: TicketId,
    ) -> Result<Option<QualityCheckRecord>, VoomError> {
        let id: Option<i64> =
            sqlx::query_scalar("SELECT check_id FROM quality_check_scorers WHERE ticket_id = ?")
                .bind(i64_from_u64(ticket.0, module_path!())?)
                .fetch_optional(tx.raw_conn())
                .await
                .map_err(|error| VoomError::database_context("quality check of a ticket", error))?;
        match id {
            Some(id) => self.get_in_tx(tx, u64_from_i64(id, module_path!())?).await,
            None => Ok(None),
        }
    }

    /// Stores what the limits say, with the verdict of each scorer that has a limit.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be written.
    pub async fn record_verdict_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        check: u64,
        verdict: QualityVerdict,
        scorers: &[(&str, QualityVerdict)],
    ) -> Result<(), VoomError> {
        let failed = |error| VoomError::database_context("quality verdict update", error);
        let check = i64_from_u64(check, module_path!())?;
        sqlx::query("UPDATE quality_checks SET verdict = ? WHERE id = ?")
            .bind(verdict.as_str())
            .bind(check)
            .execute(tx.raw_conn())
            .await
            .map_err(failed)?;
        for (scorer, verdict) in scorers {
            sqlx::query(
                "UPDATE quality_check_scorers SET verdict = ? WHERE check_id = ? AND scorer = ?",
            )
            .bind(verdict.as_str())
            .bind(check)
            .bind(scorer)
            .execute(tx.raw_conn())
            .await
            .map_err(failed)?;
        }
        Ok(())
    }

    /// Stores what the user decided about a check.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written.
    pub async fn decide_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        check: u64,
        decision: QualityDecision,
    ) -> Result<(), VoomError> {
        let word = if decision.accepted {
            "accepted"
        } else {
            "rejected"
        };
        sqlx::query(
            "INSERT INTO quality_decisions (check_id, decision, decided_at) VALUES (?, ?, ?)",
        )
        .bind(i64_from_u64(check, module_path!())?)
        .bind(word)
        .bind(iso8601(decision.decided_at)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("quality_decisions insert", error))?;
        Ok(())
    }

    /// What was made of these originals and rejected, newest first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn list_rejected(
        &self,
        originals: &[FileVersionId],
    ) -> Result<Vec<RejectedConversion>, VoomError> {
        let ids = json!(originals.iter().map(|id| id.0).collect::<Vec<_>>()).to_string();
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT checks.original_version_id, decisions.decided_at \
             FROM quality_checks AS checks \
             JOIN quality_decisions AS decisions ON decisions.check_id = checks.id \
             WHERE decisions.decision = 'rejected' \
               AND checks.original_version_id IN (SELECT value FROM json_each(?)) \
             ORDER BY decisions.id DESC",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("rejected conversions", error))?;
        rows.into_iter()
            .map(|(original, decided_at)| {
                Ok(RejectedConversion {
                    original_version_id: FileVersionId(u64_from_i64(original, module_path!())?),
                    decided_at: parse_iso8601(&decided_at)?,
                })
            })
            .collect()
    }

    /// The newest check of a file version that had limits; with `decided`, the newest that has a
    /// verdict.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn newest_with_limits_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
        decided: bool,
    ) -> Result<Option<QualityCheckRecord>, VoomError> {
        let id: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(id) FROM quality_checks \
             WHERE file_version_id = ? AND limits IS NOT NULL AND (verdict IS NOT NULL OR NOT ?)",
        )
        .bind(i64_from_u64(version.0, module_path!())?)
        .bind(decided)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("quality check with limits", error))?;
        match id {
            Some(id) => self.get_in_tx(tx, u64_from_i64(id, module_path!())?).await,
            None => Ok(None),
        }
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

    /// All checks of a file version, newest first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn of_version_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Vec<QualityCheckRecord>, VoomError> {
        let rows =
            sqlx::query("SELECT * FROM quality_checks WHERE file_version_id = ? ORDER BY id DESC")
                .bind(i64_from_u64(version.0, module_path!())?)
                .fetch_all(tx.raw_conn())
                .await
                .map_err(|error| VoomError::database_context("quality_checks of a file", error))?;
        let mut checks = Vec::with_capacity(rows.len());
        for row in &rows {
            checks.push(with_scorers(tx, row).await?);
        }
        Ok(checks)
    }

    /// The tickets of checks of a file that wait for a worker, and can be leased by now.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn waiting_tickets_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
        now: OffsetDateTime,
    ) -> Result<Vec<TicketId>, VoomError> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT tickets.id FROM file_versions AS versions \
             JOIN quality_checks AS checks ON checks.file_version_id = versions.id \
             JOIN quality_check_scorers AS scorers ON scorers.check_id = checks.id \
             JOIN tickets ON tickets.id = scorers.ticket_id \
             WHERE versions.file_asset_id = ? AND tickets.state = 'ready' \
               AND tickets.next_eligible_at <= ? ORDER BY tickets.id",
        )
        .bind(i64_from_u64(asset.0, module_path!())?)
        .bind(iso8601(now)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("waiting quality checks", error))?;
        ids.into_iter()
            .map(|id| u64_from_i64(id, module_path!()).map(TicketId))
            .collect()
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
    /// first. `with_limits` leaves out checks without limits.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn newest_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: Option<FileVersionId>,
        with_limits: bool,
    ) -> Result<Vec<QualityCheckRecord>, VoomError> {
        let rows = sqlx::query(
            "SELECT * FROM quality_checks WHERE id IN (\
                 SELECT MAX(checks.id) FROM quality_checks AS checks \
                 JOIN file_versions AS versions ON versions.id = checks.file_version_id \
                 WHERE versions.retired_at IS NULL \
                     AND (?1 IS NULL OR checks.file_version_id = ?1) \
                     AND (checks.limits IS NOT NULL OR NOT ?2) GROUP BY checks.file_version_id) \
             ORDER BY id",
        )
        .bind(
            version
                .map(|id| i64_from_u64(id.0, module_path!()))
                .transpose()?,
        )
        .bind(with_limits)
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
    let limits: Option<String> = row.try_get("limits").map_err(row_err)?;
    let limits = match limits {
        Some(limits) => Some(CheckLimits {
            require: serde_json::from_str(&limits)
                .map_err(|error| VoomError::database_context("quality_checks limits", error))?,
            needs_review: row.try_get("needs_review").map_err(row_err)?,
        }),
        None => None,
    };
    let job: Option<i64> = row.try_get("job_id").map_err(row_err)?;
    Ok(QualityCheckRecord {
        id,
        job_id: job
            .map(|job| u64_from_i64(job, module_path!()).map(JobId))
            .transpose()?,
        limits,
        failed: row.try_get("failed").map_err(row_err)?,
        verdict: verdict(row)?,
        decision: newest_decision(tx, id).await?,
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
        verdict: verdict(row)?,
    })
}

async fn newest_decision(
    tx: &mut StoreTx<'_>,
    check: u64,
) -> Result<Option<QualityDecision>, VoomError> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT decision, decided_at FROM quality_decisions WHERE check_id = ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(i64_from_u64(check, module_path!())?)
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("quality_decisions get", error))?;
    row.map(|(decision, decided_at)| {
        Ok(QualityDecision {
            accepted: decision == "accepted",
            decided_at: parse_iso8601(&decided_at)?,
        })
    })
    .transpose()
}

fn verdict(row: &SqliteRow) -> Result<Option<QualityVerdict>, VoomError> {
    let verdict: Option<String> = row.try_get("verdict").map_err(row_err)?;
    verdict
        .map(|verdict| verdict.parse().map_err(VoomError::database))
        .transpose()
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
