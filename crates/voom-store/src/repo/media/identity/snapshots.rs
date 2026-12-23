use super::super::common::{
    i64_from_u64, iso8601, map_row_err, parse_iso8601, serialize_json, u64_from_i64,
};
use super::SqliteIdentityRepo;
use crate::StoreTx;
use serde_json::Value as JsonValue;
use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{FileVersionId, MediaSnapshotId, VoomError, WorkerId};

#[derive(Debug, Clone)]
pub struct NewMediaSnapshot {
    pub file_version_id: FileVersionId,
    pub probed_by: Option<WorkerId>,
    pub probed_at: OffsetDateTime,
    pub payload: JsonValue,
}

#[derive(Debug, Clone)]
pub struct MediaSnapshot {
    pub id: MediaSnapshotId,
    pub file_version_id: FileVersionId,
    pub probed_by: Option<WorkerId>,
    pub probed_at: OffsetDateTime,
    pub payload: JsonValue,
}

/// Prepared snapshot IDs for one set-based provenance lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSnapshotFileVersionQuery {
    encoded_ids: Option<String>,
}

impl MediaSnapshotFileVersionQuery {
    /// Sort, deduplicate, and encode snapshot IDs before transaction entry.
    ///
    /// # Errors
    /// Returns an internal error if the deterministic JSON encoding fails.
    pub fn new(snapshot_ids: impl IntoIterator<Item = MediaSnapshotId>) -> Result<Self, VoomError> {
        let mut snapshot_ids: Vec<i64> = snapshot_ids
            .into_iter()
            .map(|id| i64_from_u64(id.0, concat!(module_path!(), ": ", stringify!(id.0))))
            .collect::<Result<Vec<_>, _>>()?;
        snapshot_ids.sort_unstable();
        snapshot_ids.dedup();
        let encoded_ids = if snapshot_ids.is_empty() {
            None
        } else {
            Some(serialize_json(
                &snapshot_ids,
                "media snapshot provenance ids",
            )?)
        };
        Ok(Self { encoded_ids })
    }

    fn encoded_ids(&self) -> Option<&str> {
        self.encoded_ids.as_deref()
    }
}

impl SqliteIdentityRepo {
    pub async fn record_media_snapshot_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: NewMediaSnapshot,
    ) -> Result<MediaSnapshot, VoomError> {
        let payload_str = serialize_json(&input.payload, "media_snapshots.payload")?;
        let ts = iso8601(input.probed_at)?;
        let res = sqlx::query(
            "INSERT INTO media_snapshots (file_version_id, probed_by, probed_at, payload) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(i64_from_u64(
            input.file_version_id.0,
            concat!(module_path!(), ": ", stringify!(input.file_version_id.0)),
        )?)
        .bind(
            input
                .probed_by
                .map(|w| i64_from_u64(w.0, concat!(module_path!(), ": ", stringify!(w.0))))
                .transpose()?,
        )
        .bind(&ts)
        .bind(payload_str)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("media_snapshots insert", e))?;
        let id = MediaSnapshotId(u64_from_i64(
            res.last_insert_rowid(),
            concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
        )?);
        get_media_snapshot_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("media_snapshots post-insert get vanished: {id}"))
        })
    }

    pub async fn get_media_snapshot(
        &self,
        id: MediaSnapshotId,
    ) -> Result<Option<MediaSnapshot>, VoomError> {
        let row = sqlx::query(SELECT_MEDIA_SNAPSHOT_COLS)
            .bind(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| VoomError::database_context("media_snapshots get", e))?;
        row.as_ref()
            .map(|row| row_to_media_snapshot(row, SnapshotDecode::Identity))
            .transpose()
    }

    pub async fn get_media_snapshot_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: MediaSnapshotId,
    ) -> Result<Option<MediaSnapshot>, VoomError> {
        get_media_snapshot_in_tx(tx, id).await
    }

    /// Resolve existing snapshot IDs to their exact file-version IDs in one
    /// deterministic set read. Missing snapshots are omitted.
    pub async fn get_media_snapshot_file_versions_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        query: &MediaSnapshotFileVersionQuery,
    ) -> Result<Vec<(MediaSnapshotId, FileVersionId)>, VoomError> {
        let Some(encoded_ids) = query.encoded_ids() else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query(MEDIA_SNAPSHOT_FILE_VERSION_QUERY_SQL)
            .bind(encoded_ids)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("media snapshot provenance lookup", e))?;
        rows.iter()
            .map(|row| {
                let snapshot_id: i64 = row
                    .try_get("id")
                    .map_err(|e| map_row_err("media snapshot provenance lookup", e))?;
                let file_version_id: i64 = row
                    .try_get("file_version_id")
                    .map_err(|e| map_row_err("media snapshot provenance lookup", e))?;
                Ok((
                    MediaSnapshotId(u64_from_i64(
                        snapshot_id,
                        concat!(module_path!(), ": ", stringify!(snapshot_id)),
                    )?),
                    FileVersionId(u64_from_i64(
                        file_version_id,
                        concat!(module_path!(), ": ", stringify!(file_version_id)),
                    )?),
                ))
            })
            .collect()
    }

    pub async fn list_media_snapshots_by_version(
        &self,
        version_id: FileVersionId,
    ) -> Result<Vec<MediaSnapshot>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, file_version_id, probed_by, probed_at, payload \
             FROM media_snapshots WHERE file_version_id = ? ORDER BY id ASC",
        )
        .bind(i64_from_u64(
            version_id.0,
            concat!(module_path!(), ": ", stringify!(version_id.0)),
        )?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("media_snapshots list", e))?;
        rows.iter()
            .map(|row| row_to_media_snapshot(row, SnapshotDecode::Identity))
            .collect()
    }
}

pub(super) const SELECT_MEDIA_SNAPSHOT_COLS: &str = "SELECT id, file_version_id, probed_by, probed_at, payload \
     FROM media_snapshots WHERE id = ?";

pub(super) const MEDIA_SNAPSHOT_FILE_VERSION_QUERY_SQL: &str = "SELECT id, file_version_id FROM media_snapshots \
     WHERE id IN (SELECT value FROM json_each(?)) ORDER BY id";

pub(super) async fn get_media_snapshot_in_tx(
    tx: &mut StoreTx<'_>,
    id: MediaSnapshotId,
) -> Result<Option<MediaSnapshot>, VoomError> {
    let row = sqlx::query(SELECT_MEDIA_SNAPSHOT_COLS)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("media_snapshots get_in_tx", e))?;
    row.as_ref()
        .map(|row| row_to_media_snapshot(row, SnapshotDecode::Identity))
        .transpose()
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum SnapshotDecode {
    Identity,
    ScanCandidates,
}

pub(crate) fn row_to_media_snapshot(
    row: &sqlx::sqlite::SqliteRow,
    profile: SnapshotDecode,
) -> Result<MediaSnapshot, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let file_version_id: i64 = row
        .try_get("file_version_id")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let probed_by: Option<i64> = row
        .try_get("probed_by")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let probed_at: String = row
        .try_get("probed_at")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let payload: String = row
        .try_get("payload")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let parse_payload = || {
        serde_json::from_str(&payload)
            .map_err(|e| VoomError::database_context("parse media_snapshots.payload", e))
    };
    // These callers historically report different first errors for combined corruption.
    let payload_first = match profile {
        SnapshotDecode::Identity => Some(parse_payload()?),
        SnapshotDecode::ScanCandidates => None,
    };
    let (id_field, version_field, worker_field) = match profile {
        SnapshotDecode::Identity => (
            concat!(module_path!(), ": id"),
            concat!(module_path!(), ": file_version_id"),
            concat!(module_path!(), ": v"),
        ),
        SnapshotDecode::ScanCandidates => {
            let field = "voom_store::repo::policy::scan_candidates: media_snapshots";
            (field, field, field)
        }
    };
    Ok(MediaSnapshot {
        id: MediaSnapshotId(u64_from_i64(id, id_field)?),
        file_version_id: FileVersionId(u64_from_i64(file_version_id, version_field)?),
        probed_by: probed_by
            .map(|v| u64_from_i64(v, worker_field).map(WorkerId))
            .transpose()?,
        probed_at: parse_iso8601(&probed_at)?,
        payload: match payload_first {
            Some(value) => value,
            None => parse_payload()?,
        },
    })
}

pub(super) fn row_to_active_snapshot(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<MediaSnapshot, VoomError> {
    let id: i64 = row
        .try_get("snapshot_id")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let file_version_id: i64 = row
        .try_get("snapshot_file_version_id")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let probed_by: Option<i64> = row
        .try_get("snapshot_probed_by")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let probed_at: String = row
        .try_get("snapshot_probed_at")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let payload: String = row
        .try_get("snapshot_payload")
        .map_err(|e| map_row_err("media_snapshots", e))?;
    let payload = serde_json::from_str(&payload)
        .map_err(|e| VoomError::database_context("parse media_snapshots.payload", e))?;
    Ok(MediaSnapshot {
        id: MediaSnapshotId(u64_from_i64(
            id,
            concat!(module_path!(), ": ", stringify!(id)),
        )?),
        file_version_id: FileVersionId(u64_from_i64(
            file_version_id,
            concat!(module_path!(), ": ", stringify!(file_version_id)),
        )?),
        probed_by: probed_by
            .map(|value| {
                u64_from_i64(value, concat!(module_path!(), ": ", stringify!(value))).map(WorkerId)
            })
            .transpose()?,
        probed_at: parse_iso8601(&probed_at)?,
        payload,
    })
}

#[cfg(test)]
#[path = "snapshots_test.rs"]
mod tests;
