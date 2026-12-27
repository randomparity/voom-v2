//! Current inventory projects immutable observations without conferring identity.
use super::{
    ScanSession, SqliteScanSessionRepo, checked_u64, optional_timestamp_column, string_column,
    timestamp_column,
};
use crate::{
    StoreTx,
    repo::common::{i64_from_u64, iso8601, map_row_err},
};
use serde::Serialize;
use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{
    InventoryEntryId, ProviderRelativeLocator, ScanScope, ScanSessionId, StorageRootId, VoomError,
};

#[derive(Debug, Clone, Serialize)]
pub struct InventoryEntry {
    pub id: InventoryEntryId,
    pub storage_root_id: StorageRootId,
    pub provider_relative_locator: ProviderRelativeLocator,
    pub size_bytes: u64,
    pub modified_at: String,
    pub last_session_id: ScanSessionId,
    pub verified_at: Option<String>,
    pub missing: bool,
    pub stale_root: bool,
}

pub(super) fn decode_scope(row: &sqlx::sqlite::SqliteRow) -> Result<ScanScope, VoomError> {
    let target = row
        .try_get::<Option<String>, _>("target_locator")
        .map_err(|e| map_row_err("scan_sessions", e))?;
    match (string_column(row, "scope")?.as_str(), target) {
        ("full", None) => Ok(ScanScope::Full),
        ("inventory", None) => Ok(ScanScope::Inventory),
        ("verify", Some(path)) => {
            ProviderRelativeLocator::parse_database("scan_sessions.target_locator", &path)
                .map(ScanScope::Verify)
        }
        _ => Err(VoomError::database(
            "invalid scan scope or verification locator",
        )),
    }
}

pub(super) async fn finish_in_tx(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    unread: &[ProviderRelativeLocator],
) -> Result<(), VoomError> {
    match session.scope {
        ScanScope::Inventory | ScanScope::Full => {
            // A full scan can finish with unread subtrees. Protect sightings there
            // even when they have never had a verified file location.
            let root = i64_from_u64(session.storage_root_id.0, "inventory root")?;
            let scan = i64_from_u64(session.id.0, "inventory session")?;
            let mut protected = Vec::new();
            if !unread.is_empty() {
                let paths = unread.iter().map(ProviderRelativeLocator::as_str).collect();
                let unseen = sqlx::query(
                    "SELECT id, provider_relative_locator FROM inventory_entries
                     WHERE storage_root_id = ? AND last_session_id < ? AND missing = 0",
                )
                .bind(root)
                .bind(scan)
                .fetch_all(tx.raw_conn())
                .await
                .map_err(|e| VoomError::database_context("inventory unread paths", e))?;
                for row in unseen {
                    let id = checked_u64(&row, "id")?;
                    let path = string_column(&row, "provider_relative_locator")?;
                    ProviderRelativeLocator::parse_database(
                        "inventory_entries.provider_relative_locator",
                        &path,
                    )?;
                    if super::path_unread(&path, &paths) {
                        protected.push(id);
                    }
                }
            }
            sqlx::query(
                "UPDATE inventory_entries SET missing = 1, verified_at = NULL,
                withheld_location_id = (SELECT id FROM file_locations l
                    WHERE l.storage_root_id = inventory_entries.storage_root_id
                    AND l.address_state = 'rooted' AND l.retired_at IS NULL
                    AND l.provider_relative_locator = inventory_entries.provider_relative_locator)
                WHERE storage_root_id = ? AND last_session_id < ? AND missing = 0
                AND id NOT IN (SELECT value FROM json_each(?))",
            )
            .bind(root)
            .bind(scan)
            .bind(super::serialize_json(&protected, "unread inventory IDs")?)
            .execute(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("inventory coverage", e))?;
        }
        ScanScope::Verify(_) if session.observation_count != 1 => {
            return Err(VoomError::Conflict(
                "targeted verification requires exactly one verified primary".to_owned(),
            ));
        }
        ScanScope::Verify(_) => {}
    }
    Ok(())
}

const SELECT_ENTRY: &str =
    "SELECT i.id, i.storage_root_id, i.last_session_id, i.verified_at, i.missing,
    o.provider_relative_locator, o.size_bytes, o.modified_at, s.storage_root_id AS observed_root,
    s.root_epoch AS observed_epoch, r.root_epoch AS current_epoch
    FROM inventory_entries i JOIN scan_sessions s ON s.id = i.last_session_id
    JOIN library_roots r ON r.id = i.storage_root_id
    JOIN scan_observations o ON o.scan_session_id = i.last_session_id
    AND o.provider_relative_locator = i.provider_relative_locator";

fn entry(row: &sqlx::sqlite::SqliteRow) -> Result<InventoryEntry, VoomError> {
    let root = StorageRootId(checked_u64(row, "storage_root_id")?);
    if root.0 != checked_u64(row, "observed_root")? {
        return Err(VoomError::database(
            "inventory observation belongs to another root",
        ));
    }
    let missing = match checked_u64(row, "missing")? {
        0 => false,
        1 => true,
        _ => return Err(VoomError::database("invalid inventory missing flag")),
    };
    let verified_at = optional_timestamp_column(row, "verified_at")?
        .map(iso8601)
        .transpose()?;
    if missing && verified_at.is_some() {
        return Err(VoomError::database(
            "missing inventory entry has current verification",
        ));
    }
    let stale = checked_u64(row, "observed_epoch")? != checked_u64(row, "current_epoch")?;
    Ok(InventoryEntry {
        id: InventoryEntryId(checked_u64(row, "id")?),
        storage_root_id: root,
        provider_relative_locator: ProviderRelativeLocator::parse_database(
            "inventory locator",
            &string_column(row, "provider_relative_locator")?,
        )?,
        size_bytes: checked_u64(row, "size_bytes")?,
        modified_at: iso8601(timestamp_column(row, "modified_at")?)?,
        last_session_id: ScanSessionId(checked_u64(row, "last_session_id")?),
        verified_at: if stale { None } else { verified_at },
        missing,
        stale_root: stale,
    })
}

impl SqliteScanSessionRepo {
    pub async fn inventory_page(
        &self,
        root: StorageRootId,
        after: Option<InventoryEntryId>,
        limit: u32,
    ) -> Result<Vec<InventoryEntry>, VoomError> {
        let rows = sqlx::query(&format!(
            "{SELECT_ENTRY} WHERE i.storage_root_id = ? AND i.id > ? ORDER BY i.id LIMIT ?"
        ))
        .bind(i64_from_u64(root.0, "inventory root")?)
        .bind(i64_from_u64(
            after.map_or(0, |id| id.0),
            "inventory cursor",
        )?)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("list inventory", e))?;
        rows.iter().map(entry).collect()
    }

    pub async fn inventory_target_in_tx(
        tx: &mut StoreTx<'_>,
        id: InventoryEntryId,
    ) -> Result<InventoryEntry, VoomError> {
        let row = sqlx::query(&format!("{SELECT_ENTRY} WHERE i.id = ?"))
            .bind(i64_from_u64(id.0, "inventory ID")?)
            .fetch_optional(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("inspect inventory", e))?
            .ok_or_else(|| VoomError::NotFound(format!("inventory entry {id} not found")))?;
        let item = entry(&row)?;
        if item.missing || item.stale_root {
            return Err(VoomError::Conflict(format!(
                "inventory entry {id} is missing or stale"
            )));
        }
        Ok(item)
    }

    pub async fn record_inventory_in_tx(
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
        sequence: u64,
        verified: &[ProviderRelativeLocator],
        now: OffsetDateTime,
    ) -> Result<(), VoomError> {
        // An unchanged listing can retain the previous verification time, never renew it.
        // Keep the latest verified facts of pre-upgrade locations available unless
        // a sighting contradicts them. Withhold only the affected location, not its aliases.
        let sql = "WITH incoming AS (
            SELECT o.provider_relative_locator AS path, o.scan_session_id AS session_id,
                   i.verified_at, i.withheld_location_id, l.id AS live_location,
                   o.provider_relative_locator IN (SELECT value FROM json_each(?1)) AS published,
                   i.missing = 0 AND s.root_epoch = ?2
                     AND a.provider_object_identity = o.provider_object_identity
                     AND a.size_bytes = o.size_bytes AND a.modified_at = o.modified_at AS unchanged,
                   i.id IS NULL AND v.size_bytes = o.size_bytes AS legacy_match
            FROM scan_observations o
            LEFT JOIN inventory_entries i ON i.storage_root_id = ?3
                AND i.provider_relative_locator = o.provider_relative_locator
            LEFT JOIN scan_observations a ON a.scan_session_id = i.last_session_id
                AND a.provider_relative_locator = i.provider_relative_locator
            LEFT JOIN scan_sessions s ON s.id = a.scan_session_id
            LEFT JOIN file_locations l ON l.storage_root_id = ?3 AND l.address_state = 'rooted'
                AND l.provider_relative_locator = o.provider_relative_locator AND l.retired_at IS NULL
            LEFT JOIN file_versions v ON v.id = l.file_version_id
            WHERE o.scan_session_id = ?4 AND o.batch_sequence = ?5
        )
        INSERT INTO inventory_entries(storage_root_id, provider_relative_locator, last_session_id,
                                      verified_at, withheld_location_id)
        SELECT ?3, path, session_id,
               CASE WHEN published THEN ?6 WHEN ?7 AND unchanged THEN verified_at END,
               CASE WHEN published OR legacy_match THEN NULL
                    WHEN unchanged OR NOT ?7 THEN withheld_location_id ELSE live_location END
        FROM incoming WHERE true
        ON CONFLICT(storage_root_id, provider_relative_locator) DO UPDATE SET
            last_session_id = excluded.last_session_id, missing = 0,
            withheld_location_id = excluded.withheld_location_id, verified_at = excluded.verified_at";
        sqlx::query(sql)
            .bind(super::serialize_json(verified, "verified scan locators")?)
            .bind(i64_from_u64(session.root_epoch, "inventory root epoch")?)
            .bind(i64_from_u64(session.storage_root_id.0, "inventory root")?)
            .bind(i64_from_u64(session.id.0, "inventory session")?)
            .bind(i64_from_u64(sequence, "inventory sequence")?)
            .bind(iso8601(now)?)
            .bind(session.scope == ScanScope::Inventory)
            .execute(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("record inventory", e))?;
        Ok(())
    }
}
