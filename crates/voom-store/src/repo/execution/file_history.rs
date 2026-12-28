//! Everything stored about how a file came to be, for `voom file explain` (ADR 0168).

use serde_json::Value;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;
use voom_core::{
    FileVersionId, JobId, LeaseId, StorageRootId, TicketId, TicketOperation, VoomError, WorkerId,
};

use super::Repository;
use super::common::{i64_from_u64, map_row_err, parse_iso8601, u64_from_i64};
use crate::{StorePool, StoreTx};

/// A file version that is or was at the path asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAtPath {
    pub storage_root_id: StorageRootId,
    pub owner_node: Option<String>,
    pub file_version_id: FileVersionId,
    /// Whether it still is at that path, as far as the last scan knows.
    pub is_there: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionRecord {
    pub id: FileVersionId,
    pub produced_by: String,
    pub produced_from: Option<FileVersionId>,
    pub size_bytes: u64,
    pub content_hash: String,
    pub created_at: OffsetDateTime,
    pub retired_at: Option<OffsetDateTime>,
    pub paths: Vec<PathRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRecord {
    pub storage_root_id: StorageRootId,
    pub path: String,
    pub retired_at: Option<OffsetDateTime>,
}

/// One job's work on one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub job_id: JobId,
    pub job_state: String,
    pub created_at: OffsetDateTime,
    pub branch_id: String,
    /// The number of the file in its job, which also stands in its workflow IDs.
    pub input_ordinal: Option<u64>,
    pub starting_file_version_id: FileVersionId,
}

/// What a ticket worked on.
#[derive(Debug, Clone, PartialEq)]
pub struct TicketSource {
    pub job_id: JobId,
    pub file_version_id: FileVersionId,
    pub result: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkRecord {
    pub ticket_id: TicketId,
    pub operation: String,
    pub state: String,
    pub workflow_id: Option<String>,
    pub node_id: Option<String>,
    pub source_file_version_id: Option<FileVersionId>,
    pub result: Option<Value>,
    pub created_at: OffsetDateTime,
    pub state_changed_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    pub lease_id: LeaseId,
    pub worker_id: WorkerId,
    pub state: String,
    pub acquired_at: OffsetDateTime,
    pub released_at: Option<OffsetDateTime>,
    pub release_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureRecord {
    pub at: OffsetDateTime,
    pub class: Option<String>,
    pub reason: Option<String>,
}

/// Every method runs in the caller's transaction, so no pool is kept.
#[derive(Debug, Clone)]
pub struct SqliteFileHistoryRepo;

impl Repository for SqliteFileHistoryRepo {}

impl SqliteFileHistoryRepo {
    #[must_use]
    pub fn new(_pool: StorePool) -> Self {
        Self
    }

    /// Every version that is or was at an absolute path, on any root that contains it.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn files_at_path_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        path: &str,
        root: Option<StorageRootId>,
    ) -> Result<Vec<FileAtPath>, VoomError> {
        sqlx::query(
            "WITH roots AS ( \
                 SELECT library_roots.id, nodes.name AS node, \
                        rtrim(provider_locator, '/') || '/' AS prefix \
                 FROM library_roots LEFT JOIN nodes ON nodes.id = owner_node_id \
                 WHERE ?2 IS NULL OR library_roots.id = ?2) \
             SELECT roots.id AS root_id, roots.node, locations.file_version_id, \
                    MAX(locations.retired_at IS NULL) AS is_there \
             FROM roots CROSS JOIN file_locations locations \
                 ON locations.storage_root_id = roots.id \
                 AND locations.provider_relative_locator = substr(?1, length(prefix) + 1) \
             WHERE substr(?1, 1, length(prefix)) = prefix \
             GROUP BY roots.id, locations.file_version_id \
             ORDER BY roots.id, locations.file_version_id",
        )
        .bind(path)
        .bind(root.map(|root| id(root.0)).transpose()?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: find path", error))?
        .iter()
        .map(|row| {
            Ok(FileAtPath {
                storage_root_id: StorageRootId(number(row, "root_id")?),
                owner_node: column(row, "node")?,
                file_version_id: FileVersionId(number(row, "file_version_id")?),
                is_there: column(row, "is_there")?,
            })
        })
        .collect()
    }

    /// The given versions and all they were made from, newest first. With `descendants`, also all
    /// that was made from the given versions.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn versions_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        versions: &[FileVersionId],
        descendants: bool,
    ) -> Result<Vec<VersionRecord>, VoomError> {
        let rows = sqlx::query(
            "WITH RECURSIVE ancestors(id) AS ( \
                 SELECT value FROM json_each(?1) UNION \
                 SELECT parent.produced_from_version_id FROM ancestors \
                 JOIN file_versions parent ON parent.id = ancestors.id \
                 WHERE parent.produced_from_version_id IS NOT NULL), \
             descendants(id) AS ( \
                 SELECT value FROM json_each(?1) WHERE ?2 UNION \
                 SELECT child.id FROM descendants \
                 JOIN file_versions child ON child.produced_from_version_id = descendants.id), \
             family(id) AS (SELECT id FROM ancestors UNION SELECT id FROM descendants) \
             SELECT * FROM file_versions WHERE id IN (SELECT id FROM family) ORDER BY id DESC",
        )
        .bind(ids(versions)?)
        .bind(descendants)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: versions", error))?;
        let mut found = Vec::with_capacity(rows.len());
        for row in &rows {
            let version = FileVersionId(number(row, "id")?);
            found.push(VersionRecord {
                id: version,
                produced_by: column(row, "produced_by")?,
                produced_from: optional_number(row, "produced_from_version_id")?.map(FileVersionId),
                size_bytes: number(row, "size_bytes")?,
                content_hash: column(row, "content_hash")?,
                created_at: time(row, "created_at")?,
                retired_at: optional_time(row, "retired_at")?,
                paths: paths(tx, version).await?,
            });
        }
        Ok(found)
    }

    /// The jobs that worked on one of the versions, newest first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn runs_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        versions: &[FileVersionId],
    ) -> Result<Vec<RunRecord>, VoomError> {
        sqlx::query(
            "SELECT jobs.id, jobs.state, jobs.created_at, starts.branch_id, \
                    starts.starting_file_version_id, progress.input_ordinal \
             FROM workflow_file_run_starts starts JOIN jobs ON jobs.id = starts.job_id \
             LEFT JOIN workflow_file_progress progress \
                 ON progress.job_id = starts.job_id AND progress.branch_id = starts.branch_id \
             WHERE starts.starting_file_version_id IN (SELECT value FROM json_each(?)) \
             ORDER BY jobs.id DESC, starts.branch_id",
        )
        .bind(ids(versions)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: runs", error))?
        .iter()
        .map(|row| {
            Ok(RunRecord {
                job_id: JobId(number(row, "id")?),
                job_state: column(row, "state")?,
                created_at: time(row, "created_at")?,
                branch_id: column(row, "branch_id")?,
                input_ordinal: optional_number(row, "input_ordinal")?,
                starting_file_version_id: FileVersionId(number(row, "starting_file_version_id")?),
            })
        })
        .collect()
    }

    /// One job's tickets for one of its files, newest first. A ticket whose workflow ID holds no
    /// file number is of the file when its source is one of `versions`.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn work_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        run: &RunRecord,
        versions: &[FileVersionId],
    ) -> Result<Vec<WorkRecord>, VoomError> {
        sqlx::query(
            "SELECT * FROM ( \
                 SELECT id, kind, state, result, created_at, state_changed_at, \
                     json_extract(payload, '$.workflow_id') AS workflow_id, \
                     json_extract(payload, '$.node_id') AS node_id, \
                     json_extract(payload, '$.rendered_payload.source_file_version_id') \
                         AS source_id \
                 FROM tickets WHERE job_id = ?1) \
             WHERE workflow_id GLOB 'workflow-' || ?1 || '-file-' || ?2 || '-phase-*' \
                 OR (workflow_id NOT GLOB 'workflow-' || ?1 || '-file-*' \
                     AND source_id IN (SELECT value FROM json_each(?3))) \
             ORDER BY id DESC",
        )
        .bind(id(run.job_id.0)?)
        .bind(run.input_ordinal.map(id).transpose()?)
        .bind(ids(versions)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: work", error))?
        .iter()
        .map(work)
        .collect()
    }

    /// The work of `kind` that compared one of the versions with its original, newest first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn checks_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        kind: &TicketOperation,
        versions: &[FileVersionId],
    ) -> Result<Vec<WorkRecord>, VoomError> {
        sqlx::query(
            "SELECT * FROM ( \
                 SELECT id, kind, state, result, created_at, state_changed_at, \
                     json_extract(payload, '$.workflow_id') AS workflow_id, \
                     json_extract(payload, '$.node_id') AS node_id, \
                     json_extract(payload, '$.rendered_payload.source_file_version_id') \
                         AS source_id \
                 FROM tickets \
                 WHERE kind = ?) \
             WHERE source_id IN (SELECT value FROM json_each(?)) ORDER BY id DESC",
        )
        .bind(kind.as_str())
        .bind(ids(versions)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: checks", error))?
        .iter()
        .map(work)
        .collect()
    }

    /// The video settings of every encode that `version` comes from, itself or through the versions
    /// between it and its original, the newest first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn encode_profiles_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Vec<Value>, VoomError> {
        sqlx::query_scalar::<_, String>(
            "WITH RECURSIVE steps(id, parent) AS ( \
                 SELECT id, produced_from_version_id FROM file_versions WHERE id = ? \
                 UNION ALL \
                 SELECT made.id, made.produced_from_version_id \
                 FROM steps JOIN file_versions made ON made.id = steps.parent) \
             SELECT json_extract(tickets.payload, '$.rendered_payload.resolved_profile') AS profile \
             FROM steps CROSS JOIN workflow_file_phase_summaries AS phases \
                 ON phases.produced_file_version_id = steps.id AND phases.outcome = 'committed' \
             CROSS JOIN json_each(phases.ticket_ids) AS worked \
             CROSS JOIN tickets ON tickets.id = worked.value \
             WHERE tickets.kind = 'synthetic.workflow.operation.transcode_video' \
                 AND json_extract(tickets.result, '$.status') = 'transcoded' \
                 AND profile IS NOT NULL \
             ORDER BY tickets.id DESC",
        )
        .bind(id(version.0)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: encodes", error))?
        .iter()
        .map(|profile| json(profile))
        .collect()
    }

    /// The job and file version a ticket worked on, and its stored result.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn ticket_source_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket_id: TicketId,
    ) -> Result<Option<TicketSource>, VoomError> {
        let row = sqlx::query(
            "SELECT job_id, result, \
                    json_extract(payload, '$.rendered_payload.source_file_version_id') AS source_id \
             FROM tickets WHERE id = ?",
        )
        .bind(id(ticket_id.0)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: ticket", error))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let (Some(job_id), Some(source)) = (
            optional_number(&row, "job_id")?,
            optional_number(&row, "source_id")?,
        ) else {
            return Ok(None);
        };
        Ok(Some(TicketSource {
            job_id: JobId(job_id),
            file_version_id: FileVersionId(source),
            result: stored_result(&row)?,
        }))
    }

    /// The attempts at a ticket, in the order they began.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn attempts_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket_id: TicketId,
    ) -> Result<Vec<AttemptRecord>, VoomError> {
        sqlx::query("SELECT * FROM leases WHERE ticket_id = ? ORDER BY id")
            .bind(id(ticket_id.0)?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("file history: attempts", error))?
            .iter()
            .map(|row| {
                Ok(AttemptRecord {
                    lease_id: LeaseId(number(row, "id")?),
                    worker_id: WorkerId(number(row, "worker_id")?),
                    state: column(row, "state")?,
                    acquired_at: time(row, "acquired_at")?,
                    released_at: optional_time(row, "released_at")?,
                    release_reason: column(row, "release_reason")?,
                })
            })
            .collect()
    }

    /// Why a ticket failed, each time it did.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn failures_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        ticket_id: TicketId,
    ) -> Result<Vec<FailureRecord>, VoomError> {
        sqlx::query(
            "SELECT occurred_at, json_extract(payload, '$.class') AS class, \
                    json_extract(payload, '$.reason') AS reason \
             FROM events WHERE subject_type = 'ticket' AND subject_id = ? \
                 AND kind IN ('ticket.failed_retriable', 'ticket.failed_terminal') \
             ORDER BY occurred_at, event_id",
        )
        .bind(id(ticket_id.0)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: failures", error))?
        .iter()
        .map(|row| {
            Ok(FailureRecord {
                at: time(row, "occurred_at")?,
                class: column(row, "class")?,
                reason: column(row, "reason")?,
            })
        })
        .collect()
    }

    /// The newest probed facts of a file version, without the raw `ffprobe` output.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn newest_facts_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<Option<Value>, VoomError> {
        sqlx::query_scalar::<_, String>(
            "SELECT json_remove(payload, '$.raw') FROM media_snapshots \
             WHERE file_version_id = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(id(version.0)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: newest facts", error))?
        .map(|facts| json(&facts))
        .transpose()
    }

    /// The probed facts of a media snapshot, without the raw `ffprobe` output.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn facts_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        media_snapshot_id: voom_core::MediaSnapshotId,
    ) -> Result<Option<Value>, VoomError> {
        sqlx::query_scalar::<_, String>(
            "SELECT json_remove(payload, '$.raw') FROM media_snapshots WHERE id = ?",
        )
        .bind(id(media_snapshot_id.0)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("file history: facts", error))?
        .map(|facts| json(&facts))
        .transpose()
    }
}

async fn paths(tx: &mut StoreTx<'_>, version: FileVersionId) -> Result<Vec<PathRecord>, VoomError> {
    sqlx::query(
        "SELECT storage_root_id, locations.retired_at, \
                rtrim(provider_locator, '/') || '/' || provider_relative_locator AS path \
         FROM file_locations locations JOIN library_roots roots ON roots.id = storage_root_id \
         WHERE file_version_id = ? ORDER BY locations.id",
    )
    .bind(id(version.0)?)
    .fetch_all(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("file history: paths", error))?
    .iter()
    .map(|row| {
        Ok(PathRecord {
            storage_root_id: StorageRootId(number(row, "storage_root_id")?),
            path: column(row, "path")?,
            retired_at: optional_time(row, "retired_at")?,
        })
    })
    .collect()
}

fn stored_result(row: &SqliteRow) -> Result<Option<Value>, VoomError> {
    column::<Option<String>>(row, "result")?
        .map(|result| json(&result))
        .transpose()
}

fn work(row: &SqliteRow) -> Result<WorkRecord, VoomError> {
    Ok(WorkRecord {
        ticket_id: TicketId(number(row, "id")?),
        operation: column(row, "kind")?,
        state: column(row, "state")?,
        workflow_id: column(row, "workflow_id")?,
        node_id: column(row, "node_id")?,
        source_file_version_id: optional_number(row, "source_id")?.map(FileVersionId),
        result: stored_result(row)?,
        created_at: time(row, "created_at")?,
        state_changed_at: time(row, "state_changed_at")?,
    })
}

fn id(value: u64) -> Result<i64, VoomError> {
    i64_from_u64(value, module_path!())
}

fn ids(versions: &[FileVersionId]) -> Result<String, VoomError> {
    let ids: Vec<u64> = versions.iter().map(|version| version.0).collect();
    serde_json::to_string(&ids)
        .map_err(|error| VoomError::Internal(format!("encode file versions: {error}")))
}

fn json(text: &str) -> Result<Value, VoomError> {
    serde_json::from_str(text)
        .map_err(|error| VoomError::database_context("file history: stored JSON", error))
}

fn column<'r, T>(row: &'r SqliteRow, name: &str) -> Result<T, VoomError>
where
    T: sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>,
{
    row.try_get(name)
        .map_err(|error| map_row_err("file history", error))
}

fn number(row: &SqliteRow, name: &str) -> Result<u64, VoomError> {
    u64_from_i64(column(row, name)?, module_path!())
}

fn optional_number(row: &SqliteRow, name: &str) -> Result<Option<u64>, VoomError> {
    column::<Option<i64>>(row, name)?
        .map(|value| u64_from_i64(value, module_path!()))
        .transpose()
}

fn time(row: &SqliteRow, name: &str) -> Result<OffsetDateTime, VoomError> {
    parse_iso8601(&column::<String>(row, name)?)
}

fn optional_time(row: &SqliteRow, name: &str) -> Result<Option<OffsetDateTime>, VoomError> {
    column::<Option<String>>(row, name)?
        .map(|value| parse_iso8601(&value))
        .transpose()
}

#[cfg(test)]
#[path = "file_history_test.rs"]
mod tests;
