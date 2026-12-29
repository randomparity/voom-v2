//! Originals replaced by their converted files, and originals put back (ADR 0184).

use serde_json::Value;
use sqlx::sqlite::{SqlitePool, SqliteRow};
use sqlx::{Row, Sqlite};
use time::{Duration, OffsetDateTime};
use voom_core::ids::OriginalSwapId;
use voom_core::{
    FileAssetId, FileVersionId, JobId, NodeId, ProviderRelativeLocator, StorageRootId, TicketId,
    VoomError,
};

use super::Repository;
use super::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601, u64_from_i64};
use super::use_leases::LeaseScope;
use crate::{StorePool, StoreTx};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginalSwapState {
    /// The agent is to replace the original.
    Replacing,
    /// The original is held and the converted file has its place.
    Held,
    /// The original was not replaced.
    Refused,
    /// The agent is to put the original back.
    Undoing,
    /// The original is back, and the converted file is held.
    Undone,
    /// The agent is to delete the held file.
    Deleting,
    /// The held file was deleted.
    Deleted,
}

/// What still works on a version of a file, as a table for a `WITH`. A ticket that waits is never
/// leased once its job has ended, so it is no work. Pictures for a report are none either until a worker
/// takes them: they can be left out, and must not keep the user from a decision about the file.
const WORK: &str = "live(id, payload) AS ( \
     SELECT tickets.id, payload FROM tickets LEFT JOIN jobs ON jobs.id = job_id \
     WHERE tickets.state = 'leased' \
        OR (tickets.state IN ('pending', 'ready') AND (jobs.state = 'open' OR (job_id IS NULL \
            AND tickets.kind <> 'synthetic.workflow.operation.take_pictures')))), \
     work(what, version_id) AS MATERIALIZED ( \
     SELECT 'record ' || id, \
            json_extract(payload, '$.rendered_payload.source_file_version_id') FROM live \
     UNION ALL \
     SELECT 'record ' || id, \
            json_extract(payload, '$.rendered_payload.original_file_version_id') FROM live \
     UNION ALL \
     SELECT 'job ' || jobs.id, starts.starting_file_version_id FROM jobs \
     JOIN workflow_file_run_starts starts ON starts.job_id = jobs.id \
     LEFT JOIN workflow_file_progress progress \
         ON progress.job_id = starts.job_id AND progress.branch_id = starts.branch_id \
     WHERE jobs.state = 'open' AND progress.state IS NOT 'terminal' \
     UNION ALL \
     SELECT 'delivery ' || id, source_file_version_id FROM artifact_commit_intents \
     WHERE state IN ('pending', 'authorized', 'recovery_required'))";

/// It begins with the rows that made the version. A query that began with the files of the jobs would
/// read the phases of a whole job for each of its files (#1372). `CROSS JOIN` keeps that order.
const IS_RESULT_OF_JOB_SQL: &str = "WITH made AS MATERIALIZED ( \
         SELECT job_id, branch_id, phase_ordinal FROM workflow_file_phase_summaries \
         WHERE produced_file_version_id = ?1 AND outcome = 'committed') \
     SELECT EXISTS (SELECT 1 FROM made \
         CROSS JOIN workflow_file_progress progress \
             ON progress.job_id = made.job_id AND progress.branch_id = made.branch_id \
         WHERE progress.state = 'terminal' AND progress.next_phase_ordinal > 0 \
           AND NOT EXISTS (SELECT 1 FROM workflow_file_phase_summaries phase \
               WHERE phase.job_id = made.job_id AND phase.branch_id = made.branch_id \
                 AND (phase.outcome = 'blocked' \
                      OR (phase.outcome = 'committed' \
                          AND phase.produced_file_version_id IS NOT NULL \
                          AND phase.phase_ordinal > made.phase_ordinal))))";

impl OriginalSwapState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Replacing => "replacing",
            Self::Held => "held",
            Self::Refused => "refused",
            Self::Undoing => "undoing",
            Self::Undone => "undone",
            Self::Deleting => "deleting",
            Self::Deleted => "deleted",
        }
    }

    fn parse(value: &str) -> Result<Self, VoomError> {
        [
            Self::Replacing,
            Self::Held,
            Self::Refused,
            Self::Undoing,
            Self::Undone,
            Self::Deleting,
            Self::Deleted,
        ]
        .into_iter()
        .find(|state| state.as_str() == value)
        .ok_or_else(|| VoomError::database(format!("original_swaps.state is {value:?}")))
    }

    /// Whether files may be moving.
    #[must_use]
    pub const fn is_moving(self) -> bool {
        matches!(self, Self::Replacing | Self::Undoing)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOriginalSwap {
    pub file_asset_id: FileAssetId,
    pub original_version_id: FileVersionId,
    pub converted_version_id: FileVersionId,
    /// The check of the converted file against its original.
    pub check_ticket_id: TicketId,
    pub storage_root_id: StorageRootId,
    pub original_locator: ProviderRelativeLocator,
    pub converted_root_id: StorageRootId,
    pub converted_locator: ProviderRelativeLocator,
    /// Where the converted file belongs after the replacement.
    pub title_locator: ProviderRelativeLocator,
}

/// Every address but `converted_locator` is in `storage_root_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginalSwap {
    pub id: OriginalSwapId,
    pub state: OriginalSwapState,
    /// The files were left neither here nor there, for `reason`.
    pub stuck: bool,
    pub reason: Option<String>,
    /// Goes up with every request of the user, so that the agent tries again.
    pub epoch: u64,
    pub file_asset_id: FileAssetId,
    pub original_version_id: FileVersionId,
    pub converted_version_id: FileVersionId,
    pub check_ticket_id: TicketId,
    pub storage_root_id: StorageRootId,
    pub original_locator: ProviderRelativeLocator,
    /// Where the original is held.
    pub held_locator: ProviderRelativeLocator,
    pub converted_root_id: StorageRootId,
    /// Where the converted file was before the replacement.
    pub converted_locator: ProviderRelativeLocator,
    pub title_locator: ProviderRelativeLocator,
    /// Where the converted file is held after the original was put back.
    pub undone_locator: ProviderRelativeLocator,
    pub requested_at: OffsetDateTime,
    pub held_at: Option<OffsetDateTime>,
    /// Since when the original is back and the converted file is held instead.
    pub undone_at: Option<OffsetDateTime>,
    /// The last request to delete the held file.
    pub deletion_tried_at: Option<OffsetDateTime>,
    /// The held file waits to be deleted. `state` changes only when the agent begins with it.
    pub deletion_requested: bool,
    pub changed_at: OffsetDateTime,
}

impl OriginalSwap {
    /// Whether the converted file has the original's place.
    #[must_use]
    pub const fn is_replaced(&self) -> bool {
        matches!(self.state, OriginalSwapState::Held) || self.is_original_going()
    }

    /// Whether the held original is being deleted or was deleted.
    #[must_use]
    pub const fn is_original_going(&self) -> bool {
        matches!(
            self.state,
            OriginalSwapState::Deleting | OriginalSwapState::Deleted
        ) && self.undone_at.is_none()
    }

    /// When the holding time began of the file that is held now.
    #[must_use]
    pub const fn holding_since(&self) -> Option<OffsetDateTime> {
        match self.state {
            OriginalSwapState::Held => self.held_at,
            OriginalSwapState::Undone => self.undone_at,
            _ => None,
        }
    }

    /// Until when the file that is held now stays at least, when originals of its storage root are
    /// held for `days`.
    #[must_use]
    pub fn held_until(&self, days: Option<u32>) -> Option<OffsetDateTime> {
        let (since, days) = self.holding_since().zip(days)?;
        Some(since + Duration::days(i64::from(days)))
    }
}

/// The held files of a storage root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldFiles {
    pub bytes: u64,
    /// How many files are being deleted or wait for it.
    pub deleting: u64,
}

#[derive(Debug, Clone)]
pub struct SqliteOriginalSwapRepo {
    pool: SqlitePool,
}

impl Repository for SqliteOriginalSwapRepo {}

impl SqliteOriginalSwapRepo {
    #[must_use]
    pub fn new(pool: StorePool) -> Self {
        Self {
            pool: pool.into_inner(),
        }
    }

    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written, also when the file has an
    /// open swap already, and [`VoomError::Config`] when an address with the names of this swap is
    /// not a valid one.
    pub async fn insert_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        new: &NewOriginalSwap,
        now: OffsetDateTime,
    ) -> Result<OriginalSwap, VoomError> {
        let next: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) + 1 FROM original_swaps")
            .fetch_one(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("original_swaps next id", error))?;
        let title = new.title_locator.as_str();
        let original = new.original_locator.as_str();
        let held = ProviderRelativeLocator::new(format!(".voom-held/{original}.{next}.voom-held"))?;
        let undone =
            ProviderRelativeLocator::new(format!(".voom-held/{title}.{next}.new.voom-held"))?;
        let timestamp = iso8601(now)?;
        let row = sqlx::query(
            "INSERT INTO original_swaps \
             (id, state, file_asset_id, original_version_id, converted_version_id, \
              check_ticket_id, storage_root_id, original_locator, held_locator, \
              converted_root_id, converted_locator, title_locator, undone_locator, \
              requested_at, changed_at) \
             VALUES (?1, 'replacing', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13) \
             RETURNING *",
        )
        .bind(next)
        .bind(number(new.file_asset_id.0)?)
        .bind(number(new.original_version_id.0)?)
        .bind(number(new.converted_version_id.0)?)
        .bind(number(new.check_ticket_id.0)?)
        .bind(number(new.storage_root_id.0)?)
        .bind(original)
        .bind(held.as_str())
        .bind(number(new.converted_root_id.0)?)
        .bind(new.converted_locator.as_str())
        .bind(title)
        .bind(undone.as_str())
        .bind(timestamp)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("original_swaps insert", error))?;
        decode(&row)
    }

    /// Write what can change of `swap`: state, stuck, reason, epoch, the request to delete and the
    /// times.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be written or is gone.
    pub async fn update_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        swap: &OriginalSwap,
    ) -> Result<(), VoomError> {
        let result = sqlx::query(
            "UPDATE original_swaps SET state = ?, stuck = ?, reason = ?, epoch = ?, held_at = ?, \
             undone_at = ?, deletion_tried_at = ?, deletion_requested = ?, changed_at = ? \
             WHERE id = ?",
        )
        .bind(swap.state.as_str())
        .bind(i64::from(swap.stuck))
        .bind(&swap.reason)
        .bind(number(swap.epoch)?)
        .bind(swap.held_at.map(iso8601).transpose()?)
        .bind(swap.undone_at.map(iso8601).transpose()?)
        .bind(swap.deletion_tried_at.map(iso8601).transpose()?)
        .bind(i64::from(swap.deletion_requested))
        .bind(iso8601(swap.changed_at)?)
        .bind(number(swap.id.0)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("original_swaps update", error))?;
        if result.rows_affected() == 1 {
            Ok(())
        } else {
            Err(VoomError::database(format!(
                "original_swaps row {} is gone",
                swap.id
            )))
        }
    }

    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn get_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: OriginalSwapId,
    ) -> Result<Option<OriginalSwap>, VoomError> {
        one(tx.raw_conn(), "id = ?", number(id.0)?).await
    }

    /// The newest swap of this file.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn latest(&self, asset: FileAssetId) -> Result<Option<OriginalSwap>, VoomError> {
        one(&self.pool, "file_asset_id = ?", number(asset.0)?).await
    }

    /// [`Self::latest`] in the caller's transaction.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn latest_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
    ) -> Result<Option<OriginalSwap>, VoomError> {
        one(tx.raw_conn(), "file_asset_id = ?", number(asset.0)?).await
    }

    /// A swap whose files may be moving in this storage root now. Stuck ones do not count: they
    /// stay as they are until somebody asks again.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn moving_in_root_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
    ) -> Result<Option<OriginalSwap>, VoomError> {
        one(
            tx.raw_conn(),
            "state IN ('replacing', 'undoing') AND stuck = 0 \
             AND ?1 IN (storage_root_id, converted_root_id)",
            number(root.0)?,
        )
        .await
    }

    /// The swaps an agent has to work on, oldest first. Stuck ones wait until somebody asks again.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn moving_for_owner_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        owner: NodeId,
    ) -> Result<Vec<OriginalSwap>, VoomError> {
        sqlx::query(
            "SELECT s.* FROM original_swaps s JOIN library_roots r ON r.id = s.storage_root_id \
             WHERE s.state IN ('replacing', 'undoing') AND s.stuck = 0 AND r.owner_node_id = ? \
             ORDER BY s.id",
        )
        .bind(number(owner.0)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("original_swaps of a node", error))?
        .iter()
        .map(decode)
        .collect()
    }

    /// The held file of this node that is being deleted, or else the one that waits longest for it.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the row cannot be read.
    pub async fn deleting_for_owner_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        owner: NodeId,
    ) -> Result<Option<OriginalSwap>, VoomError> {
        sqlx::query(
            "SELECT s.* FROM original_swaps s JOIN library_roots r ON r.id = s.storage_root_id \
             WHERE (s.state = 'deleting' OR s.deletion_requested = 1) AND r.owner_node_id = ? \
             ORDER BY s.deletion_requested, s.deletion_tried_at, s.id LIMIT 1",
        )
        .bind(number(owner.0)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("original_swaps to delete", error))?
        .as_ref()
        .map(decode)
        .transpose()
    }

    /// The held files whose holding time is over, or being deleted, oldest first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn due_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        now: OffsetDateTime,
    ) -> Result<Vec<OriginalSwap>, VoomError> {
        let rows = sqlx::query(
            "SELECT s.*, r.hold_originals_days AS days \
             FROM original_swaps s JOIN library_roots r ON r.id = s.storage_root_id \
             WHERE s.state = 'deleting' \
                OR (s.state IN ('held', 'undone') AND r.hold_originals_days IS NOT NULL) \
             ORDER BY s.id",
        )
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("original_swaps due", error))?;
        let mut due = Vec::new();
        for row in &rows {
            let swap = decode(row)?;
            let days: Option<u32> = row.try_get("days").map_err(row_err)?;
            let is_over = swap.held_until(days).is_some_and(|until| until <= now);
            if swap.state == OriginalSwapState::Deleting || is_over {
                due.push(swap);
            }
        }
        Ok(due)
    }

    /// When a held file was deleted last in this storage root.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn last_deletion_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
    ) -> Result<Option<OffsetDateTime>, VoomError> {
        let last: Option<String> = sqlx::query_scalar(
            "SELECT MAX(changed_at) FROM original_swaps \
             WHERE state = 'deleted' AND storage_root_id = ?",
        )
        .bind(number(root.0)?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("original_swaps deleted", error))?;
        last.as_deref().map(parse_iso8601).transpose()
    }

    /// How many bytes the held files of a storage root have, and how many of them are being
    /// deleted or wait for it.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn held_in_root_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
    ) -> Result<HeldFiles, VoomError> {
        let (bytes, deleting): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(versions.size_bytes), 0), \
                    COUNT(*) FILTER (WHERE s.state = 'deleting' OR s.deletion_requested = 1) \
             FROM original_swaps s JOIN file_versions versions ON versions.id = \
                 CASE WHEN s.undone_at IS NULL THEN s.original_version_id \
                      ELSE s.converted_version_id END \
             WHERE s.state IN ('held', 'undone', 'deleting') AND s.storage_root_id = ?",
        )
        .bind(number(root.0)?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("held files of a root", error))?;
        Ok(HeldFiles {
            bytes: u64_from_i64(bytes, module_path!())?,
            deleting: u64_from_i64(deleting, module_path!())?,
        })
    }

    /// The storage roots with the originals of the files that these versions are of.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn roots_of_originals_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        versions: &[FileVersionId],
    ) -> Result<Vec<StorageRootId>, VoomError> {
        let ids = Value::from(versions.iter().map(|id| id.0).collect::<Vec<_>>()).to_string();
        sqlx::query_scalar(
            "WITH assets(id) AS (SELECT DISTINCT file_asset_id FROM file_versions \
                 WHERE id IN (SELECT value FROM json_each(?))) \
             SELECT locations.storage_root_id FROM file_locations locations \
             JOIN file_versions versions ON versions.id = locations.file_version_id \
             WHERE versions.file_asset_id IN (SELECT id FROM assets) \
               AND versions.produced_from_version_id IS NULL \
               AND locations.retired_at IS NULL AND locations.storage_root_id IS NOT NULL \
             UNION \
             SELECT storage_root_id FROM original_swaps \
             WHERE file_asset_id IN (SELECT id FROM assets) AND undone_at IS NULL \
               AND state != 'refused' \
             ORDER BY 1",
        )
        .bind(ids)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("roots of originals", error))?
        .into_iter()
        .map(|id| u64_from_i64(id, module_path!()).map(StorageRootId))
        .collect()
    }

    /// What still works on a version of this file: a ticket, a job that has not finished it, or a
    /// delivery.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn work_on_file_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        asset: FileAssetId,
    ) -> Result<Option<String>, VoomError> {
        sqlx::query_scalar(&format!(
            "WITH {WORK} \
             SELECT what FROM work WHERE version_id IN \
                 (SELECT id FROM file_versions WHERE file_asset_id = ?) \
             LIMIT 1",
        ))
        .bind(number(asset.0)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("work on a file", error))
    }

    /// Whether a job made this version and got through all phases of its policy with it. A resume has
    /// the rows of the job before it. A run that began with the version and had nothing to do does not
    /// count: an earlier job can have left the file half converted. The cursor of a file that a resume
    /// left out is at the first phase.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn is_result_of_job_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<bool, VoomError> {
        sqlx::query_scalar(IS_RESULT_OF_JOB_SQL)
            .bind(number(version.0)?)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(|error| VoomError::database_context("result of a job", error))
    }

    /// Whether a step on the way from the original to this version chose its tracks.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn was_remuxed_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        version: FileVersionId,
    ) -> Result<bool, VoomError> {
        sqlx::query_scalar(
            "WITH RECURSIVE made(id) AS ( \
                 SELECT ?1 UNION \
                 SELECT versions.produced_from_version_id FROM file_versions versions \
                 JOIN made ON made.id = versions.id \
                 WHERE versions.produced_from_version_id IS NOT NULL) \
             SELECT EXISTS (SELECT 1 FROM workflow_file_phase_summaries phase \
                 JOIN made ON made.id = phase.produced_file_version_id \
                 JOIN json_each(phase.ticket_ids) step \
                 JOIN tickets ON tickets.id = step.value \
                 WHERE tickets.kind = 'synthetic.workflow.operation.remux' \
                   AND tickets.state = 'succeeded')",
        )
        .bind(number(version.0)?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("remuxes of a file", error))
    }

    /// The files a job worked on.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn files_of_job_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        job: JobId,
    ) -> Result<Vec<FileAssetId>, VoomError> {
        sqlx::query_scalar(
            "SELECT DISTINCT versions.file_asset_id FROM workflow_file_run_starts starts \
             JOIN file_versions versions ON versions.id = starts.starting_file_version_id \
             WHERE starts.job_id = ? ORDER BY versions.file_asset_id",
        )
        .bind(number(job.0)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("files of a job", error))?
        .into_iter()
        .map(|id| u64_from_i64(id, module_path!()).map(FileAssetId))
        .collect()
    }

    /// The swaps that put one of these originals back, newest first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn list_undone(
        &self,
        originals: &[FileVersionId],
    ) -> Result<Vec<OriginalSwap>, VoomError> {
        let ids = Value::from(originals.iter().map(|id| id.0).collect::<Vec<_>>()).to_string();
        sqlx::query(
            "SELECT * FROM original_swaps WHERE undone_at IS NOT NULL \
             AND original_version_id IN (SELECT value FROM json_each(?)) ORDER BY id DESC",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("original_swaps undone", error))?
        .iter()
        .map(decode)
        .collect()
    }

    /// The swaps of these files, or of all files, oldest first.
    ///
    /// # Errors
    /// Returns [`VoomError::Database`] when the rows cannot be read.
    pub async fn list_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        assets: Option<&[FileAssetId]>,
    ) -> Result<Vec<OriginalSwap>, VoomError> {
        let assets = assets
            .map(|ids| Value::from(ids.iter().map(|id| id.0).collect::<Vec<_>>()).to_string());
        sqlx::query(
            "SELECT * FROM original_swaps WHERE ?1 IS NULL \
             OR file_asset_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
        )
        .bind(assets)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("original_swaps list", error))?
        .iter()
        .map(decode)
        .collect()
    }
}

/// Goes back to an earlier version of each file whose later versions have no place any more, because
/// a scan found the converted file gone or changed. The newest version that is not retired is the one
/// that later runs work on, so the later versions are retired. A file that something still works on,
/// and one with an open replacement, waits for a later scan.
///
/// # Errors
/// Returns [`VoomError::Database`] when the rows cannot be read or written.
pub(crate) async fn return_to_earlier_versions_in_tx(
    tx: &mut StoreTx<'_>,
    now: OffsetDateTime,
) -> Result<(), VoomError> {
    let retired: Vec<i64> = sqlx::query_scalar(&format!(
        "WITH {WORK} \
         UPDATE file_versions SET retired_at = ?, epoch = epoch + 1 \
         WHERE retired_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM file_versions later \
               JOIN file_locations place ON place.file_version_id = later.id \
               WHERE later.file_asset_id = file_versions.file_asset_id \
                 AND later.id >= file_versions.id \
                 AND later.retired_at IS NULL AND place.retired_at IS NULL) \
           AND EXISTS (SELECT 1 FROM file_versions earlier \
               JOIN file_locations place ON place.file_version_id = earlier.id \
               WHERE earlier.file_asset_id = file_versions.file_asset_id \
                 AND earlier.retired_at IS NULL AND place.retired_at IS NULL) \
           AND NOT EXISTS (SELECT 1 FROM original_swaps swap \
               WHERE swap.file_asset_id = file_versions.file_asset_id \
                 AND swap.state NOT IN ('refused', 'undone', 'deleted')) \
           AND file_asset_id NOT IN (SELECT busy.file_asset_id FROM work \
               JOIN file_versions busy ON busy.id = work.version_id) \
         RETURNING id",
    ))
    .bind(iso8601(now)?)
    .fetch_all(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("return to earlier versions", error))?;
    for version in retired {
        tracing::info!(
            file_version_id = version,
            "the converted file is gone or has changed, so runs work on the file before it again"
        );
    }
    Ok(())
}

/// Why no new use lease can be given on `scope`: its files are being moved, or were left neither
/// here nor there, or the held one is being deleted.
pub(crate) async fn consult_original_swap_in_tx(
    tx: &mut StoreTx<'_>,
    scope: &LeaseScope,
) -> Result<Option<String>, VoomError> {
    let (assets, id) = match scope {
        LeaseScope::Asset(id) => ("SELECT ?1", id.0),
        LeaseScope::Bundle(id) => (
            "SELECT file_asset_id FROM asset_bundle_members WHERE bundle_id = ?1",
            id.0,
        ),
        LeaseScope::Version(id) => (
            "SELECT file_asset_id FROM file_versions WHERE id = ?1",
            id.0,
        ),
        LeaseScope::Location(id) => (
            "SELECT versions.file_asset_id FROM file_locations \
             JOIN file_versions versions ON versions.id = file_version_id \
             WHERE file_locations.id = ?1",
            id.0,
        ),
    };
    let swap = one(
        tx.raw_conn(),
        &format!("state IN ('replacing', 'undoing', 'deleting') AND file_asset_id IN ({assets})"),
        number(id)?,
    )
    .await?;
    Ok(swap.map(|swap| {
        format!(
            "replacement {} of the original ({})",
            swap.id,
            swap.state.as_str()
        )
    }))
}

/// The replacement that made this version take its original's place, while the original is held. An
/// undo still moves the file at that place, also one that somebody edited (ADR 0184).
pub(crate) async fn replacement_with_held_original_in_tx(
    tx: &mut StoreTx<'_>,
    converted: FileVersionId,
) -> Result<Option<OriginalSwap>, VoomError> {
    let condition = "state = 'held' AND converted_version_id = ?1";
    one(tx.raw_conn(), condition, number(converted.0)?).await
}

/// The newest row that matches `condition`, which takes one number.
async fn one<'e>(
    executor: impl sqlx::Executor<'e, Database = Sqlite>,
    condition: &str,
    value: i64,
) -> Result<Option<OriginalSwap>, VoomError> {
    sqlx::query(&format!(
        "SELECT * FROM original_swaps WHERE {condition} ORDER BY id DESC LIMIT 1"
    ))
    .bind(value)
    .fetch_optional(executor)
    .await
    .map_err(|error| VoomError::database_context("original_swaps get", error))?
    .as_ref()
    .map(decode)
    .transpose()
}

fn number(value: u64) -> Result<i64, VoomError> {
    i64_from_u64(value, module_path!())
}

fn decode(row: &SqliteRow) -> Result<OriginalSwap, VoomError> {
    let number = |column: &str| -> Result<u64, VoomError> {
        u64_from_i64(row.try_get(column).map_err(row_err)?, module_path!())
    };
    let text = |column: &str| row.try_get::<String, _>(column).map_err(row_err);
    let locator =
        |column: &'static str| ProviderRelativeLocator::parse_database(column, &text(column)?);
    let time = |column: &str| -> Result<Option<OffsetDateTime>, VoomError> {
        let value: Option<String> = row.try_get(column).map_err(row_err)?;
        value.as_deref().map(parse_iso8601).transpose()
    };
    Ok(OriginalSwap {
        id: OriginalSwapId(number("id")?),
        state: OriginalSwapState::parse(&text("state")?)?,
        stuck: number("stuck")? == 1,
        reason: row.try_get("reason").map_err(row_err)?,
        epoch: number("epoch")?,
        file_asset_id: FileAssetId(number("file_asset_id")?),
        original_version_id: FileVersionId(number("original_version_id")?),
        converted_version_id: FileVersionId(number("converted_version_id")?),
        check_ticket_id: TicketId(number("check_ticket_id")?),
        storage_root_id: StorageRootId(number("storage_root_id")?),
        original_locator: locator("original_locator")?,
        held_locator: locator("held_locator")?,
        converted_root_id: StorageRootId(number("converted_root_id")?),
        converted_locator: locator("converted_locator")?,
        title_locator: locator("title_locator")?,
        undone_locator: locator("undone_locator")?,
        requested_at: parse_iso8601(&text("requested_at")?)?,
        held_at: time("held_at")?,
        undone_at: time("undone_at")?,
        deletion_tried_at: time("deletion_tried_at")?,
        deletion_requested: number("deletion_requested")? == 1,
        changed_at: parse_iso8601(&text("changed_at")?)?,
    })
}

fn row_err(error: sqlx::Error) -> VoomError {
    map_row_err("original_swaps", error)
}

#[cfg(test)]
#[path = "original_swaps_test.rs"]
mod tests;
