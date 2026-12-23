//! Records of the media tools workers ran (ADR 0167).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;
use voom_core::{
    FileVersionId, LeaseId, NodeId, ScanSessionId, StorageRootId, TicketId, VoomError, WorkerId,
};

use super::Repository;
use super::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601, u64_from_i64};
use crate::{StorePool, StoreTx};

/// What a run belongs to. Everything is absent for a worker's startup check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolRunSubject {
    pub lease: Option<(LeaseId, TicketId)>,
    pub scan_session_id: Option<ScanSessionId>,
    pub storage_root_id: Option<StorageRootId>,
    pub relative_path: Option<String>,
    pub file_version_id: Option<FileVersionId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCommand {
    pub purpose: String,
    pub tool: String,
    pub tool_version: Option<String>,
    pub program: String,
    pub args: Vec<String>,
    pub cuda_visible_devices: Option<String>,
    pub started_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewToolRun {
    pub run_id: String,
    pub node_id: NodeId,
    pub worker_id: WorkerId,
    pub subject: ToolRunSubject,
    pub command: ToolCommand,
    pub late: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRunResult {
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub failure: Option<String>,
    pub log_tail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRun {
    pub run_id: String,
    pub node_id: NodeId,
    pub worker_id: WorkerId,
    pub subject: ToolRunSubject,
    pub command: ToolCommand,
    /// Absent when no result was received.
    pub result: Option<ToolRunResult>,
    pub late: bool,
}

/// Every method runs in the caller's transaction, so no pool is kept.
#[derive(Debug, Clone)]
pub struct SqliteToolRunRepo;

impl Repository for SqliteToolRunRepo {}

impl SqliteToolRunRepo {
    #[must_use]
    pub fn new(_pool: StorePool) -> Self {
        Self
    }

    /// Store a run that is starting. Returns `false` when it is already stored.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written.
    pub async fn start_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        run: &NewToolRun,
    ) -> Result<bool, VoomError> {
        let args = serde_json::to_string(&run.command.args)
            .map_err(|error| VoomError::Internal(format!("encode tool arguments: {error}")))?;
        let (lease_id, ticket_id) = run.subject.lease.unzip();
        let inserted = sqlx::query(
            "INSERT INTO tool_runs \
             (run_id, node_id, worker_id, lease_id, ticket_id, scan_session_id, \
              storage_root_id, relative_path, file_version_id, purpose, tool, tool_version, \
              program, args, cuda_visible_devices, started_at, late) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(run_id) DO NOTHING",
        )
        .bind(&run.run_id)
        .bind(id(run.node_id.0)?)
        .bind(id(run.worker_id.0)?)
        .bind(lease_id.map(|lease| id(lease.0)).transpose()?)
        .bind(ticket_id.map(|ticket| id(ticket.0)).transpose()?)
        .bind(optional_id(
            run.subject.scan_session_id.map(|session| session.0),
        )?)
        .bind(optional_id(run.subject.storage_root_id.map(|root| root.0))?)
        .bind(&run.subject.relative_path)
        .bind(optional_id(
            run.subject.file_version_id.map(|version| version.0),
        )?)
        .bind(&run.command.purpose)
        .bind(&run.command.tool)
        .bind(&run.command.tool_version)
        .bind(&run.command.program)
        .bind(args)
        .bind(&run.command.cuda_visible_devices)
        .bind(iso8601(run.command.started_at)?)
        .bind(run.late)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("tool_runs start", error))?;
        Ok(inserted.rows_affected() == 1)
    }

    /// Store the result of a run `worker_id` started. Returns `false` when there is no such run,
    /// or it already has a result.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written.
    pub async fn finish_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        run_id: &str,
        worker_id: WorkerId,
        result: &ToolRunResult,
        late: bool,
    ) -> Result<bool, VoomError> {
        let updated = sqlx::query(
            "UPDATE tool_runs SET duration_ms = ?, exit_code = ?, signal = ?, failure = ?, \
                 log_tail = ?, late = max(late, ?) \
             WHERE run_id = ? AND worker_id = ? AND duration_ms IS NULL",
        )
        .bind(id(result.duration_ms)?)
        .bind(result.exit_code)
        .bind(result.signal)
        .bind(&result.failure)
        .bind(&result.log_tail)
        .bind(late)
        .bind(run_id)
        .bind(id(worker_id.0)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("tool_runs finish", error))?;
        Ok(updated.rows_affected() == 1)
    }

    /// Name the file version a scan found at `relative_path`.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be written.
    pub async fn bind_scanned_file_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        session: ScanSessionId,
        relative_path: &str,
        file_version_id: FileVersionId,
    ) -> Result<(), VoomError> {
        sqlx::query(
            "UPDATE tool_runs SET file_version_id = ? \
             WHERE scan_session_id = ? AND relative_path = ?",
        )
        .bind(id(file_version_id.0)?)
        .bind(id(session.0)?)
        .bind(relative_path)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("tool_runs bind scanned file", error))?;
        Ok(())
    }

    /// The runs of one lease, in the order they started.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn list_for_lease_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        lease_id: LeaseId,
    ) -> Result<Vec<ToolRun>, VoomError> {
        sqlx::query("SELECT * FROM tool_runs WHERE lease_id = ? ORDER BY id")
            .bind(id(lease_id.0)?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("tool_runs list for lease", error))?
            .iter()
            .map(decode)
            .collect()
    }

    /// The runs of scans that found one of the file versions, in the order they started.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn list_scans_of_files_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        versions: &[FileVersionId],
    ) -> Result<Vec<ToolRun>, VoomError> {
        let mut runs = Vec::new();
        for version in versions {
            let rows = sqlx::query(
                "SELECT * FROM tool_runs \
                 WHERE file_version_id = ? AND scan_session_id IS NOT NULL ORDER BY id",
            )
            .bind(id(version.0)?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("tool_runs list for file", error))?;
            for row in &rows {
                runs.push(decode(row)?);
            }
        }
        Ok(runs)
    }

    /// The runs with the given run IDs, in that order. An unknown ID is left out.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn list_by_run_ids_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        run_ids: &[String],
    ) -> Result<Vec<ToolRun>, VoomError> {
        let mut runs = Vec::new();
        for run_id in run_ids {
            let row = sqlx::query("SELECT * FROM tool_runs WHERE run_id = ?")
                .bind(run_id)
                .fetch_optional(tx.raw_conn())
                .await
                .map_err(|error| VoomError::database_context("tool_runs by run ID", error))?;
            if let Some(row) = &row {
                runs.push(decode(row)?);
            }
        }
        Ok(runs)
    }
}

fn id(value: u64) -> Result<i64, VoomError> {
    i64_from_u64(value, module_path!())
}

fn optional_id(value: Option<u64>) -> Result<Option<i64>, VoomError> {
    value.map(id).transpose()
}

fn decode(row: &SqliteRow) -> Result<ToolRun, VoomError> {
    let number = |column: &str| -> Result<u64, VoomError> {
        u64_from_i64(row.try_get(column).map_err(row_err)?, module_path!())
    };
    let optional_number = |column: &str| -> Result<Option<u64>, VoomError> {
        row.try_get::<Option<i64>, _>(column)
            .map_err(row_err)?
            .map(|value| u64_from_i64(value, module_path!()))
            .transpose()
    };
    let text = |column: &str| row.try_get::<String, _>(column).map_err(row_err);
    let optional_text = |column: &str| row.try_get::<Option<String>, _>(column).map_err(row_err);
    let result = match optional_number("duration_ms")? {
        None => None,
        Some(duration_ms) => Some(ToolRunResult {
            duration_ms,
            exit_code: row.try_get("exit_code").map_err(row_err)?,
            signal: row.try_get("signal").map_err(row_err)?,
            failure: optional_text("failure")?,
            log_tail: text("log_tail")?,
        }),
    };
    Ok(ToolRun {
        run_id: text("run_id")?,
        node_id: NodeId(number("node_id")?),
        worker_id: WorkerId(number("worker_id")?),
        subject: ToolRunSubject {
            lease: optional_number("lease_id")?
                .map(LeaseId)
                .zip(optional_number("ticket_id")?.map(TicketId)),
            scan_session_id: optional_number("scan_session_id")?.map(ScanSessionId),
            storage_root_id: optional_number("storage_root_id")?.map(StorageRootId),
            relative_path: optional_text("relative_path")?,
            file_version_id: optional_number("file_version_id")?.map(FileVersionId),
        },
        command: ToolCommand {
            purpose: text("purpose")?,
            tool: text("tool")?,
            tool_version: optional_text("tool_version")?,
            program: text("program")?,
            args: serde_json::from_str(&text("args")?)
                .map_err(|error| VoomError::database_context("tool_runs args", error))?,
            cuda_visible_devices: optional_text("cuda_visible_devices")?,
            started_at: parse_iso8601(&text("started_at")?)?,
        },
        result,
        late: row.try_get("late").map_err(row_err)?,
    })
}

fn row_err(error: sqlx::Error) -> VoomError {
    map_row_err("tool_runs", error)
}

#[cfg(test)]
#[path = "tool_runs_test.rs"]
mod tests;
