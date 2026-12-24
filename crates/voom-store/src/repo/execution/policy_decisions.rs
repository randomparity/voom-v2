//! What each run decided for each file and policy statement (ADR 0168).

use serde_json::Value;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;
use voom_core::{FileVersionId, JobId, MediaSnapshotId, PolicyVersionId, VoomError};

use super::Repository;
use super::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601, u64_from_i64};
use crate::{StorePool, StoreTx};

/// The file and phase a set of decisions was made for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionSubject {
    pub job_id: JobId,
    pub branch_id: String,
    pub phase_ordinal: u32,
    pub phase_name: String,
    pub policy_version_id: Option<PolicyVersionId>,
    pub file_version_id: FileVersionId,
    pub media_snapshot_id: MediaSnapshotId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatementDecision {
    pub location: String,
    pub kind: String,
    pub statement: Value,
    pub conditions: Value,
    pub outcome: String,
    pub reason: String,
    pub settings: Option<Value>,
    pub node_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordedDecision {
    pub subject: DecisionSubject,
    pub statement_ordinal: u32,
    pub decision: StatementDecision,
    pub created_at: OffsetDateTime,
}

/// Every method runs in the caller's transaction, so no pool is kept.
#[derive(Debug, Clone)]
pub struct SqlitePolicyDecisionRepo;

impl Repository for SqlitePolicyDecisionRepo {}

impl SqlitePolicyDecisionRepo {
    #[must_use]
    pub fn new(_pool: StorePool) -> Self {
        Self
    }

    /// Store the decisions for one file and phase, in statement order. A decision already
    /// stored is kept.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when a row cannot be written.
    pub async fn record_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        subject: &DecisionSubject,
        decisions: &[StatementDecision],
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        let created_at = iso8601(now)?;
        for (ordinal, decision) in decisions.iter().enumerate() {
            sqlx::query(
                "INSERT INTO policy_decisions \
                 (job_id, branch_id, phase_ordinal, phase_name, statement_ordinal, \
                  policy_version_id, file_version_id, media_snapshot_id, location, kind, \
                  statement, conditions, outcome, reason, settings, node_id, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(job_id, branch_id, phase_ordinal, statement_ordinal) DO NOTHING",
            )
            .bind(id(subject.job_id.0)?)
            .bind(&subject.branch_id)
            .bind(i64::from(subject.phase_ordinal))
            .bind(&subject.phase_name)
            .bind(ordinal_i64(ordinal)?)
            .bind(
                subject
                    .policy_version_id
                    .map(|version| id(version.0))
                    .transpose()?,
            )
            .bind(id(subject.file_version_id.0)?)
            .bind(id(subject.media_snapshot_id.0)?)
            .bind(&decision.location)
            .bind(&decision.kind)
            .bind(decision.statement.to_string())
            .bind(decision.conditions.to_string())
            .bind(&decision.outcome)
            .bind(&decision.reason)
            .bind(decision.settings.as_ref().map(Value::to_string))
            .bind(&decision.node_id)
            .bind(&created_at)
            .execute(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("policy_decisions insert", error))?;
        }
        Ok(())
    }

    /// Store which policy version a job runs.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written.
    pub async fn set_job_policy_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        job_id: JobId,
        policy_version_id: PolicyVersionId,
    ) -> Result<(), VoomError> {
        sqlx::query("UPDATE jobs SET policy_version_id = ? WHERE id = ?")
            .bind(id(policy_version_id.0)?)
            .bind(id(job_id.0)?)
            .execute(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("jobs set policy version", error))?;
        Ok(())
    }

    /// The label of the policy version a job runs, e.g. `movies v3`.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn job_policy_label_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        job_id: JobId,
    ) -> Result<Option<String>, VoomError> {
        sqlx::query_scalar(
            "SELECT documents.slug || ' v' || versions.version_number FROM jobs \
             JOIN policy_versions versions ON versions.id = jobs.policy_version_id \
             JOIN policy_documents documents ON documents.id = versions.policy_document_id \
             WHERE jobs.id = ?",
        )
        .bind(id(job_id.0)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("jobs policy label", error))
    }

    /// The encoder settings an earlier conversion wrote into a file, from its latest probe.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn source_encoder_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        file_version_id: FileVersionId,
    ) -> Result<Option<String>, VoomError> {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT json_extract(payload, '$.container.voom_encoder') FROM media_snapshots \
             WHERE file_version_id = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(id(file_version_id.0)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map(Option::flatten)
        .map_err(|error| VoomError::database_context("media_snapshots voom_encoder", error))
    }

    /// The decisions one job made for one of its files, in the order they were made.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn list_for_branch_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        job_id: JobId,
        branch_id: &str,
    ) -> Result<Vec<RecordedDecision>, VoomError> {
        sqlx::query(
            "SELECT * FROM policy_decisions WHERE job_id = ? AND branch_id = ? \
             ORDER BY phase_ordinal, statement_ordinal",
        )
        .bind(id(job_id.0)?)
        .bind(branch_id)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("policy_decisions list", error))?
        .iter()
        .map(decode)
        .collect()
    }

    /// The decision that led a job to one plan node for a file version.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn find_for_node_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        job_id: JobId,
        file_version_id: FileVersionId,
        node_id: &str,
    ) -> Result<Option<RecordedDecision>, VoomError> {
        sqlx::query(
            "SELECT * FROM policy_decisions \
             WHERE job_id = ? AND file_version_id = ? AND node_id = ? ORDER BY id LIMIT 1",
        )
        .bind(id(job_id.0)?)
        .bind(id(file_version_id.0)?)
        .bind(node_id)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("policy_decisions by node", error))?
        .as_ref()
        .map(decode)
        .transpose()
    }
}

fn id(value: u64) -> Result<i64, VoomError> {
    i64_from_u64(value, module_path!())
}

fn ordinal_i64(value: usize) -> Result<i64, VoomError> {
    i64::try_from(value)
        .map_err(|error| VoomError::Internal(format!("statement ordinal overflow: {error}")))
}

fn decode(row: &SqliteRow) -> Result<RecordedDecision, VoomError> {
    let number = |column: &str| -> Result<u64, VoomError> {
        u64_from_i64(row.try_get(column).map_err(row_err)?, module_path!())
    };
    let text = |column: &str| row.try_get::<String, _>(column).map_err(row_err);
    let json = |column: &str, value: &str| {
        serde_json::from_str(value).map_err(|error| {
            VoomError::database_context(format!("policy_decisions {column}"), error)
        })
    };
    let settings = row
        .try_get::<Option<String>, _>("settings")
        .map_err(row_err)?;
    let policy_version_id = row
        .try_get::<Option<i64>, _>("policy_version_id")
        .map_err(row_err)?
        .map(|value| u64_from_i64(value, module_path!()).map(PolicyVersionId))
        .transpose()?;
    Ok(RecordedDecision {
        subject: DecisionSubject {
            job_id: JobId(number("job_id")?),
            branch_id: text("branch_id")?,
            phase_ordinal: row.try_get("phase_ordinal").map_err(row_err)?,
            phase_name: text("phase_name")?,
            policy_version_id,
            file_version_id: FileVersionId(number("file_version_id")?),
            media_snapshot_id: MediaSnapshotId(number("media_snapshot_id")?),
        },
        statement_ordinal: row.try_get("statement_ordinal").map_err(row_err)?,
        decision: StatementDecision {
            location: text("location")?,
            kind: text("kind")?,
            statement: json("statement", &text("statement")?)?,
            conditions: json("conditions", &text("conditions")?)?,
            outcome: text("outcome")?,
            reason: text("reason")?,
            settings: settings.map(|value| json("settings", &value)).transpose()?,
            node_id: row.try_get("node_id").map_err(row_err)?,
        },
        created_at: parse_iso8601(&text("created_at")?)?,
    })
}

fn row_err(error: sqlx::Error) -> VoomError {
    map_row_err("policy_decisions", error)
}

#[cfg(test)]
#[path = "policy_decisions_test.rs"]
mod tests;
