//! Current inventory projects immutable observations without conferring identity.
use super::{
    ScanSession, SqliteScanSessionRepo, checked_u64, optional_timestamp_column, string_column,
    timestamp_column,
};
use crate::{
    StoreTx,
    repo::common::{i64_from_u64, iso8601, map_row_err, parse_iso8601},
};
use serde::Serialize;
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use time::OffsetDateTime;
use voom_core::{
    FileAssetId, FileLocationId, InventoryEntryId, InventoryGroup, ProviderRelativeLocator,
    ScanScope, ScanSessionId, StorageRootId, VoomError,
};

#[derive(Debug, Clone, Serialize)]
pub struct InventoryEntry {
    pub id: InventoryEntryId,
    pub storage_root_id: StorageRootId,
    pub provider_relative_locator: ProviderRelativeLocator,
    pub size_bytes: u64,
    pub modified_at: String,
    pub last_session_id: ScanSessionId,
    pub membership_session_id: Option<ScanSessionId>,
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
                "UPDATE inventory_entries SET missing = 1, verified_at = NULL, verified_session_id = NULL,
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

pub(super) const SELECT_ENTRY: &str =
    "SELECT i.id AS incoming_ordinal, i.storage_root_id AS entry_root,
    i.last_session_id, i.verified_at, i.missing, i.membership_session_id,
    i.verified_session_id,i.withheld_location_id,
    hr.id AS held_root, h.provider_relative_locator AS held_locator,
    h.epoch AS held_epoch,h.retired_at AS held_retired,h.retired_by_scan_session_id AS held_retirement,
    hv.size_bytes AS held_size,
    live.id AS live_id,live.epoch AS live_epoch,lv.size_bytes AS live_size,
    live.legacy_kind IS NULL AND live.legacy_locator IS NULL
        AND live.retired_by_scan_session_id IS NULL AS live_complete,
    (SELECT d.scan_session_id FROM scan_observations d CROSS JOIN scan_sessions publisher ON publisher.id=d.scan_session_id
      WHERE d.provider_relative_locator=i.provider_relative_locator AND d.scan_session_id<=i.last_session_id
        AND publisher.storage_root_id=i.storage_root_id AND publisher.scope IN ('full','verify')
      ORDER BY d.scan_session_id DESC LIMIT 1) AS direct_id,
    (SELECT max(id) FROM scan_sessions WHERE storage_root_id=i.storage_root_id AND scope='inventory') AS latest_inventory,
    EXISTS(SELECT 1 FROM scan_observations later CROSS JOIN scan_sessions newer ON newer.id=later.scan_session_id
      WHERE later.provider_relative_locator=i.provider_relative_locator AND later.scan_session_id>i.last_session_id
        AND newer.storage_root_id=i.storage_root_id) AS superseded,
    EXISTS(SELECT 1 FROM file_locations retired
      WHERE retired.storage_root_id=i.storage_root_id AND retired.provider_relative_locator=i.provider_relative_locator
        AND retired.retired_by_scan_session_id>i.last_session_id) AS later_retirement,
    source.id AS completed_inventory, source.scoped_lease_id AS completed_lease,
    inventory_lease.id AS inventory_lease,
    primary_file.scan_session_id AS expected_revision, g.session_id AS grouped_revision,
    v.inventory_session_id AS verified_revision,
    l.id AS verification_lease, o.scan_session_id, o.batch_sequence, o.ordinal,
    o.evidence_json IS NOT NULL AS has_evidence,
    o.provider_relative_locator, o.size_bytes, o.modified_at, r.root_epoch AS current_epoch
    FROM inventory_entries i
    LEFT JOIN file_locations h ON h.id=i.withheld_location_id
    LEFT JOIN library_roots hr ON hr.id=h.storage_root_id
        AND h.address_state='rooted' AND h.provider_relative_locator IS NOT NULL
        AND h.legacy_kind IS NULL AND h.legacy_locator IS NULL
    LEFT JOIN file_versions hv ON hv.id=h.file_version_id
    LEFT JOIN file_locations live ON live.storage_root_id=i.storage_root_id
        AND live.provider_relative_locator=i.provider_relative_locator
        AND live.address_state='rooted' AND live.retired_at IS NULL
    LEFT JOIN file_versions lv ON lv.id=live.file_version_id
    LEFT JOIN library_roots r ON r.id = i.storage_root_id
    LEFT JOIN scan_sessions source ON source.id=(
        SELECT max(id) FROM scan_sessions WHERE storage_root_id=i.storage_root_id
        AND scope='inventory' AND status='succeeded')
    LEFT JOIN leases inventory_lease ON inventory_lease.id=source.scoped_lease_id
    LEFT JOIN scan_observations primary_file ON primary_file.scan_session_id=source.id
        AND primary_file.provider_relative_locator=i.provider_relative_locator
        AND source.scoped_lease_id IS NOT NULL
    LEFT JOIN inventory_groups g ON g.session_id=source.id
        AND g.primary_locator=i.provider_relative_locator
    LEFT JOIN verification_membership v ON v.session_id=i.last_session_id
    LEFT JOIN verification_groups chosen ON chosen.inventory_session_id=v.inventory_session_id
        AND chosen.primary_locator=v.primary_locator AND chosen.primary_locator=i.provider_relative_locator
    LEFT JOIN leases l ON l.id=v.lease_id AND l.ticket_id=v.ticket_id
        AND chosen.inventory_session_id IS NOT NULL
    LEFT JOIN scan_observations o ON o.scan_session_id = i.last_session_id
    AND o.provider_relative_locator = i.provider_relative_locator";

fn entry_state(row: &sqlx::sqlite::SqliteRow) -> Result<(bool, Option<OffsetDateTime>), VoomError> {
    let missing = match checked_u64(row, "missing")? {
        0 => false,
        1 => true,
        _ => return Err(VoomError::database("invalid inventory missing flag")),
    };
    let verified_at = optional_timestamp_column(row, "verified_at")?;
    if missing && verified_at.is_some() {
        return Err(VoomError::database(
            "missing inventory entry has current verification",
        ));
    }
    Ok((missing, verified_at))
}

fn invalid_publication() -> VoomError {
    VoomError::database("inventory verification contradicts its publication history")
}

// Only decode values from a successfully fetched publication row here.
// Fetch errors retain their SQL context and source.
pub(super) fn publication_value<T>(decoded: Result<T, VoomError>) -> Result<T, VoomError> {
    decoded.map_err(|_| invalid_publication())
}

// Serde also accepts positional structs. SQLite's sidecar and retirement
// lookups need named fields on the evidence and on every sidecar.
const PROOF_SHAPE: &str = "json_type(d.evidence_json) IS NOT 'object' OR EXISTS (
    SELECT 1 FROM json_each(d.evidence_json,'$.sidecars') s WHERE s.type <> 'object'
) AS invalid_proof_shape";

fn validate_proof_shape(row: &sqlx::sqlite::SqliteRow) -> Result<(), VoomError> {
    if checked_u64(row, "invalid_proof_shape")? != 0 {
        return Err(VoomError::database("invalid inventory direct proof shape"));
    }
    Ok(())
}

fn validate_sidecar_metadata(proof: &voom_core::ScanObservationEvidence) -> Result<(), VoomError> {
    for sidecar in &proof.sidecars {
        ProviderRelativeLocator::parse_database(
            "scan_observations.evidence_json sidecar",
            &sidecar.provider_relative_locator,
        )?;
        i64_from_u64(sidecar.size_bytes, "published sidecar size")?;
    }
    Ok(())
}

// Match scan::publish::normalize_snapshot_stream_ids without rewriting
// the evidence. Only array entries need an ID or a usable numeric index.
fn validate_published_streams(snapshot: &serde_json::Value) -> Result<(), VoomError> {
    let Some(streams) = snapshot
        .get("streams")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(());
    };
    for stream in streams {
        if stream.get("id").is_none()
            && stream
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .is_none()
        {
            return Err(invalid_publication());
        }
    }
    Ok(())
}

async fn publication_row(
    tx: &mut StoreTx<'_>,
    row: &sqlx::sqlite::SqliteRow,
    root: StorageRootId,
    id: ScanSessionId,
) -> Result<sqlx::sqlite::SqliteRow, VoomError> {
    let path = publication_value(string_column(row, "provider_relative_locator"))?;
    let sql = page_sql(&format!(
        "SELECT d.*,d.scan_session_id AS incoming_ordinal,{PROOF_SHAPE},
         EXISTS(SELECT 1 FROM file_locations WHERE storage_root_id=?3
           AND provider_relative_locator=?1 AND retired_by_scan_session_id=?2) AS retired,
         l.id AS live_id,l.epoch AS live_epoch,v.size_bytes AS live_size,v.content_hash AS live_hash
         FROM scan_observations d
         LEFT JOIN file_locations l ON l.storage_root_id=?3 AND l.address_state='rooted'
           AND l.provider_relative_locator=?1 AND l.retired_at IS NULL
         LEFT JOIN file_versions v ON v.id=l.file_version_id
         WHERE d.provider_relative_locator=?1 AND d.scan_session_id=?2",
    ));
    let source = sqlx::query(&sql)
        .bind(&path)
        .bind(i64_from_u64(id.0, "publication")?)
        .bind(i64_from_u64(root.0, "inventory root")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("inventory publication", e))?;
    if checked_u64(&source, "retired")? != 0 {
        return Err(invalid_publication());
    }
    Ok(source)
}

// Extend a page's proven pre-index prefix, never sorting the root.
// Scoped sessions and request links both postdate the index. An
// unlinked full walk may span the upgrade, so date its batches separately.
// Include the previous endpoint session when advancing to a new walk,
// since a later batch of that session may have been indexed.
async fn could_predate_index(
    tx: &mut StoreTx<'_>,
    root: StorageRootId,
    position: BatchPosition,
    page: &mut PublicationPage,
) -> Result<bool, VoomError> {
    if page.indexed_from.is_some_and(|first| position >= first) {
        return Ok(false);
    }
    let through = page.legacy_through;
    if through.is_some_and(|end| position <= end) {
        return Ok(true);
    }
    let start = through
        .map(|(id, _)| i64_from_u64(id.0, "legacy walk"))
        .transpose()?
        .unwrap_or(i64::MIN);
    let first = through
        .filter(|(id, _)| *id == position.0)
        .map_or(0, |(_, batch)| batch + 1);
    let witness = sqlx::query(
        "SELECT * FROM (
            SELECT s.id AS source,0 AS batch FROM scan_sessions s WHERE s.id BETWEEN ?4 AND ?2
            AND (s.request_id IS NOT NULL OR s.scope IN ('inventory','verify')
              OR (s.id<?2 AND s.storage_root_id=?1 AND (
                EXISTS(SELECT 1 FROM inventory_entries WHERE last_session_id=s.id)
                OR EXISTS(SELECT 1 FROM inventory_entries WHERE verified_session_id=s.id)
            )))
            ORDER BY s.id LIMIT 1
         ) UNION ALL SELECT * FROM (
            SELECT ?2 AS source,o.batch_sequence AS batch FROM scan_observations o CROSS JOIN inventory_entries i
            ON i.storage_root_id=?1 AND i.provider_relative_locator=o.provider_relative_locator
            WHERE o.scan_session_id=?2 AND o.batch_sequence BETWEEN ?5 AND ?3
              AND (i.last_session_id=?2 OR i.verified_session_id=?2)
            ORDER BY o.batch_sequence LIMIT 1
         ) LIMIT 1",
    )
    .bind(i64_from_u64(root.0, "legacy root")?)
    .bind(i64_from_u64(position.0.0, "legacy walk")?)
    .bind(i64_from_u64(position.1, "legacy batch")?)
    .bind(start)
    .bind(i64_from_u64(first, "legacy first batch")?)
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("legacy inventory witnesses", e))?;
    if let Some(witness) = witness {
        let source = ScanSessionId(checked_u64(&witness, "source")?);
        // An earlier session dates the next walk, not necessarily its
        // own first batch. Within this walk only the dated suffix counts.
        page.indexed_from = Some(if source < position.0 {
            (ScanSessionId(source.0 + 1), 0)
        } else {
            (source, checked_u64(&witness, "batch")?)
        });
        Ok(false)
    } else {
        page.legacy_through = Some(position);
        Ok(true)
    }
}

// Check the original direct source even if a later inventory has
// cleared verification. Retention across walks is a separate question.
async fn validate_publication(
    tx: &mut StoreTx<'_>,
    row: &sqlx::sqlite::SqliteRow,
    last: &ScanSession,
    (missing, verified_at): (bool, Option<OffsetDateTime>),
    page: &mut PublicationPage,
) -> Result<Option<InventoryGroup>, VoomError> {
    let latest_pin = super::requests::check_evidence_binding(tx, last).await?;
    let held = publication_value(held_location(row, verified_at))?;
    let publisher = publication_value(super::optional_scan_session_id(row, "verified_session_id"))?;
    let direct = publication_value(super::optional_scan_session_id(row, "direct_id"))?;
    if publisher.is_some() != verified_at.is_some()
        || direct == Some(ScanSessionId(0))
        || publisher.is_some_and(|id| Some(id) != direct)
    {
        return Err(invalid_publication());
    }
    // A missing lookup can supersede even a direct publication.
    let lookup = if !missing && direct == Some(last.id) {
        None
    } else {
        Some(publication_value(Lookup::read(row, last, held))?)
    };
    let Some(id) = direct else {
        page.check_inheritance(tx, row, last, lookup, None).await?;
        return Ok(None);
    };
    let source = publication_row(tx, row, last.storage_root_id, id).await?;
    let prior;
    let (session, pin) = if id == last.id {
        (last, latest_pin)
    } else {
        prior = publication_value(historical_session(&source, last))?;
        (
            &prior,
            super::requests::check_evidence_binding(tx, &prior).await?,
        )
    };
    let batch = page.batch(tx, &source, session).await?;
    let observed = publication_value(super::decode_observation_row(&source))?;
    if let Some(proof) = &observed.evidence {
        publication_value(validate_proof_shape(&source))?;
        publication_value(validate_sidecar_metadata(proof))?;
    }
    let selected = matches!(session.scope, ScanScope::Verify(_));
    let indexed = publication_value(super::published_at_acceptance(&source))?;
    let mut selected_group = None;
    let (published, agrees) = if indexed {
        let current = id == last.id && !missing;
        let agrees = publication_value(supports_discovery(
            &source,
            &observed,
            &session.scope,
            current,
            verified_at,
        ))?;
        let publication = publication_value(established_publication(&source, session, &observed))?;
        if publication == Some(false) && (selected || publisher.is_some())
            || current && publication == Some(true) && publisher.is_none()
            || id != last.id && publisher.is_some() && !agrees
        {
            return Err(invalid_publication());
        }
        // A protected replacement can skip full publication before
        // normalization. Check only when publication is established.
        if selected || publisher.is_some() || publication == Some(true) {
            let proof = observed.evidence.as_ref().ok_or_else(invalid_publication)?;
            validate_published_streams(&proof.probe_snapshot)?;
        }
        if selected {
            selected_group =
                validate_selected_proof(tx, session, &observed, pin.as_ref(), &source).await?;
        }
        (if selected { Some(true) } else { publication }, agrees)
    } else {
        // Completion-only full batches predate both indexing and requests.
        if selected
            || publisher.is_some()
            || id == last.id
            || publication_value(super::optional_u64_column(&source, "request_id"))?.is_some()
        {
            return Err(invalid_publication());
        }
        publication_value(timestamp_column(&source, "accepted_at"))?;
        if let Some(proof) = &observed.evidence {
            publication_value(validate_evidence_metadata(proof))?;
        }
        (Some(false), false)
    };
    let legacy = !selected
        && id != last.id
        && publisher.is_none()
        && could_predate_index(tx, last.storage_root_id, (id, batch.sequence), page).await?;
    if !indexed && !legacy {
        return Err(invalid_publication());
    }
    if missing || id != last.id {
        let source = DirectSource {
            session,
            observed,
            legacy,
            indexed,
            published,
            agrees,
        };
        page.check_inheritance(tx, row, last, lookup, Some(source))
            .await?;
    }
    Ok(selected_group)
}

#[derive(Default)]
pub(super) struct PublicationPage {
    legacy_through: Option<BatchPosition>,
    indexed_from: Option<BatchPosition>,
    checked: BTreeMap<ScanSessionId, ScanSession>,
    chronology: Watermarks,
    ranges: BTreeMap<ScanSessionId, ScanSessionId>,
    covered: BTreeSet<ScanSessionId>,
    batches: CheckedBatches,
    latest: Option<ScanSession>,
    witnesses: BTreeMap<String, BTreeMap<ScanSessionId, (FileLocationId, u64)>>,
    allocations: BTreeMap<StorageRootId, Allocations>,
    successors: BTreeMap<(StorageRootId, String), Successors>,
    checked_sidecars: BTreeSet<ScanSessionId>,
    sidecars: BTreeSet<(ScanSessionId, InventoryEntryId)>,
    primaries: Option<Primaries>,
}

impl PublicationPage {
    async fn sidecar_walk(
        &mut self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        scan: ScanSessionId,
    ) -> Result<(), VoomError> {
        if self.checked_sidecars.insert(scan) {
            // The completion writer uses NOT IN. A NULL sidecar name
            // anywhere in the walk prevents every retirement, even if
            // the inventory join below would discard that observation.
            let invalid: i64 = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM scan_observations o
                    WHERE o.scan_session_id=?1 AND o.evidence_json IS NOT NULL AND (
                        json_type(o.evidence_json) IS NOT 'object' OR
                        coalesce(json_type(o.evidence_json,'$.sidecars'),'array') <> 'array' OR
                        EXISTS (
                            SELECT 1 FROM json_each(o.evidence_json,'$.sidecars') s
                            WHERE CASE WHEN s.type='object'
                                THEN json_type(s.value,'$.provider_relative_locator') IS NOT 'text'
                                  OR EXISTS (
                                      SELECT 1 FROM file_locations r
                                      WHERE r.storage_root_id=?2
                                        AND r.provider_relative_locator=json_extract(s.value,'$.provider_relative_locator')
                                        AND r.retired_by_scan_session_id=?1
                                  )
                                ELSE 1 END
                        )
                    )
                )",
            )
            .bind(i64_from_u64(scan.0, "retiring inventory walk")?)
            .bind(i64_from_u64(root.0, "retiring inventory root")?)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("check retiring walk sidecars", e))?;
            if invalid != 0 {
                return Err(invalid_publication());
            }
            History::read_sidecars(tx, root, [scan], &mut self.sidecars)
                .await
                .map_err(ledger_error)?;
        }
        Ok(())
    }

    async fn protected(
        &mut self,
        tx: &mut StoreTx<'_>,
        walk: &ScanSession,
        entry: InventoryEntryId,
        id: FileLocationId,
    ) -> Result<bool, VoomError> {
        self.sidecar_walk(tx, walk.storage_root_id, walk.id).await?;
        if self.sidecars.contains(&(walk.id, entry)) {
            return Ok(true);
        }
        // The shared primary lookup also dates later active holds and
        // retirements. Read through the end of this snapshot.
        if self.primaries.is_none() {
            let last = self.latest.as_ref().ok_or_else(invalid_publication)?;
            let mut chronology = Watermarks::default();
            let primaries = Primaries::load(tx, last, &mut chronology)
                .await
                .map_err(ledger_error)?;
            validate_watermarks(tx, last, &mut chronology)
                .await
                .map_err(ledger_error)?;
            self.primaries = Some(primaries);
        }
        Ok(self
            .primaries
            .as_ref()
            .is_some_and(|p| p.protects(walk.id, entry, id)))
    }
}

// Interrupted walks can stage groups, while legacy unbound walks cannot.
// The predecessor used for comparison can predate a direct full publication.
fn validate_walk_groups(row: &sqlx::sqlite::SqliteRow) -> Result<(), VoomError> {
    let binding = super::optional_u64_column(row, "binding")?;
    let group = super::optional_scan_session_id(row, "walk_group")?.is_some();
    let observed = super::optional_scan_session_id(row, "scan_session_id")?.is_some();
    let completed = super::optional_scan_session_id(row, "grouped_source")?.is_some();
    if binding != super::optional_u64_column(row, "bound_lease")?
        || (group && (binding.is_none() || !observed))
        || (completed && group != observed)
    {
        return Err(invalid_publication());
    }
    if completed && observed {
        let prior = super::optional_u64_column(row, "prior_binding")?;
        let previous = super::optional_scan_session_id(row, "previous_group")?.is_some();
        let seen = super::optional_scan_session_id(row, "prior_sighting")?.is_some();
        if prior != super::optional_u64_column(row, "prior_lease")?
            || previous != (prior.is_some() && seen)
        {
            return Err(invalid_publication());
        }
    }
    Ok(())
}

pub(super) const INHERITANCE_WALKS: &str = "SELECT s.id AS incoming_ordinal,o.*,
    CASE WHEN s.scoped_lease_id IS NOT NULL AND s.status='succeeded' THEN s.id END AS grouped_source,
    s.scoped_lease_id AS binding,l.id AS bound_lease,g.session_id AS walk_group,
    prev.id AS baseline,prev.scoped_lease_id AS prior_binding,pl.id AS prior_lease,
    po.scan_session_id AS prior_sighting,
    g.sidecars_json AS group_members,old.session_id AS previous_group,old.sidecars_json AS previous_members,
    (SELECT count(*) FROM file_locations l WHERE l.storage_root_id=?1
      AND l.provider_relative_locator=?2 AND l.retired_by_scan_session_id=s.id) AS retirements
 FROM scan_sessions s LEFT JOIN scan_observations o
    ON o.scan_session_id=s.id AND o.provider_relative_locator=?2
 LEFT JOIN inventory_groups g ON g.session_id=s.id AND g.primary_locator=?2
 LEFT JOIN leases l ON l.id=s.scoped_lease_id
 LEFT JOIN scan_sessions prev ON prev.id=(
    SELECT id FROM scan_sessions WHERE storage_root_id=?1 AND scope='inventory'
      AND status='succeeded' AND id<s.id ORDER BY id DESC LIMIT 1)
 LEFT JOIN leases pl ON pl.id=prev.scoped_lease_id
 LEFT JOIN scan_observations po ON po.scan_session_id=prev.id AND po.provider_relative_locator=?2
 LEFT JOIN inventory_groups old ON old.primary_locator=?2 AND old.session_id=prev.id
 WHERE s.storage_root_id=?1 AND s.scope IN ('inventory','full')
    AND s.id>=?3 AND s.id<=?4 ORDER BY s.id LIMIT 32";

// Advance by retirement, independently of the local walk pages. A
// retirement can name a foreign scan between two local walks.
pub(super) const NEXT_RETIREMENT: &str =
    "SELECT r.id,r.retired_by_scan_session_id,r.retired_at,r.epoch,r.address_state,
            r.legacy_kind IS NULL AND r.legacy_locator IS NULL AS complete,v.size_bytes
     FROM file_locations r LEFT JOIN file_versions v ON v.id=r.file_version_id
     WHERE r.storage_root_id=?1 AND r.provider_relative_locator=?2
       AND r.retired_by_scan_session_id>?3
     ORDER BY r.retired_by_scan_session_id LIMIT 1";

// Later retirees may already have spent their last move by the time
// the preceding retirement vacates this path. Keep their visit costs
// current while advancing through the starts once.
#[derive(Default)]
struct Retirements {
    order: VecDeque<(ScanSessionId, FileLocationId)>,
    files: BTreeMap<FileLocationId, (VisitBound, u64)>,
    pending: BTreeSet<FileLocationId>,
}

impl Retirements {
    fn insert(&mut self, scan: ScanSessionId, visit: VisitBound, size: u64) {
        self.order.push_back((scan, visit.file));
        self.pending.insert(visit.file);
        self.files.insert(visit.file, (visit, size));
    }

    fn observe(&mut self, mark: Option<FileLocationId>, high: Option<FileLocationId>) {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let Some(max) = high else { return };
        if let Some(id) = mark
            && let Some((visit, _)) = self.files.get_mut(&id)
        {
            visit.observe(mark, high);
            self.pending.insert(id);
        }
        // Once excluded, a file can stay away until its next exact
        // witness. Every removal pays for one insertion.
        let range = (mark.map_or(Unbounded, Excluded), Included(max));
        while let Some(&id) = self.pending.range(range).next() {
            self.pending.remove(&id);
            if let Some((visit, _)) = self.files.get_mut(&id) {
                visit.observe(mark, high);
            }
        }
    }

    fn occupant(&self) -> Result<Option<(FileLocationId, u64)>, VoomError> {
        let Some((_, file)) = self.order.front() else {
            return Ok(None);
        };
        let (visit, size) = self.files.get(file).ok_or_else(invalid_publication)?;
        visit.occupant(*size)
    }

    fn retire(&mut self, high: Option<FileLocationId>) -> Result<FileLocationId, VoomError> {
        let (_, file) = self.order.pop_front().ok_or_else(invalid_publication)?;
        self.pending.remove(&file);
        self.files.remove(&file);
        // An allocated successor already fixed here at this start
        // could not have shared the path with the retiring file.
        if self.occupant()?.is_some_and(|(next, _)| Some(next) <= high) {
            return Err(invalid_publication());
        }
        Ok(file)
    }
}

// The retiring address may have no inventory row. Seek the actual
// retirement and any live successor at that address.
const RETIREMENT_AT_ADDRESS: &str = "SELECT r.id,
        live.legacy_kind IS NULL AND live.legacy_locator IS NULL
        AND live.retired_by_scan_session_id IS NULL AS live_complete,
        live.id AS survivor, live.epoch AS survivor_epoch,
        EXISTS (SELECT 1 FROM scan_observations
                WHERE scan_session_id=?3 AND provider_relative_locator=?2) AS seen
     FROM file_locations r
     LEFT JOIN file_locations live ON live.storage_root_id=?1 AND live.provider_relative_locator=?2
        AND live.address_state='rooted' AND live.retired_at IS NULL
     WHERE r.storage_root_id=?1 AND r.provider_relative_locator=?2
       AND r.retired_by_scan_session_id=?3 LIMIT 2";

// A page can hold many files moved to the same destination. Read
// disjoint ranges backwards, keeping the lowest stationary ID from
// each retirement onward. Local walks carry this bound forward instead.
const STATIONARY_SUCCESSORS: &str =
    "SELECT retired_by_scan_session_id AS scan, min(id) AS file, min(epoch) AS epoch,
            count(*) AS occupants
     FROM file_locations WHERE storage_root_id=?1 AND provider_relative_locator=?2
       AND retired_by_scan_session_id>?3 AND retired_by_scan_session_id<=?4
     GROUP BY retired_by_scan_session_id ORDER BY retired_by_scan_session_id DESC LIMIT ?5";

#[derive(Default)]
struct Successors {
    since: Option<ScanSessionId>,
    lowest: BTreeMap<ScanSessionId, FileLocationId>,
}

impl Successors {
    async fn lowest_after(
        &mut self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        path: &str,
        end: ScanSessionId,
    ) -> Result<Option<FileLocationId>, VoomError> {
        use std::ops::Bound::{Excluded, Unbounded};
        if self.since.is_none_or(|since| end < since) {
            let mut through = self
                .since
                .map(|id| i64_from_u64(id.0, "successor scan"))
                .transpose()?
                .unwrap_or(i64::MAX);
            loop {
                let rows = sqlx::query(STATIONARY_SUCCESSORS)
                    .bind(i64_from_u64(root.0, "successor root")?)
                    .bind(path)
                    .bind(i64_from_u64(end.0, "retirement session")?)
                    .bind(through)
                    .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
                    .fetch_all(tx.raw_conn())
                    .await
                    .map_err(|e| VoomError::database_context("retirement successors", e))?;
                for row in &rows {
                    let epoch = checked_u64(row, "epoch")?;
                    if checked_u64(row, "occupants")? != 1 || epoch == 0 {
                        return Err(invalid_publication());
                    }
                    let scan = ScanSessionId(checked_u64(row, "scan")?);
                    let file = FileLocationId(checked_u64(row, "file")?);
                    if epoch == 1 {
                        let lowest = self
                            .lowest
                            .first_key_value()
                            .map_or(file, |(_, &id)| file.min(id));
                        self.lowest.insert(scan, lowest);
                    }
                    through = i64_from_u64(scan.0, "successor scan")?
                        .checked_sub(1)
                        .ok_or_else(invalid_publication)?;
                }
                if i64::try_from(rows.len()).is_ok_and(|n| n < super::COMPLETION_LEDGER_PAGE_SIZE) {
                    break;
                }
            }
            self.since = Some(end);
        }
        Ok(self
            .lowest
            .range((Excluded(end), Unbounded))
            .next()
            .map(|(_, &file)| file))
    }
}

// Each root has its own scan order. A falling mark can follow an
// undated retirement, but cannot undo the allocation of lower IDs.
#[derive(Default)]
struct Allocations(BTreeMap<ScanSessionId, Allocation>);

struct Allocation {
    high: Option<FileLocationId>,
    full_completion: Option<OffsetDateTime>,
}

impl Allocations {
    async fn through(
        &mut self,
        tx: &mut StoreTx<'_>,
        endpoint: &ScanSession,
        root: StorageRootId,
        end: ScanSessionId,
    ) -> Result<&Allocation, VoomError> {
        let through = i64_from_u64(end.0, "retirement session")?;
        // Seek by ID as in Starts::load. The walk index omits verification.
        while self.0.last_key_value().is_none_or(|(&id, _)| id < end) {
            let (first, mut high) = match self.0.last_key_value() {
                Some((&id, prior)) => (i64_from_u64(id.0, "allocation cursor")? + 1, prior.high),
                None => (i64::MIN, None),
            };
            let rows = sqlx::query(
                "SELECT id FROM scan_sessions NOT INDEXED
                 WHERE storage_root_id=? AND id>=? AND id<=? ORDER BY id LIMIT ?",
            )
            .bind(i64_from_u64(root.0, "retirement root")?)
            .bind(first)
            .bind(through)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("read retirement starts", e))?;
            if rows.is_empty() {
                return Err(invalid_publication());
            }
            let ids = rows
                .iter()
                .map(|row| checked_u64(row, "id").map(ScanSessionId))
                .collect::<Result<Vec<_>, _>>()?;
            for (walk, start) in Watermarks::default()
                .read_page(tx, endpoint, &ids)
                .await
                .map_err(ledger_error)?
            {
                if start.started {
                    high = high.max(start.mark);
                }
                self.0.insert(
                    walk.id,
                    Allocation {
                        high,
                        full_completion: start.full_completion,
                    },
                );
            }
        }
        self.0.get(&end).ok_or_else(invalid_publication)
    }
}

struct DirectSource<'a> {
    session: &'a ScanSession,
    observed: super::ScanObservation,
    legacy: bool,
    indexed: bool,
    published: Option<bool>,
    agrees: bool,
}

// Minimum movement to reach the next local visit. An exact start
// witnesses presence on the root, even if the path was different.
struct VisitBound {
    file: FileLocationId,
    moves: u64,
    arrival: u64,
    witnessed: bool,
}

impl VisitBound {
    fn new(file: FileLocationId, moves: u64) -> Self {
        Self {
            file,
            moves,
            arrival: 0,
            witnessed: false,
        }
    }

    // Until its required arrival is witnessed a file can still arrive
    // later. Callers check when a zero-move file was allocated.
    fn occupant(&self, size: u64) -> Result<Option<(FileLocationId, u64)>, VoomError> {
        if self.moves < self.arrival {
            return Err(invalid_publication());
        }
        let fixed = self.moves == self.arrival && (self.arrival == 0 || self.witnessed);
        Ok(fixed.then_some((self.file, size)))
    }

    fn observe(&mut self, mark: Option<FileLocationId>, high: Option<FileLocationId>) {
        #[cfg(test)]
        tests::count_visit();
        if mark == Some(self.file) {
            self.witnessed = true;
        } else if mark < Some(self.file) && Some(self.file) <= high {
            // Consecutive exclusions can all belong to one absence.
            if self.witnessed {
                self.arrival += 2;
                self.witnessed = false;
            } else {
                self.arrival = self.arrival.max(1);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldPosition {
    Path,
    OtherLocal,
    Away,
}

// Minimum moves to each possible position after applying the latest
// evidence. Default means any position is possible at allocation.
#[derive(Clone, Copy, Default)]
struct Route {
    path: u64,
    local: u64,
    away: u64,
}

impl Route {
    fn cost(&self, destination: HeldPosition) -> u64 {
        match destination {
            HeldPosition::Path => self.path,
            HeldPosition::OtherLocal => self.local,
            HeldPosition::Away => self.away,
        }
    }

    fn include(self, alternatives: &mut Option<Self>) {
        if let Some(best) = alternatives {
            best.path = best.path.min(self.path);
            best.local = best.local.min(self.local);
            best.away = best.away.min(self.away);
        } else {
            *alternatives = Some(self);
        }
    }

    // Apply simultaneous constraints before allowing a move. Staying
    // costs nothing, every other position is one move from the cheapest.
    fn constrain(&mut self, on_root: Option<bool>, occupied: bool) {
        #[cfg(test)]
        tests::count_route();
        if occupied || on_root == Some(false) {
            self.path = u64::MAX;
        }
        if on_root == Some(false) {
            self.local = u64::MAX;
        } else if on_root == Some(true) {
            self.away = u64::MAX;
        }
        let moved = self.path.min(self.local).min(self.away).saturating_add(1);
        self.path = self.path.min(moved);
        self.local = self.local.min(moved);
        self.away = self.away.min(moved);
    }
}

struct Held {
    file: FileLocationId,
    moves: u64,
    size: u64,
}

struct Lookup {
    live: Option<(VisitBound, u64)>,
    held: Option<Held>,
    // Upper bound for a fresh local lookup. Reaching this bound
    // leaves the validity of an earlier acquisition unchanged.
    acquire_before: Option<ScanSessionId>,
    destination: HeldPosition,
    local_end: bool,
    // Costs before lookup, before lookup with a readable gap since
    // the last sighting, and after a viable acquisition respectively.
    fresh: Route,
    readable: Option<Route>,
    acquired: Option<Route>,
}

impl Lookup {
    fn read(
        row: &sqlx::sqlite::SqliteRow,
        last: &ScanSession,
        held: Option<FileLocationId>,
    ) -> Result<Self, VoomError> {
        let live = match super::optional_file_location_id(row, "live_id")? {
            Some(id) => {
                // Filtering incomplete addresses out of the join would
                // make damage indistinguishable from an empty lookup.
                if checked_u64(row, "live_complete")? != 1 {
                    return Err(invalid_publication());
                }
                let size = required_version_size(row, "live_size")?;
                Some((VisitBound::new(id, checked_u64(row, "live_epoch")?), size))
            }
            None => None,
        };
        let mut acquire_before = None;
        let mut destination = HeldPosition::Path;
        let mut local_end = false;
        let held = if let Some(file) = held {
            let root =
                super::optional_u64_column(row, "held_root")?.ok_or_else(invalid_publication)?;
            let path = string_column(row, "held_locator")?;
            ProviderRelativeLocator::parse_database("held location", &path)?;
            let here = root == last.storage_root_id.0;
            let retired = optional_timestamp_column(row, "held_retired")?.is_some();
            if !here {
                destination = HeldPosition::Away;
            } else if path != string_column(row, "provider_relative_locator")? {
                destination = HeldPosition::OtherLocal;
            }
            let end = super::optional_scan_session_id(row, "held_retirement")?;
            let epoch = checked_u64(row, "held_epoch")?;
            if epoch < u64::from(retired) + u64::from(destination != HeldPosition::Path)
                || end.is_some() && !retired
            {
                return Err(invalid_publication());
            }
            // A foreign retirement can overlap a local scan. Only a
            // local end directly dates the last possible acquisition.
            acquire_before = end.filter(|_| here);
            local_end = here && (!retired || end.is_some());
            Some(Held {
                file,
                moves: epoch - u64::from(retired),
                size: required_version_size(row, "held_size")?,
            })
        } else {
            None
        };
        Ok(Self {
            live,
            held,
            acquire_before,
            destination,
            local_end,
            fresh: Route::default(),
            readable: None,
            acquired: None,
        })
    }

    // Check the last acquisition that can still explain today's hold.
    // A later retirement leaves an earlier acquisition intact.
    fn fits(
        &self,
        walk: &ScanSession,
        occupant: Option<(FileLocationId, u64)>,
        first: Option<u64>,
    ) -> bool {
        if self.acquire_before.is_some_and(|end| end <= walk.id)
            || self
                .held
                .as_ref()
                .is_some_and(|held| first == Some(held.size))
        {
            return false;
        }
        occupant.is_none_or(|(id, size)| {
            let held = self.held.as_ref().map(|bound| bound.file);
            held == Some(id)
                || Some(id) > walk.location_high_watermark_id.max(held)
                || self.held.is_none() && first == Some(size)
        })
    }

    fn occupant(&self) -> Result<Option<(FileLocationId, u64)>, VoomError> {
        let Some((live, size)) = &self.live else {
            return Ok(None);
        };
        live.occupant(*size)
    }

    // An unread completion is still possible on both earlier routes.
    // Only this new explanation requires the file to survive this walk.
    fn mark_readable(&mut self, excluded: bool) {
        let mut candidate = self.fresh;
        if excluded {
            candidate.constrain(None, true);
        }
        candidate.include(&mut self.readable);
    }

    fn acquire(&mut self, needs_gap: bool) {
        let entry = if needs_gap {
            let Some(route) = self.readable else { return };
            route.path
        } else {
            self.fresh.path
        };
        let leave = entry.saturating_add(1);
        let candidate = Route {
            path: entry,
            local: leave,
            away: leave,
        };
        candidate.include(&mut self.acquired);
    }

    fn feasible(&self) -> bool {
        self.acquired.as_ref().is_some_and(|route| {
            self.held
                .as_ref()
                .is_none_or(|held| route.cost(self.destination) <= held.moves)
        })
    }

    fn start(
        &mut self,
        id: ScanSessionId,
        mark: Option<FileLocationId>,
        high: Option<FileLocationId>,
        last_exact: Option<ScanSessionId>,
        occupant: Option<FileLocationId>,
    ) {
        let Some(held) = &self.held else { return };
        let on_root = match mark.cmp(&Some(held.file)) {
            std::cmp::Ordering::Less => Some(false),
            std::cmp::Ordering::Equal => Some(true),
            std::cmp::Ordering::Greater => None,
        };
        let other = occupant.filter(|&file| file != held.file);
        if Some(held.file) <= high {
            let occupied = other.is_some_and(|file| Some(file) <= high);
            self.fresh.constrain(on_root, occupied);
            if let Some(route) = &mut self.readable {
                route.constrain(on_root, occupied);
            }
        }
        // An attributed retirement follows its own start. An undated
        // end can follow the last exact witness immediately.
        if self.acquire_before.is_none_or(|end| id <= end)
            && (self.local_end || Some(id) <= last_exact)
            && let Some(route) = &mut self.acquired
        {
            let allocated = high.max(Some(held.file));
            route.constrain(on_root, other.is_some_and(|file| Some(file) <= allocated));
        }
    }

    fn competing_retirement(
        &mut self,
        id: ScanSessionId,
        file: FileLocationId,
        high: Option<FileLocationId>,
        last_exact: Option<ScanSessionId>,
    ) {
        let Some(held) = &self.held else { return };
        if file == held.file {
            return;
        }
        if Some(held.file) <= high {
            self.fresh.constrain(None, true);
            if let Some(route) = &mut self.readable {
                route.constrain(None, true);
            }
        }
        if self.acquire_before.is_none_or(|end| id < end)
            && (self.local_end || Some(id) < last_exact)
            && let Some(route) = &mut self.acquired
        {
            route.constrain(None, true);
        }
    }
}

struct Inheritance<'a> {
    retirements: Retirements,
    high: Option<FileLocationId>,
    lookup: Option<Lookup>,
    direct: Option<DirectSource<'a>>,
    previous: Option<super::ScanObservation>,
    epoch: u64,
    gap: Gap,
    proof: bool,
}

impl<'a> Inheritance<'a> {
    fn new(direct: Option<DirectSource<'a>>, lookup: Option<Lookup>) -> Self {
        let epoch = direct.as_ref().map_or(0, |d| d.session.root_epoch);
        let proof = direct
            .as_ref()
            .is_some_and(|d| d.agrees && d.published != Some(false));
        Self {
            retirements: Retirements::default(),
            high: None,
            lookup,
            direct,
            previous: None,
            epoch,
            gap: Gap::None,
            proof,
        }
    }

    fn retire(
        &mut self,
        scan: ScanSessionId,
        occupant: Option<(FileLocationId, u64)>,
        tail: bool,
        last_exact: Option<ScanSessionId>,
    ) -> Result<(), VoomError> {
        let file = self.retirements.retire(self.high)?;
        if occupant.is_some_and(|(other, _)| other != file && Some(other) <= self.high) {
            return Err(invalid_publication());
        }
        let lookup = self.lookup.as_mut().ok_or_else(invalid_publication)?;
        lookup.competing_retirement(scan, file, self.high, last_exact);
        if lookup.held.is_none() && tail && self.gap != Gap::Definite {
            // The lookup follows retirement in the same completion.
            lookup.acquire(false);
        }
        self.gap = Gap::Definite;
        Ok(())
    }

    // A verification can exclude an earlier acquisition even without
    // a subsequent sighting. A file witnessed at this start can retire
    // before lookup. Only a later witness dates it through the lookup.
    fn starts<'b>(
        &mut self,
        starts: impl Iterator<Item = (&'b ScanSessionId, &'b Start)>,
        last_exact: Option<ScanSessionId>,
        witnesses: Option<&BTreeMap<ScanSessionId, (FileLocationId, u64)>>,
    ) -> Result<Option<(FileLocationId, u64)>, VoomError> {
        use std::ops::Bound::{Excluded, Unbounded};
        let Some(lookup) = &mut self.lookup else {
            return Ok(None);
        };
        let mut occupant = None;
        for (&id, start) in starts {
            self.high = self.high.max(start.mark);
            if let Some((live, _)) = &mut lookup.live {
                live.observe(start.mark, self.high);
            }
            self.retirements.observe(start.mark, self.high);
            let retiree = self.retirements.occupant()?;
            let witness = witnesses.and_then(|files| {
                files
                    .range((Excluded(id), Unbounded))
                    .next()
                    .map(|(_, file)| *file)
            });
            if let (Some((next, _)), Some((other, _))) = (retiree, witness)
                && next != other
                && Some(next.max(other)) <= self.high
            {
                return Err(invalid_publication());
            }
            let witness = witness.into_iter().chain(retiree).min();
            let live = lookup.occupant()?;
            if witness.is_some() && live.is_some_and(|(file, _)| Some(file) <= self.high) {
                return Err(invalid_publication());
            }
            occupant = witness.or(live);
            let current = witnesses.and_then(|files| files.get(&id)).copied();
            if let (Some((file, _)), Some((other, _))) = (occupant, current)
                && file < other
            {
                // The exact ID also proves every smaller ID was allocated.
                return Err(invalid_publication());
            }
            lookup.start(
                id,
                start.mark,
                self.high,
                last_exact,
                current.or(occupant).map(|(file, _)| file),
            );
            if let Some((file, _)) = occupant
                && Some(file) > start.mark
                && Some(file) <= self.high
            {
                return Err(invalid_publication());
            }
        }
        Ok(occupant)
    }

    fn sighting(
        &mut self,
        row: &sqlx::sqlite::SqliteRow,
        walk: &ScanSession,
        occupant: Option<(FileLocationId, u64)>,
        missing: bool,
    ) -> Result<(), VoomError> {
        if walk.scope != ScanScope::Inventory || !super::has_start_bindings(walk) {
            return Err(invalid_publication());
        }
        let sighting = super::decode_observation_row(row)?;
        supports_discovery(row, &sighting, &walk.scope, false, None)?;
        if super::optional_scan_session_id(row, "walk_group")?.is_some()
            && super::optional_scan_session_id(row, "grouped_source")?.is_none()
        {
            super::membership::decode_group(
                &string_column(row, "group_members")?,
                &sighting,
                true,
            )?;
        }
        let prior = super::optional_scan_session_id(row, "previous_group")?;
        let evidence = self
            .direct
            .as_ref()
            .filter(|d| Some(d.session.id) >= prior)
            .and_then(|d| d.observed.evidence.clone());
        let changed = super::membership::changed(row, &sighting, evidence, false)?;
        let previous = self
            .previous
            .as_ref()
            .or_else(|| self.direct.as_ref().map(|d| &d.observed));
        let matches = !changed
            && self.gap != Gap::Definite
            && self.epoch == walk.root_epoch
            && previous.is_some_and(|p| {
                p.size_bytes == sighting.size_bytes
                    && p.modified_at == sighting.modified_at
                    && p.provider_object_identity == sighting.provider_object_identity
            });
        // Only the first insertion can leave an equal-size legacy file
        // unheld. Completion of a changed group performs a second lookup.
        let first = self.previous.is_none();
        let legacy = first && self.direct.as_ref().is_none_or(|d| d.legacy);
        let indexed = !first || self.direct.as_ref().is_some_and(|d| d.indexed);
        let unpublished = first
            && self
                .direct
                .as_ref()
                .is_some_and(|d| !d.agrees || d.published != Some(true));
        if let Some(lookup) = &mut self.lookup {
            if !matches {
                lookup.acquired = None;
            }
            // A missing entry can only have acquired its hold after
            // the last sighting. Earlier sightings still date moves.
            if !missing {
                let independent = changed || indexed && (!matches || unpublished);
                if independent && lookup.fits(walk, occupant, None)
                    || !changed && legacy && lookup.fits(walk, occupant, Some(sighting.size_bytes))
                {
                    lookup.acquire(false);
                } else if indexed && self.gap == Gap::Possible && lookup.fits(walk, occupant, None)
                {
                    lookup.acquire(true);
                }
            }
            lookup.readable = None;
        }
        self.proof &= matches;
        self.epoch = walk.root_epoch;
        self.previous = Some(sighting);
        self.gap = Gap::None;
        Ok(())
    }
}

// The shared ledger readers also decode stored values. Keep the cause
// on query errors, but never echo a malformed timestamp or payload.
fn ledger_error(error: VoomError) -> VoomError {
    match &error {
        VoomError::Database {
            source: Some(cause),
            ..
        } if cause.is::<sqlx::Error>() => error,
        _ => invalid_publication(),
    }
}

impl PublicationPage {
    // Rows from different path queries share a snapshot. Validate physical
    // positions once, but check the ordinal of every individual sighting.
    async fn batch(
        &mut self,
        tx: &mut StoreTx<'_>,
        row: &sqlx::sqlite::SqliteRow,
        walk: &ScanSession,
    ) -> Result<super::ScanBatchOutcome, VoomError> {
        let sequence = publication_value(checked_u64(row, "batch_sequence"))?;
        if let Some(batch) = self.batches.0.get(&(walk.id, sequence)) {
            if publication_value(checked_u64(row, "ordinal"))? >= batch.accepted_observation_count {
                return Err(invalid_publication());
            }
            return Ok(batch.clone());
        }
        let positions = sqlx::query(
            "SELECT count(*) AS actual_count,min(ordinal) AS first_ordinal,
                    max(ordinal) AS last_ordinal,
                    max(CASE WHEN ?3 THEN evidence_json IS NOT NULL ELSE 0 END) AS inventory_evidence
             FROM scan_observations WHERE scan_session_id=?1 AND batch_sequence=?2",
        )
        .bind(i64_from_u64(walk.id.0, "inventory session")?)
        .bind(i64_from_u64(sequence, "inventory batch")?)
        .bind(walk.scope == ScanScope::Inventory)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("inventory batch positions", e))?;
        let batch = publication_value(validate_batch_positions(row, walk, &positions))?;
        if checked_u64(&positions, "inventory_evidence")? != 0 {
            return Err(invalid_publication());
        }
        publication_value(self.batches.record(batch.clone()))?;
        Ok(batch)
    }

    // Check dispatch and start integrity once for walks shared by a page.
    async fn walks(
        &mut self,
        tx: &mut StoreTx<'_>,
        last: &ScanSession,
        ids: &[ScanSessionId],
    ) -> Result<(), VoomError> {
        let missing: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| !self.checked.contains_key(id))
            .collect();
        for (walk, start) in self
            .chronology
            .read_page(tx, last, &missing)
            .await
            .map_err(ledger_error)?
        {
            if walk.storage_root_id != last.storage_root_id {
                return Err(invalid_publication());
            }
            if walk.id != last.id {
                super::requests::check_evidence_binding(tx, &walk).await?;
            }
            // A request can end before dispatch. Only a running walk
            // could have accepted a batch, even for a different path.
            if !start.started && walk.batch_count != 0 {
                return Err(invalid_publication());
            }
            // A lost target can hide the direct source itself. Check
            // physical rows even when both parent counters say zero.
            if matches!(walk.scope, ScanScope::Verify(_)) {
                if walk.observation_count > 1
                    || (walk.status == voom_core::ScanSessionStatus::Succeeded
                        && walk.observation_count == 0)
                {
                    return Err(invalid_publication());
                }
                super::validate_completion_ledger_in_tx(tx, &walk, None)
                    .await
                    .map_err(ledger_error)?;
            }
            if start.started {
                if let Some(mark) = start.mark {
                    self.chronology
                        .last_start
                        .entry(mark)
                        .and_modify(|id| *id = (*id).max(walk.id))
                        .or_insert(walk.id);
                }
                self.chronology.local.insert(walk.id, start);
            }
            self.checked.insert(walk.id, walk);
        }
        Ok(())
    }

    // Keep disjoint (after, through] ranges for this root and transaction.
    // Adjacent entries often have different publishers but share a suffix.
    async fn starts(
        &mut self,
        tx: &mut StoreTx<'_>,
        last: &ScanSession,
        mut after: ScanSessionId,
    ) -> Result<(), VoomError> {
        let mut begin = after;
        let mut end = last.id;
        let overlaps: Vec<_> = self
            .ranges
            .range(..=end)
            .filter(|(_, through)| **through >= begin)
            .map(|(&start, &through)| (start, through))
            .collect();
        for (start, through) in overlaps {
            self.read_starts(tx, last, after, start).await?;
            self.ranges.remove(&start);
            begin = begin.min(start);
            end = end.max(through);
            after = through;
        }
        self.read_starts(tx, last, after, last.id).await?;
        self.ranges.insert(begin, end);
        Ok(())
    }

    // Seek by ID as in Starts::load. The walk index excludes verification.
    async fn read_starts(
        &mut self,
        tx: &mut StoreTx<'_>,
        last: &ScanSession,
        mut after: ScanSessionId,
        through: ScanSessionId,
    ) -> Result<(), VoomError> {
        while after < through {
            let rows = sqlx::query(
                "SELECT s.id AS scan,w.id,w.provider_relative_locator,v.size_bytes
                 FROM scan_sessions s NOT INDEXED
                 LEFT JOIN file_locations w ON w.id=s.location_high_watermark_id
                   AND w.retired_at IS NOT NULL AND w.epoch=1
                 LEFT JOIN file_versions v ON v.id=w.file_version_id
                 WHERE s.storage_root_id=? AND s.id>? AND s.id<=?
                 ORDER BY s.id LIMIT 32",
            )
            .bind(i64_from_u64(
                last.storage_root_id.0,
                "inventory witness root",
            )?)
            .bind(i64_from_u64(after.0, "inventory start")?)
            .bind(i64_from_u64(through.0, "inventory endpoint")?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("inventory start witnesses", e))?;
            let mut ids = Vec::with_capacity(rows.len());
            for row in &rows {
                after = ScanSessionId(checked_u64(row, "scan")?);
                ids.push(after);
                if let Some(file) = super::optional_file_location_id(row, "id")? {
                    let path = string_column(row, "provider_relative_locator")?;
                    let size = required_version_size(row, "size_bytes")?;
                    self.witnesses
                        .entry(path)
                        .or_default()
                        .insert(after, (file, size));
                }
            }
            self.walks(tx, last, &ids).await?;
            if rows.len() < 32 {
                break;
            }
        }
        Ok(())
    }

    // A deleted group and observation can agree about an absence. The
    // accepted batch ledger must independently account for every position.
    async fn coverage(&mut self, tx: &mut StoreTx<'_>, id: ScanSessionId) -> Result<(), VoomError> {
        if self.covered.insert(id) {
            let walk = self.checked.get(&id).ok_or_else(invalid_publication)?;
            // Only full scans can have completion-only evidence. Avoid
            // collecting unpublished payloads on these legacy walks.
            if walk.scope == ScanScope::Inventory {
                super::validate_completion_ledger_in_tx(tx, walk, None)
                    .await
                    .map_err(ledger_error)?;
                return Ok(());
            }
            let summary = super::validate_completion_batches_in_tx(tx, walk)
                .await
                .map_err(ledger_error)?;
            if summary.batch_count != walk.batch_count
                || summary.observation_count != walk.observation_count
            {
                return Err(invalid_publication());
            }
            super::validate_completion_observation_distribution_in_tx(tx, walk).await?;
            // An omitted path has no direct batch to date. If the last
            // completion-only batch can predate indexing, all earlier ones can.
            if let Some(sequence) = summary.last_unmarked_sequence
                && !could_predate_index(tx, walk.storage_root_id, (id, sequence), self).await?
            {
                return Err(invalid_publication());
            }
        }
        Ok(())
    }

    async fn check_baseline(
        &mut self,
        tx: &mut StoreTx<'_>,
        last: &ScanSession,
        row: &sqlx::sqlite::SqliteRow,
        after: ScanSessionId,
    ) -> Result<(), VoomError> {
        let Some(prior) = super::optional_scan_session_id(row, "baseline")? else {
            return Ok(());
        };
        // The walk loop checks every later inventory on its own turn.
        // An earlier comparison can precede even the direct publisher.
        if prior > after || super::optional_scan_session_id(row, "grouped_source")?.is_none() {
            return Ok(());
        }
        self.walks(tx, last, &[prior]).await?;
        if super::optional_scan_session_id(row, "prior_sighting")?.is_none() {
            return self.coverage(tx, prior).await;
        }
        let walk = self
            .checked
            .get(&prior)
            .ok_or_else(invalid_publication)?
            .clone();
        let sql = page_sql(
            "SELECT o.*,o.scan_session_id AS incoming_ordinal FROM scan_observations o
             WHERE o.scan_session_id=? AND o.provider_relative_locator=?",
        );
        let previous = sqlx::query(&sql)
            .bind(i64_from_u64(prior.0, "inventory baseline")?)
            .bind(string_column(row, "provider_relative_locator")?)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("inventory comparison batch", e))?;
        self.batch(tx, &previous, &walk).await?;
        let observed = publication_value(super::decode_observation_row(&previous))?;
        publication_value(supports_discovery(
            &previous,
            &observed,
            &walk.scope,
            false,
            None,
        ))?;
        if super::optional_scan_session_id(row, "previous_group")?.is_some() {
            publication_value(super::membership::decode_group(
                &string_column(row, "previous_members")?,
                &observed,
                false,
            ))?;
        }
        Ok(())
    }

    async fn before_first_sighting(
        tx: &mut StoreTx<'_>,
        root: i64,
        path: &str,
    ) -> Result<ScanSessionId, VoomError> {
        let row = sqlx::query(
            "SELECT o.scan_session_id FROM scan_observations o CROSS JOIN scan_sessions s
             ON s.id=o.scan_session_id WHERE o.provider_relative_locator=? AND s.storage_root_id=?
             ORDER BY o.scan_session_id LIMIT 1",
        )
        .bind(path)
        .bind(root)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("first inventory sighting", e))?;
        let first = checked_u64(&row, "scan_session_id")?;
        Ok(ScanSessionId(
            first.checked_sub(1).ok_or_else(invalid_publication)?,
        ))
    }

    // A page belongs to one root and one snapshot. A trailing verification
    // dates active acquisitions too, even when no later inventory ran.
    async fn latest_session(
        &mut self,
        tx: &mut StoreTx<'_>,
        last: &ScanSession,
    ) -> Result<ScanSession, VoomError> {
        if let Some(session) = &self.latest {
            return Ok(session.clone());
        }
        let row = sqlx::query(
            "SELECT id FROM scan_sessions NOT INDEXED WHERE storage_root_id=? AND id>=? ORDER BY id DESC LIMIT 1",
        )
        .bind(i64_from_u64(last.storage_root_id.0, "inventory root")?)
        .bind(i64_from_u64(last.id.0, "latest sighting")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("latest inventory session", e))?;
        let session = evidence_session(tx, ScanSessionId(checked_u64(&row, "id")?)).await?;
        super::requests::check_evidence_binding(tx, &session).await?;
        self.latest = Some(session.clone());
        Ok(session)
    }

    // An unread full walk preserves discovery. To explain lost proof
    // with a readable omission, a forced occupant must have survived.
    async fn omission(
        &mut self,
        tx: &mut StoreTx<'_>,
        walk: &ScanSession,
        entry: InventoryEntryId,
        state: &mut Inheritance<'_>,
        occupant: Option<(FileLocationId, u64)>,
        tail: bool,
    ) -> Result<(), VoomError> {
        if walk.status != voom_core::ScanSessionStatus::Succeeded || state.gap == Gap::Definite {
            return Ok(());
        }
        let lookup = state.lookup.as_mut().ok_or_else(invalid_publication)?;
        if walk.scope == ScanScope::Full {
            if let Some((file, _)) = occupant
                && Some(file) <= state.high
                && !self.protected(tx, walk, entry, file).await?
            {
                return Ok(());
            }
            // A missing lookup must find the survivor immediately.
            // A later relist may instead pay to enter after completion.
            let excluded = if let Some(held) = &lookup.held
                && Some(held.file) <= walk.location_high_watermark_id
                && occupant.is_none_or(|(id, _)| id != held.file)
            {
                !self.protected(tx, walk, entry, held.file).await?
            } else {
                false
            };
            if tail && excluded {
                return Ok(());
            }
            if !tail {
                lookup.mark_readable(excluded);
            }
            state.gap = Gap::Possible;
        } else {
            state.gap = Gap::Definite;
        }
        if tail && lookup.fits(walk, occupant, None) {
            lookup.acquire(false);
        }
        Ok(())
    }

    fn local_walk(&self, row: &sqlx::sqlite::SqliteRow) -> Result<ScanSession, VoomError> {
        let id = ScanSessionId(checked_u64(row, "incoming_ordinal")?);
        self.checked
            .get(&id)
            .cloned()
            .ok_or_else(invalid_publication)
    }

    // Include the publisher's start in the shared location history.
    // Sighting comparisons still begin after the direct observation.
    async fn inheritance_bounds(
        &mut self,
        tx: &mut StoreTx<'_>,
        last: &ScanSession,
        path: &str,
        direct: Option<&DirectSource<'_>>,
    ) -> Result<(ScanSessionId, ScanSessionId), VoomError> {
        if let Some(d) = direct {
            let id = d.session.id;
            self.walks(tx, last, &[id]).await?;
            let before = id.0.checked_sub(1).ok_or_else(invalid_publication)?;
            Ok((id, ScanSessionId(before)))
        } else {
            let root = i64_from_u64(last.storage_root_id.0, "inventory root")?;
            let before = Self::before_first_sighting(tx, root, path).await?;
            Ok((before, before))
        }
    }

    async fn check_inheritance(
        &mut self,
        tx: &mut StoreTx<'_>,
        row: &sqlx::sqlite::SqliteRow,
        last: &ScanSession,
        lookup: Option<Lookup>,
        direct: Option<DirectSource<'_>>,
    ) -> Result<(), VoomError> {
        use std::ops::Bound::{Excluded, Included};
        let path = string_column(row, "provider_relative_locator")?;
        let root = i64_from_u64(last.storage_root_id.0, "inventory root")?;
        let missing = entry_state(row)?.0;
        let entry = InventoryEntryId(checked_u64(row, "incoming_ordinal")?);
        let prior_starts = self.checked.len();
        let (lower_bound, mut starts_after) = self
            .inheritance_bounds(tx, last, &path, direct.as_ref())
            .await?;
        let endpoint = self.latest_session(tx, last).await?;
        let latest = i64_from_u64(endpoint.id.0, "latest session")?;
        self.starts(tx, &endpoint, starts_after).await?;
        let last_exact = lookup
            .as_ref()
            .and_then(|l| l.held.as_ref())
            .and_then(|held| self.chronology.last_start.get(&held.file).copied());
        let mut after = lower_bound;
        let mut state = Inheritance::new(direct, lookup);
        state.retirements = self
            .retirements(tx, last.storage_root_id, &path, after)
            .await?;
        let sql = page_sql(INHERITANCE_WALKS);
        while after < endpoint.id {
            let rows = sqlx::query(&sql)
                .bind(root)
                .bind(&path)
                .bind(
                    i64_from_u64(after.0, "previous sighting")?
                        .checked_add(1)
                        .ok_or_else(invalid_publication)?,
                )
                .bind(latest)
                .fetch_all(tx.raw_conn())
                .await
                .map_err(|e| VoomError::database_context("inventory proof continuity", e))?;
            for row in &rows {
                let walk = self.local_walk(row)?;
                let id = walk.id;
                publication_value(validate_walk_groups(row))?;
                let occupant = state.starts(
                    self.chronology
                        .local
                        .range((Excluded(starts_after), Included(id))),
                    last_exact,
                    self.witnesses.get(&path),
                )?;
                starts_after = id;
                after = id;
                let seen = super::optional_scan_session_id(row, "scan_session_id")?.is_some();
                let retired = state
                    .retirements
                    .order
                    .front()
                    .is_some_and(|&(scan, _)| scan == id);
                if checked_u64(row, "retirements")? != u64::from(retired) {
                    return Err(invalid_publication());
                }
                if seen {
                    if retired || id > last.id {
                        return Err(invalid_publication());
                    }
                    self.batch(tx, row, &walk).await?;
                    self.check_baseline(tx, last, row, lower_bound).await?;
                    publication_value(state.sighting(row, &walk, occupant, missing))?;
                } else if id <= last.id || missing {
                    self.coverage(tx, id).await?;
                    let tail = id > last.id;
                    if retired {
                        self.sidecar_walk(tx, walk.storage_root_id, id).await?;
                        if self.sidecars.contains(&(id, entry)) {
                            return Err(invalid_publication());
                        }
                        state.retire(id, occupant, tail, last_exact)?;
                    } else {
                        self.omission(tx, &walk, entry, &mut state, occupant, tail)
                            .await?;
                    }
                }
            }
            if rows.len() < 32 {
                break;
            }
        }
        state.starts(
            self.chronology
                .local
                .range((Excluded(starts_after), Included(endpoint.id))),
            last_exact,
            self.witnesses.get(&path),
        )?;
        if state.previous.is_none() && lower_bound != last.id {
            return Err(invalid_publication());
        }
        self.finish_inheritance(row, &state, prior_starts)
    }

    // A missing flag alone is a membership conflict. Without a withheld
    // ID or a subsequent successful walk there is no omission lookup to
    // contradict, even during verification.
    fn has_later_completion(&self, last: ScanSessionId) -> bool {
        use std::ops::Bound::{Excluded, Unbounded};
        self.checked
            .range((Excluded(last), Unbounded))
            .any(|(_, walk)| {
                matches!(walk.scope, ScanScope::Inventory | ScanScope::Full)
                    && walk.status == voom_core::ScanSessionStatus::Succeeded
            })
    }

    fn finish_inheritance(
        &self,
        row: &sqlx::sqlite::SqliteRow,
        state: &Inheritance<'_>,
        prior_starts: usize,
    ) -> Result<(), VoomError> {
        if self.checked.len() != prior_starts {
            // Epoch is assigned on request, even if the attempt never
            // started. Only the latest holder may still own this root.
            let mut earlier: Option<&ScanSession> = None;
            for walk in self.checked.values() {
                if earlier.is_some_and(|prior| {
                    prior.terminal_at.is_none() || prior.root_epoch > walk.root_epoch
                }) {
                    return Err(invalid_publication());
                }
                earlier = Some(walk);
            }
            self.chronology.check_root(
                &self
                    .chronology
                    .local
                    .iter()
                    .map(|(&id, start)| (id, start))
                    .collect(),
            )?;
        }
        let (missing, verified) = entry_state(row)?;
        let bare_missing = missing
            && held_location(row, verified)?.is_none()
            && !self.has_later_completion(ScanSessionId(checked_u64(row, "last_session_id")?));
        if !state.retirements.order.is_empty()
            || (verified.is_some() && !state.proof)
            || (!bare_missing
                && verified.is_none()
                && state.lookup.as_ref().is_none_or(|l| !l.feasible()))
        {
            return Err(invalid_publication());
        }
        Ok(())
    }

    async fn held_retirement(
        &mut self,
        tx: &mut StoreTx<'_>,
        row: &sqlx::sqlite::SqliteRow,
        last: &ScanSession,
        end: ScanSessionId,
    ) -> Result<(), VoomError> {
        let root = StorageRootId(checked_u64(row, "held_root")?);
        let path = string_column(row, "held_locator")?;
        ProviderRelativeLocator::parse_database("held location", &path)?;
        let file = FileLocationId(checked_u64(row, "withheld_location_id")?);
        let moved = root != last.storage_root_id
            || path != string_column(row, "provider_relative_locator")?;
        let endpoint = self.latest_session(tx, last).await?;
        let allocation = self
            .allocations
            .entry(root)
            .or_default()
            .through(tx, &endpoint, root, end)
            .await?;
        let completed = allocation.full_completion.ok_or_else(invalid_publication)?;
        let high = allocation.high;
        let rows = sqlx::query(RETIREMENT_AT_ADDRESS)
            .bind(i64_from_u64(root.0, "retirement root")?)
            .bind(&path)
            .bind(i64_from_u64(end.0, "retirement session")?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("inventory retirement", e))?;
        let [retired] = rows.as_slice() else {
            return Err(invalid_publication());
        };
        if FileLocationId(checked_u64(retired, "id")?) != file
            || checked_u64(row, "held_epoch")? <= u64::from(moved)
            || timestamp_column(row, "held_retired")? != completed
            || checked_u64(retired, "seen")? != 0
        {
            return Err(invalid_publication());
        }
        if let Some(other) = super::optional_file_location_id(retired, "survivor")?
            && (checked_u64(retired, "live_complete")? != 1
                || checked_u64(retired, "survivor_epoch")? == 0 && Some(other) <= high)
        {
            return Err(invalid_publication());
        }
        if let Some(other) = self
            .successors
            .entry((root, path.clone()))
            .or_default()
            .lowest_after(tx, root, &path, end)
            .await?
            && Some(other) <= high
        {
            return Err(invalid_publication());
        }
        self.sidecar_walk(tx, root, end).await
    }

    async fn retirements(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        path: &str,
        mut after: ScanSessionId,
    ) -> Result<Retirements, VoomError> {
        let root = i64_from_u64(root.0, "retirement root")?;
        let mut files = Retirements::default();
        // One indexed seek per retirement. Each must advance to a
        // distinct validated local full walk. The walk checks uniqueness.
        while let Some(row) = sqlx::query(NEXT_RETIREMENT)
            .bind(root)
            .bind(path)
            .bind(i64_from_u64(after.0, "retirement session")?)
            .fetch_optional(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("inventory retirement", e))?
        {
            let scan = ScanSessionId(checked_u64(&row, "retired_by_scan_session_id")?);
            let completed = self
                .chronology
                .local
                .get(&scan)
                .and_then(|s| s.full_completion)
                .ok_or_else(invalid_publication)?;
            let file = FileLocationId(checked_u64(&row, "id")?);
            let epoch = checked_u64(&row, "epoch")?;
            if scan <= after
                || string_column(&row, "address_state")? != "rooted"
                || epoch == 0
                || publication_value(timestamp_column(&row, "retired_at"))? != completed
                || checked_u64(&row, "complete")? != 1
            {
                return Err(invalid_publication());
            }
            let size = required_version_size(&row, "size_bytes")?;
            files.insert(scan, VisitBound::new(file, epoch - 1), size);
            after = scan;
        }
        Ok(files)
    }
}

async fn evidence_session(
    tx: &mut StoreTx<'_>,
    id: ScanSessionId,
) -> Result<ScanSession, VoomError> {
    let row = sqlx::query(super::MUTATION_SELECT_SCAN_SESSION)
        .bind(i64_from_u64(id.0, "verification source")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("verification source", e))?;
    publication_value(super::row_to_mutation_session(&row))
}

// A newer inventory can replace the live group. The original selected
// proof still has to describe its pinned historical group.
async fn validate_selected_proof(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    observed: &super::ScanObservation,
    pin: Option<&super::VerificationPin>,
    live: &sqlx::sqlite::SqliteRow,
) -> Result<Option<InventoryGroup>, VoomError> {
    let Some(pin) = pin else {
        // Before 0066 selection walked the tree. An earlier pin proves
        // this catalog already required one, even before 0067 requests.
        // A surviving assignment on the original revision also rules
        // out the old format. A tree walk made that revision ineligible.
        let previous = sqlx::query(
            "SELECT EXISTS(SELECT 1 FROM verification_membership WHERE session_id<?1)
             OR EXISTS(SELECT 1 FROM verification_groups WHERE primary_locator=?2
                AND inventory_session_id=(SELECT max(id) FROM scan_sessions
                    WHERE storage_root_id=?3 AND scope='inventory' AND id<?1)) AS pinned",
        )
        .bind(i64_from_u64(session.id.0, "verification session")?)
        .bind(observed.provider_relative_locator.as_str())
        .bind(i64_from_u64(
            session.storage_root_id.0,
            "verification root",
        )?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("historical verification format", e))?;
        return if checked_u64(&previous, "pinned")? != 0 {
            Err(invalid_publication())
        } else {
            Ok(None)
        };
    };
    let revision = evidence_session(tx, pin.inventory_session_id).await?;
    if revision.id.0 == 0
        || revision.id >= session.id
        || revision.storage_root_id != session.storage_root_id
        || revision.owner_node_id != session.owner_node_id
        || revision.root_epoch != session.root_epoch
        || revision.scope != ScanScope::Inventory
        || revision.status != voom_core::ScanSessionStatus::Succeeded
    {
        return Err(invalid_publication());
    }

    super::requests::check_evidence_binding(tx, &revision).await?;
    let locator = &observed.provider_relative_locator;
    let group = super::membership::historical_group_in_tx(tx, &revision, locator, true).await?;
    if !super::membership::matches_inventory(observed, &group)
        || super::group_digest(revision.id, &group)? != pin.digest
    {
        return Err(invalid_publication());
    }
    let displaced: i64 = sqlx::query_scalar(ADMISSION_SQL)
        .bind(i64_from_u64(
            session.storage_root_id.0,
            "verification root",
        )?)
        .bind(i64_from_u64(revision.id.0, "inventory revision")?)
        .bind(i64_from_u64(session.id.0, "verification session")?)
        .bind(i64_from_u64(session.root_epoch, "verification epoch")?)
        .bind(locator.as_str())
        .bind(i64_from_u64(session.owner_node_id.0, "verification owner")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("verification admission", e))?;
    if displaced != 0 {
        return Err(invalid_publication());
    }
    check_prior_selections(tx, session, pin, &group, live).await?;
    Ok(Some(group))
}

// An interrupted inventory still changes the latest selection key.
// A full walk can leave the path unread, but must have released the
// root under the same owner and epoch, without retiring this movie.
// Start from sessions too. A selection can lose both its pin and sighting,
// while an interrupted attempt with no accepted batch needs no sighting.
pub(super) const ADMISSION_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM scan_sessions w NOT INDEXED
        WHERE w.storage_root_id=?1 AND w.id>?2 AND w.id<?3
          AND (w.scope='inventory' OR w.root_epoch IS NOT ?4 OR w.owner_node_id IS NOT ?6
               OR w.status IN ('requested','running') OR w.terminal_at IS NULL
               OR (w.scope='verify' AND w.target_locator=?5
                   AND (w.observation_count<>0 OR w.batch_count<>0 OR w.status='succeeded'
                        OR EXISTS(SELECT 1 FROM scan_observation_batches b WHERE b.scan_session_id=w.id)
                        OR EXISTS(SELECT 1 FROM scan_observations d WHERE d.scan_session_id=w.id))
                   AND NOT EXISTS(SELECT 1 FROM scan_observations seen
                         WHERE seen.scan_session_id=w.id AND seen.provider_relative_locator=?5))))
     OR EXISTS(SELECT 1 FROM verification_membership v
        LEFT JOIN scan_sessions s ON s.id=v.session_id
        WHERE v.inventory_session_id=?2 AND v.primary_locator=?5
          AND v.session_id>?2 AND v.session_id<?3
          AND (s.storage_root_id IS NOT ?1 OR s.scope IS NOT 'verify' OR s.target_locator IS NOT ?5))
     OR EXISTS(SELECT 1 FROM file_locations f
        WHERE f.storage_root_id=?1 AND f.provider_relative_locator=?5
          AND f.retired_by_scan_session_id>?2 AND f.retired_by_scan_session_id<?3)";

pub(super) fn prior_selections_sql() -> String {
    format!(
        "SELECT d.*, {PROOF_SHAPE}, p.*, g.digest, src.*,
            c.node_id=src.owner_node_id AS owner_incarnation_valid,
            mark.storage_root_id AS watermark_root,
            EXISTS(SELECT 1 FROM file_locations f WHERE f.retired_by_scan_session_id=src.id)
                AS has_retirements,
            b.request_hash, b.accepted_at, b.published_at_acceptance,
            b.previous_sequence, b.observation_count AS batch_observation_count,
            b.cumulative_observation_count, NULL AS predecessor_sequence,
            NULL AS predecessor_cumulative_observation_count,
            EXISTS(SELECT 1 FROM scan_observations extra
                WHERE extra.scan_session_id=src.id LIMIT 1 OFFSET 1) AS extra_selected_observation,
            EXISTS(SELECT 1 FROM scan_observation_batches other
                WHERE other.scan_session_id=src.id LIMIT 1 OFFSET 1) AS extra_batch,
            t.id AS linked_ticket, l.ticket_id AS lease_ticket
         FROM scan_observations d
         CROSS JOIN scan_sessions src ON src.id=d.scan_session_id
         LEFT JOIN node_incarnations c ON c.incarnation_id=src.owner_incarnation_id
         LEFT JOIN file_locations mark ON mark.id=src.location_high_watermark_id
         LEFT JOIN scan_observation_batches b ON b.scan_session_id=src.id AND b.sequence=0
         LEFT JOIN verification_membership p ON p.session_id=src.id
         LEFT JOIN verification_groups g ON g.inventory_session_id=p.inventory_session_id
            AND g.primary_locator=p.primary_locator
         LEFT JOIN tickets t ON t.id=p.ticket_id
         LEFT JOIN leases l ON l.id=p.lease_id
         WHERE d.provider_relative_locator=?1 AND d.scan_session_id>?2
           AND d.scan_session_id<?3 AND src.storage_root_id=?4
         ORDER BY d.scan_session_id LIMIT 32",
    )
}

// Both published and interrupted verifications can have a start
// watermark. Neither can retire a location, even on another path.
pub(super) fn validate_prior_locations(
    row: &sqlx::sqlite::SqliteRow,
    session: &ScanSession,
) -> Result<(), VoomError> {
    if checked_u64(row, "has_retirements")? != 0
        || (session.location_high_watermark_id.is_some()
            && super::optional_u64_column(row, "watermark_root")?.map(StorageRootId)
                != Some(session.storage_root_id))
    {
        return Err(invalid_publication());
    }
    Ok(())
}

// One admission interval already covers the shorter prefix for each repeat.
async fn check_prior_selections(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    pin: &super::VerificationPin,
    group: &voom_core::InventoryGroup,
    live: &sqlx::sqlite::SqliteRow,
) -> Result<(), VoomError> {
    let mut after = pin.inventory_session_id;
    let sql = prior_selections_sql();
    loop {
        let rows = sqlx::query(&sql)
            .bind(group.primary.provider_relative_locator.as_str())
            .bind(i64_from_u64(after.0, "prior verification cursor")?)
            .bind(i64_from_u64(session.id.0, "verification session")?)
            .bind(i64_from_u64(
                session.storage_root_id.0,
                "verification root",
            )?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("prior verification", e))?;
        if rows.is_empty() {
            return Ok(());
        }
        let mut page = Vec::with_capacity(rows.len());
        for row in &rows {
            let prior = publication_value(historical_session(row, session))?;
            publication_value(validate_prior_locations(row, &prior))?;
            let previous = publication_value(SqliteScanSessionRepo::decode_verification_pin(
                Some(row),
                &prior,
            ))?
            .ok_or_else(invalid_publication)?;
            if prior.scope != session.scope
                || prior.root_epoch != session.root_epoch
                || previous.inventory_session_id != pin.inventory_session_id
                || previous.digest != pin.digest
            {
                return Err(invalid_publication());
            }
            let batch = publication_value(super::validate_batch_link(row, prior.id, 0))?;
            if prior.batch_count != 1
                || prior.observation_count != 1
                || batch.accepted_observation_count != 1
                || !super::is_lowercase_sha256(&string_column(row, "request_hash")?)
                || checked_u64(row, "batch_sequence")? != 0
                || checked_u64(row, "ordinal")? != 0
                || checked_u64(row, "extra_selected_observation")? != 0
                || checked_u64(row, "extra_batch")? != 0
            {
                return Err(invalid_publication());
            }
            let observed = publication_value(super::decode_observation_row(row))?;
            publication_value(validate_proof_shape(row))?;
            if !publication_value(supports_discovery(
                row,
                &observed,
                &prior.scope,
                false,
                None,
            ))? || !super::membership::matches_inventory(&observed, group)
            {
                return Err(invalid_publication());
            }
            // Every accepted selection published. The live location is
            // shared, but only each start's own watermark can establish it.
            let proof = observed.evidence.as_ref().ok_or_else(invalid_publication)?;
            publication_value(validate_sidecar_metadata(proof))?;
            validate_published_streams(&proof.probe_snapshot)?;
            if publication_value(established_publication(live, &prior, &observed))? == Some(false) {
                return Err(invalid_publication());
            }
            after = prior.id;
            page.push((prior, previous));
        }
        super::requests::check_prior_dispatches(tx, &page).await?;
        if rows.len() < 32 {
            return Ok(());
        }
    }
}

pub(super) async fn entry(
    tx: &mut StoreTx<'_>,
    row: &sqlx::sqlite::SqliteRow,
    page: &mut PublicationPage,
) -> Result<(InventoryEntry, Option<InventoryGroup>), VoomError> {
    // A pending walk can be a waiting key, but only a started session
    // with an accepted batch can supply the current sighting.
    let last = publication_value(super::row_to_mutation_session(row))?;
    let root = StorageRootId(publication_value(checked_u64(row, "entry_root"))?);
    let last_session_id = ScanSessionId(publication_value(checked_u64(row, "last_session_id"))?);
    if last.storage_root_id != root
        || last.id != last_session_id
        || !super::has_start_bindings(&last)
    {
        return Err(VoomError::database("invalid inventory observation source"));
    }
    page.batch(tx, row, &last).await?;
    if !publication_value(super::published_at_acceptance(row))? {
        return Err(VoomError::database(
            "inventory batch was not indexed at acceptance",
        ));
    }
    if last.scope == ScanScope::Inventory && checked_u64(row, "has_evidence")? != 0 {
        return Err(invalid_publication());
    }
    let (missing, verified_at) = publication_value(entry_state(row))?;
    let session_id = |column| publication_value(super::optional_scan_session_id(row, column));
    let completed = session_id("completed_inventory")?;
    // Inventory completion proves absence. A full walk may leave a path
    // unread, so require an attributed retirement to infer absence there.
    if checked_u64(row, "superseded")? != 0
        || (!missing
            && (completed.is_some_and(|id| id > last_session_id)
                || checked_u64(row, "later_retirement")? != 0))
    {
        return Err(VoomError::database(
            "inventory sighting contradicts later history",
        ));
    }
    // Keep the historical walk off the nested scan admission future.
    let selected_group = Box::pin(validate_publication(
        tx,
        row,
        &last,
        (missing, verified_at),
        page,
    ))
    .await?;
    // A full sighting can carry a hold without replaying acquisition.
    if let Some(end) = session_id("held_retirement")? {
        Box::pin(page.held_retirement(tx, row, &last, end))
            .await
            .map_err(ledger_error)?;
    }
    let stale = last.root_epoch != publication_value(checked_u64(row, "current_epoch"))?;
    let revision = session_id("membership_session_id")?;
    let latest = session_id("latest_inventory")?;
    let locator = publication_value(
        string_column(row, "provider_relative_locator")
            .and_then(|path| ProviderRelativeLocator::parse_database("inventory locator", &path)),
    )?;
    // A bound completion publishes a group for each observed primary,
    // including singletons. A missing group and link cannot vouch for each other.
    let expected = session_id("expected_revision")?;
    let grouped = session_id("grouped_revision")?;
    if revision != grouped
        || grouped != expected
        || revision.is_some_and(|id| id > last_session_id)
        || publication_value(super::optional_u64_column(row, "completed_lease"))?
            != publication_value(super::optional_u64_column(row, "inventory_lease"))?
    {
        return Err(VoomError::database("invalid inventory revision reference"));
    }
    // A pre-upgrade verification performed a new walk. It could have
    // followed a full sighting, so it cannot vouch for an earlier group.
    let verified = session_id("verified_revision")?;
    let lease = publication_value(super::optional_u64_column(row, "verification_lease"))?;
    let source = match (&last.scope, verified) {
        (ScanScope::Inventory, None) => Some(last_session_id),
        (ScanScope::Full, None) => None,
        (ScanScope::Verify(target), pin) if target == &locator => {
            if pin.is_some() != lease.is_some()
                || pin.is_some_and(|id| id >= last_session_id)
                || pin.zip(revision).is_some_and(|(a, b)| a != b)
            {
                return Err(VoomError::database(
                    "invalid verification membership reference",
                ));
            }
            pin
        }
        _ => return Err(VoomError::database("invalid inventory sighting linkage")),
    };
    let membership_session_id =
        revision.filter(|id| !stale && !missing && Some(*id) == latest && Some(*id) == source);
    let group = current_group(tx, &last, &locator, membership_session_id, selected_group).await?;
    let verified_at = publication_value(verified_at.map(iso8601).transpose())?;
    Ok((
        InventoryEntry {
            membership_session_id,
            id: InventoryEntryId(publication_value(checked_u64(row, "incoming_ordinal"))?),
            storage_root_id: root,
            provider_relative_locator: locator,
            size_bytes: publication_value(checked_u64(row, "size_bytes"))?,
            modified_at: publication_value(timestamp_column(row, "modified_at").and_then(iso8601))?,
            last_session_id,
            verified_at: if stale { None } else { verified_at },
            missing,
            stale_root: stale,
        },
        group,
    ))
}

async fn current_group(
    tx: &mut StoreTx<'_>,
    last: &ScanSession,
    locator: &ProviderRelativeLocator,
    membership: Option<ScanSessionId>,
    selected_group: Option<InventoryGroup>,
) -> Result<Option<InventoryGroup>, VoomError> {
    let Some(id) = membership else {
        return Ok(None);
    };
    // A selected sighting has already proved its assignment and digest.
    if id != last.id {
        return Ok(selected_group);
    }
    let group = super::membership::historical_group_in_tx(tx, last, locator, true).await?;
    let digest = super::group_digest(last.id, &group)?;
    super::membership::already_assigned(tx, last.id, locator, &digest).await?;
    Ok(Some(group))
}

/// A previous indexed sighting came from a started session. One active
/// session per root means that source has ended, possibly by interruption.
fn prior_session(
    row: &sqlx::sqlite::SqliteRow,
    current: &ScanSession,
) -> Result<ScanSession, VoomError> {
    let prior = historical_session(row, current)?;
    if checked_u64(row, "superseded")? != 0 {
        return Err(VoomError::database(
            "invalid or superseded inventory observation source",
        ));
    }
    Ok(prior)
}

// A direct observation used for its sidecars may have been superseded
// by an inventory listing. It still needs a valid owner and ended walk.
fn historical_session(
    row: &sqlx::sqlite::SqliteRow,
    current: &ScanSession,
) -> Result<ScanSession, VoomError> {
    let prior = super::row_to_mutation_session(row)?;
    if prior.id.0 >= current.id.0
        || prior.storage_root_id != current.storage_root_id
        || prior.owner_node_id != current.owner_node_id
        || prior.root_epoch > current.root_epoch
        || !super::has_start_bindings(&prior)
        || prior.terminal_at.is_none()
    {
        return Err(VoomError::database(
            "invalid or superseded inventory observation source",
        ));
    }
    Ok(prior)
}

/// Check the referenced batch against both its actual positions and the
/// session's last accepted batch. Only the active ledger is audited in full.
fn validate_prior_batch(
    row: &sqlx::sqlite::SqliteRow,
    session: &ScanSession,
) -> Result<super::ScanBatchOutcome, VoomError> {
    validate_batch_positions(row, session, row)
}

fn validate_batch_positions(
    row: &sqlx::sqlite::SqliteRow,
    session: &ScanSession,
    positions: &sqlx::sqlite::SqliteRow,
) -> Result<super::ScanBatchOutcome, VoomError> {
    let sequence = checked_u64(row, "batch_sequence")?;
    let batch = super::validate_batch_link(row, session.id, sequence)?;
    let count = batch.accepted_observation_count;
    let ordinal = checked_u64(row, "ordinal")?;
    let first = checked_u64(positions, "first_ordinal")?;
    let last = checked_u64(positions, "last_ordinal")?;
    let actual = checked_u64(positions, "actual_count")?;
    let frontier = checked_u64(row, "frontier_sequence")?;
    let total = checked_u64(row, "frontier_total")?;
    if !super::is_lowercase_sha256(&string_column(row, "request_hash")?)
        || actual != count
        || first != 0
        || last != count - 1
        || ordinal >= count
        || frontier.checked_add(1) != Some(session.batch_count)
        || total != session.observation_count
        || sequence > frontier
    {
        return Err(VoomError::database(
            "prior inventory batch does not match its accepted positions",
        ));
    }
    // An orphan outside the declared batch can leave every counter intact.
    if matches!(session.scope, ScanScope::Verify(_))
        && (total != 1
            || count != 1
            || sequence != 0
            || ordinal != 0
            || checked_u64(row, "extra_selected_observation")? != 0)
    {
        return Err(VoomError::database(
            "selected inventory source must contain one observation",
        ));
    }
    // The predecessor counts before the source and between the source
    // and frontier must be possible without rereading unrelated batches.
    let prefix = batch.cumulative_observation_count - count;
    if !(sequence..=sequence * 1_000).contains(&prefix) {
        return Err(super::invalid_batch_link(session.id, sequence));
    }
    if sequence != frontier {
        let previous = checked_u64(row, "frontier_previous")?;
        let before = checked_u64(row, "before_frontier")?;
        let last_count = checked_u64(row, "frontier_count")?;
        if previous != frontier - 1
            || !(1..=1_000).contains(&last_count)
            || before.checked_add(last_count) != Some(total)
            || !valid_batch_gap(&batch, frontier, before)
        {
            return Err(super::invalid_batch_link(session.id, frontier));
        }
    }
    Ok(batch)
}

// Both sequences have been checked against their session's batch count.
// Each intervening batch must account for one to a thousand observations.
fn valid_batch_gap(earlier: &super::ScanBatchOutcome, sequence: u64, prefix: u64) -> bool {
    let between = sequence - earlier.sequence - 1;
    prefix
        .checked_sub(earlier.cumulative_observation_count)
        .is_some_and(|n| (between..=between * 1_000).contains(&n))
}

/// Only indexed sightings are considered. Historical full batches processed
/// at completion never produced an inventory entry.
fn supports_discovery(
    row: &sqlx::sqlite::SqliteRow,
    prior: &super::ScanObservation,
    scope: &ScanScope,
    require_selected_verification: bool,
    verified_at: Option<OffsetDateTime>,
) -> Result<bool, VoomError> {
    let processed = super::published_at_acceptance(row)?;
    let accepted_at = timestamp_column(row, "accepted_at")?;
    if !processed || !super::observation_matches_scope(scope, prior, processed) {
        return Err(VoomError::database(
            "indexed observation violates acceptance or session scope",
        ));
    }
    if *scope == ScanScope::Inventory {
        // An unchanged inventory may carry forward an older verification.
        return Ok(true);
    }
    if verified_at.is_some_and(|at| at != accepted_at)
        || (matches!(scope, ScanScope::Verify(_))
            && require_selected_verification
            && verified_at.is_none())
        || (verified_at.is_some() && prior.evidence.is_none())
    {
        return Err(VoomError::database(
            "inventory verification contradicts direct publication",
        ));
    }
    let Some(proof) = &prior.evidence else {
        return Ok(false);
    };
    // Discovery can precede a replacement. Even a processed full batch
    // can leave a protected location unpublished.
    let modified_at = validate_evidence_metadata(proof)?;
    Ok(modified_at == prior.modified_at && proof.size_bytes == prior.size_bytes)
}

fn validate_evidence_metadata(
    proof: &voom_core::ScanObservationEvidence,
) -> Result<OffsetDateTime, VoomError> {
    let modified_at = parse_iso8601(&proof.modified_at)?;
    i64_from_u64(proof.size_bytes, "published inventory size")?;
    Ok(modified_at)
}

fn held_location(
    row: &sqlx::sqlite::SqliteRow,
    verified_at: Option<OffsetDateTime>,
) -> Result<Option<FileLocationId>, VoomError> {
    let held = super::optional_file_location_id(row, "withheld_location_id")?;
    if held.is_some() && verified_at.is_some() {
        return Err(VoomError::database(
            "verified inventory location is withheld",
        ));
    }
    Ok(held)
}

/// Validate prior proof under the caller's write lock before replacing its
/// observation reference. Compare instants without rounding or losing offsets.
async fn unchanged_inventory_paths(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    sequence: u64,
) -> Result<Vec<ProviderRelativeLocator>, VoomError> {
    // Limit both payload reads and ordinal coverage to the sources this
    // batch references. Many paths can share one prior batch.
    let sql = proof_sql(
        "SELECT a.*, i.id AS entry_id, i.verified_at, i.missing, i.withheld_location_id,
                   o.ordinal AS incoming_ordinal, o.modified_at AS incoming_time,
                   o.size_bytes AS incoming_size, o.provider_object_identity AS incoming_identity,
                   EXISTS (SELECT 1 FROM scan_observations later
                       CROSS JOIN scan_sessions newer ON newer.id=later.scan_session_id
                       WHERE later.provider_relative_locator=i.provider_relative_locator
                         AND later.scan_session_id>i.last_session_id
                         AND later.scan_session_id<o.scan_session_id
                         AND newer.storage_root_id=i.storage_root_id) AS superseded
            FROM scan_observations o
            CROSS JOIN inventory_entries i ON i.storage_root_id=?
                AND i.provider_relative_locator=o.provider_relative_locator
            LEFT JOIN scan_observations a ON a.scan_session_id=i.last_session_id
                AND a.provider_relative_locator=i.provider_relative_locator
            WHERE o.scan_session_id=? AND o.batch_sequence=?
            ORDER BY o.ordinal",
    );
    let rows = sqlx::query(&sql)
        .bind(i64_from_u64(session.storage_root_id.0, "inventory root")?)
        .bind(i64_from_u64(session.id.0, "inventory session")?)
        .bind(i64_from_u64(sequence, "inventory sequence")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("read prior inventory evidence", e))?;
    let mut paths = Vec::new();
    for row in rows {
        checked_u64(&row, "entry_id")?;
        let source = prior_session(&row, session)?;
        validate_prior_batch(&row, &source)?;
        let prior = super::decode_observation_row(&row)?;
        let (missing, verified_at) = entry_state(&row)?;
        held_location(&row, verified_at)?;
        let supported = supports_discovery(&row, &prior, &source.scope, !missing, verified_at)?;
        let modified_at = timestamp_column(&row, "incoming_time")?;
        let size = checked_u64(&row, "incoming_size")?;
        let identity = string_column(&row, "incoming_identity")?;
        super::validate_provider_object_identity(&identity)?;
        if supported
            && (source.scope == ScanScope::Inventory || verified_at.is_some())
            && !missing
            && source.root_epoch == session.root_epoch
            && prior.modified_at == modified_at
            && prior.size_bytes == size
            && prior.provider_object_identity == identity
        {
            paths.push(prior.provider_relative_locator);
        }
    }
    Ok(paths)
}

// Completion checks a set of sources in one statement. Inventory readers
// share batches across several statements in PublicationPage instead.
pub(super) fn proof_sql(projection: &str) -> String {
    proof_projection(projection, true)
}

pub(super) fn page_sql(projection: &str) -> String {
    proof_projection(projection, false)
}

fn proof_projection(projection: &str, aggregate: bool) -> String {
    let (counts, columns, join) = if aggregate {
        (
            ", positions AS MATERIALIZED (
            SELECT k.scan_session_id, k.batch_sequence, count(*) AS actual_count,
                   min(n.ordinal) AS first_ordinal, max(n.ordinal) AS last_ordinal
            FROM (SELECT DISTINCT scan_session_id, batch_sequence FROM prior) k
            CROSS JOIN scan_observations n ON n.scan_session_id=k.scan_session_id
                AND n.batch_sequence=k.batch_sequence
            GROUP BY k.scan_session_id, k.batch_sequence
         )",
            "pos.actual_count, pos.first_ordinal, pos.last_ordinal,",
            "LEFT JOIN positions pos ON pos.scan_session_id=p.scan_session_id
             AND pos.batch_sequence=p.batch_sequence",
        )
    } else {
        ("", "", "")
    };
    format!(
        "WITH prior AS MATERIALIZED ({projection}){counts}
         SELECT p.*, s.*, {columns}
                incarnation.node_id=s.owner_node_id AS owner_incarnation_valid,
                CASE WHEN s.scope='verify' THEN EXISTS (
                    SELECT 1 FROM scan_observations extra
                    WHERE extra.scan_session_id=s.id LIMIT 1 OFFSET 1
                ) ELSE 0 END AS extra_selected_observation,
                b.request_hash, b.observation_count AS batch_observation_count,
                b.cumulative_observation_count, b.previous_sequence, b.published_at_acceptance,
                b.accepted_at, prev.sequence AS predecessor_sequence,
                prev.cumulative_observation_count AS predecessor_cumulative_observation_count,
                frontier.sequence AS frontier_sequence,
                frontier.cumulative_observation_count AS frontier_total,
                frontier.previous_sequence AS frontier_previous,
                frontier.observation_count AS frontier_count,
                preceding.cumulative_observation_count AS before_frontier
         FROM prior p {join}
         LEFT JOIN scan_sessions s ON s.id=p.scan_session_id
         LEFT JOIN node_incarnations incarnation ON incarnation.incarnation_id=s.owner_incarnation_id
         LEFT JOIN scan_observation_batches b ON b.scan_session_id=p.scan_session_id
             AND b.sequence=p.batch_sequence
         LEFT JOIN scan_observation_batches prev ON prev.scan_session_id=b.scan_session_id
             AND prev.sequence=b.previous_sequence
         LEFT JOIN scan_observation_batches frontier ON frontier.scan_session_id=s.id
             AND frontier.sequence=(SELECT max(sequence) FROM scan_observation_batches
                                    WHERE scan_session_id=s.id)
         LEFT JOIN scan_observation_batches preceding ON preceding.scan_session_id=s.id
             AND preceding.sequence=frontier.previous_sequence
         ORDER BY p.incoming_ordinal, p.scan_session_id",
    )
}

// A predecessor depends on the grouped walk, not the primary. Resolve
// each distinct source once across pages, including deferred comparisons.
// Only the ID is shared. Each path still checks both sightings and groups.
#[derive(Serialize)]
struct CompletionSource {
    entry: InventoryEntryId,
    source: ScanSessionId,
    previous: Option<ScanSessionId>,
}

async fn completion_sources(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    first: Option<i64>,
    comparisons: &[Comparison],
    predecessors: &mut BTreeMap<ScanSessionId, Option<ScanSessionId>>,
) -> Result<Vec<CompletionSource>, VoomError> {
    let root = i64_from_u64(session.storage_root_id.0, "inventory root")?;
    let mut keys = Vec::new();
    if comparisons.is_empty() {
        // Page by entry ID, including an invalid first locator. Never let
        // a dangling observation hide an entry that finish_in_tx will touch.
        let rows = sqlx::query(
            "SELECT id, last_session_id FROM inventory_entries
             WHERE storage_root_id=? AND id>=? ORDER BY id LIMIT ?",
        )
        .bind(root)
        .bind(first)
        .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("inventory source page", e))?;
        for row in &rows {
            keys.push((
                InventoryEntryId(checked_u64(row, "id")?),
                ScanSessionId(checked_u64(row, "last_session_id")?),
            ));
        }
    } else {
        keys.extend(comparisons.iter().map(|c| (c.entry, c.source)));
    }
    let missing: BTreeSet<_> = keys
        .iter()
        .map(|&(_, source)| source)
        .filter(|source| !predecessors.contains_key(source))
        .collect();
    if !missing.is_empty() {
        let rows = sqlx::query(
            "SELECT k.value AS source_id,
                    CASE WHEN s.scoped_lease_id IS NOT NULL AND (s.id=?3 OR s.status='succeeded') THEN (
                        SELECT id FROM scan_sessions WHERE storage_root_id=?1 AND scope='inventory'
                        AND status='succeeded' AND id<k.value ORDER BY id DESC LIMIT 1
                    ) END AS previous_inventory
             FROM json_each(?2) k LEFT JOIN scan_sessions s ON s.id=k.value ORDER BY k.key",
        )
        .bind(root)
        .bind(super::serialize_json(&missing, "inventory sources")?)
        .bind(i64_from_u64(session.id.0, "inventory session")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("inventory predecessors", e))?;
        if rows.len() != missing.len() {
            return Err(VoomError::database("missing inventory predecessor lookup"));
        }
        for (row, source) in rows.iter().zip(missing) {
            let previous = super::optional_scan_session_id(row, "previous_inventory")?;
            if ScanSessionId(checked_u64(row, "source_id")?) != source
                || previous.is_some_and(|id| id >= source)
            {
                return Err(VoomError::database("invalid inventory predecessor lookup"));
            }
            predecessors.insert(source, previous);
        }
    }
    keys.into_iter()
        .map(|(entry, source)| {
            let previous = *predecessors
                .get(&source)
                .ok_or_else(|| VoomError::database("missing inventory predecessor lookup"))?;
            Ok(CompletionSource {
                entry,
                source,
                previous,
            })
        })
        .collect()
}

const COMPLETION_SOURCES: &str = "
    WITH sources AS MATERIALIZED (
        SELECT json_extract(value,'$.entry') AS id, json_extract(value,'$.source') AS source_id,
               json_extract(value,'$.previous') AS previous_inventory
        FROM json_each(?3)
    )
    SELECT a.*, i.id AS incoming_ordinal, i.withheld_location_id,
           i.provider_relative_locator AS entry_locator, i.missing, i.verified_at,
           EXISTS (SELECT 1 FROM inventory_groups WHERE session_id=x.source_id) AS has_groups,
           g.session_id AS group_id, g.sidecars_json AS group_members,
           old.session_id AS previous_group, old.sidecars_json AS previous_members,
           CASE WHEN s.scoped_lease_id IS NOT NULL AND (s.id=?2 OR s.status='succeeded')
                THEN s.id END AS grouped_source,
           hr.id AS held_root,
           h.provider_relative_locator AS held_locator, h.epoch AS held_epoch,
           h.retired_at AS held_retired, hv.size_bytes AS held_size,
           h.retired_by_scan_session_id AS held_retirement,
           EXISTS (SELECT 1 FROM scan_observations seen
                   WHERE seen.scan_session_id=h.retired_by_scan_session_id
                     AND seen.provider_relative_locator=h.provider_relative_locator) AS held_seen,
           live.id AS live_id, live.epoch AS live_epoch,
           live.legacy_kind IS NULL AND live.legacy_locator IS NULL
               AND live.retired_by_scan_session_id IS NULL AS live_complete,
           v.size_bytes AS live_size, v.content_hash AS live_hash,
           EXISTS (SELECT 1 FROM scan_observations later
               CROSS JOIN scan_sessions root ON root.id=later.scan_session_id
               WHERE later.provider_relative_locator=i.provider_relative_locator
                 AND later.scan_session_id>i.last_session_id
                 AND later.scan_session_id<=?2 AND root.storage_root_id=?1) AS superseded,
           CASE WHEN s.scope IN ('inventory','full') THEN (
               SELECT o.scan_session_id FROM scan_observations o
               CROSS JOIN scan_sessions old ON old.id=o.scan_session_id
               WHERE o.provider_relative_locator=i.provider_relative_locator
                 AND o.scan_session_id<x.source_id AND old.storage_root_id=?1
               ORDER BY o.scan_session_id DESC LIMIT 1
           ) END AS previous_id
    FROM sources x CROSS JOIN inventory_entries i ON i.id=x.id
    LEFT JOIN scan_sessions s ON s.id=x.source_id
    LEFT JOIN scan_observations a ON a.scan_session_id=x.source_id
        AND a.provider_relative_locator=i.provider_relative_locator
    LEFT JOIN inventory_groups g ON g.session_id=x.source_id
        AND g.primary_locator=i.provider_relative_locator
    LEFT JOIN inventory_groups old ON old.session_id=x.previous_inventory
        AND old.primary_locator=i.provider_relative_locator
    LEFT JOIN file_locations h ON h.id=i.withheld_location_id
        AND h.address_state='rooted' AND h.provider_relative_locator IS NOT NULL
        AND h.legacy_kind IS NULL AND h.legacy_locator IS NULL
    LEFT JOIN library_roots hr ON hr.id=h.storage_root_id
    LEFT JOIN file_versions hv ON hv.id=h.file_version_id
    LEFT JOIN file_locations live ON live.storage_root_id=i.storage_root_id
        AND live.provider_relative_locator=i.provider_relative_locator
        AND live.address_state='rooted' AND live.retired_at IS NULL
    LEFT JOIN file_versions v ON v.id=live.file_version_id";

#[derive(Clone, Copy)]
enum Origin {
    Verified,
    Full,
    Listing(u64),
}

#[derive(Clone)]
struct Comparison {
    entry: InventoryEntryId,
    source: ScanSessionId,
    newer: ScanSessionId,
    epoch: u64,
    listing: super::ScanObservation,
    origin: Origin,
    cleared: bool,
}

impl Comparison {
    fn first(&self, holds: &mut Holds) -> Result<(), VoomError> {
        match self.origin {
            Origin::Verified => {
                return Err(VoomError::database("unsupported initial verification"));
            }
            Origin::Full => holds.empty = true,
            Origin::Listing(sequence) => {
                if holds
                    .delivery
                    .as_ref()
                    .is_none_or(|d| d.size != self.listing.size_bytes)
                {
                    holds.first = Some((
                        (self.newer, Visit::Lookup(sequence)),
                        self.listing.size_bytes,
                    ));
                }
            }
        }
        Ok(())
    }

    fn matches(
        &self,
        entry: InventoryEntryId,
        source: &ScanSession,
        observed: &super::ScanObservation,
    ) -> Result<bool, VoomError> {
        if self.entry != entry
            || self.source != source.id
            || self.newer <= source.id
            || self.epoch < source.root_epoch
        {
            return Err(VoomError::database("invalid inventory comparison"));
        }
        Ok(self.epoch == source.root_epoch
            && self.listing.size_bytes == observed.size_bytes
            && self.listing.modified_at == observed.modified_at
            && self.listing.provider_object_identity == observed.provider_object_identity)
    }
}

// Scope was added with the index. A surviving entry on this root can
// prove an earlier batch, even in a walk that was later interrupted.
// For retained verification, follow the locator index back to the last
// direct observation. Validation below checks every such chain before
// completion can use the result. Return one bound for the entire root.
async fn indexed_from(
    tx: &mut StoreTx<'_>,
    root: StorageRootId,
) -> Result<(ScanSessionId, u64), VoomError> {
    let row = sqlx::query(
        "WITH scoped AS (
             SELECT min(id) AS id FROM scan_sessions
             WHERE storage_root_id=?1 AND scope IN ('inventory','verify')
         )
         SELECT id AS scan_session_id, 0 AS batch_sequence FROM scoped
         UNION ALL
         SELECT o.scan_session_id, o.batch_sequence
         FROM inventory_entries i CROSS JOIN scan_observations o
           ON o.provider_relative_locator=i.provider_relative_locator
          AND o.scan_session_id=CASE WHEN i.verified_at IS NULL THEN i.last_session_id ELSE (
              SELECT a.scan_session_id FROM scan_observations a
              CROSS JOIN scan_sessions s ON s.id=a.scan_session_id
              WHERE a.provider_relative_locator=i.provider_relative_locator
                AND a.scan_session_id<=i.last_session_id
                AND s.storage_root_id=i.storage_root_id AND s.scope IN ('full','verify')
              ORDER BY a.scan_session_id DESC LIMIT 1
          ) END
         WHERE i.storage_root_id=?1
         ORDER BY scan_session_id, batch_sequence LIMIT 1",
    )
    .bind(i64_from_u64(root.0, "inventory root")?)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("read inventory index boundary", e))?;
    Ok((
        ScanSessionId(checked_u64(&row, "scan_session_id")?),
        checked_u64(&row, "batch_sequence")?,
    ))
}

#[derive(Clone, Copy, Serialize)]
struct DirectRange {
    entry: InventoryEntryId,
    first: Option<ScanSessionId>,
    before: ScanSessionId,
}

// Retain one interval per entry within the caller's snapshot. A full
// observation without proof is still a hit, distinct from no direct scan.
#[derive(Default)]
struct DirectHistory(BTreeMap<InventoryEntryId, (DirectRange, Option<ScanSessionId>)>);

pub(super) const DIRECT_SOURCES: &str = "
    SELECT i.id AS entry_id, (
        SELECT d.scan_session_id FROM scan_observations d
        CROSS JOIN scan_sessions direct ON direct.id=d.scan_session_id
        WHERE d.provider_relative_locator=i.provider_relative_locator
          AND d.scan_session_id<json_extract(k.value,'$.before')
          AND direct.storage_root_id=i.storage_root_id
          AND direct.scope IN ('full','verify')
          AND d.scan_session_id>=coalesce(json_extract(k.value,'$.first'),-9223372036854775808)
        ORDER BY d.scan_session_id DESC LIMIT 1
    ) AS direct_id
    FROM json_each(?) k CROSS JOIN inventory_entries i ON i.id=json_extract(k.value,'$.entry')
    ORDER BY k.key";

impl DirectHistory {
    async fn sources(
        &mut self,
        tx: &mut StoreTx<'_>,
        rows: &[sqlx::sqlite::SqliteRow],
    ) -> Result<Vec<(InventoryEntryId, ScanSessionId)>, VoomError> {
        let mut keys = Vec::new();
        let mut seeks = Vec::new();
        for row in rows {
            let Some(before) = super::optional_scan_session_id(row, "grouped_source")? else {
                continue;
            };
            let entry = InventoryEntryId(checked_u64(row, "incoming_ordinal")?);
            let first = super::optional_scan_session_id(row, "previous_group")?;
            // A deferred comparison can repeat the same request. A lower
            // upper bound can hide a hit and expose an older one, but
            // raising only the lower bound can at most exclude the hit.
            if let Some(&(prior, hit)) = self.0.get(&entry)
                && prior.first <= first
                && before <= prior.before
                && hit.is_none_or(|id| id < before)
            {
                if let Some(id) = hit
                    && Some(id) >= first
                {
                    keys.push((entry, id));
                }
            } else {
                seeks.push(DirectRange {
                    entry,
                    first,
                    before,
                });
            }
        }
        if seeks.is_empty() {
            return Ok(keys);
        }
        let found = sqlx::query(DIRECT_SOURCES)
            .bind(super::serialize_json(
                &seeks,
                "direct observation intervals",
            )?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("direct observation intervals", e))?;
        if found.len() != seeks.len() {
            return Err(VoomError::database("missing direct observation interval"));
        }
        for (row, range) in found.iter().zip(seeks) {
            let entry = InventoryEntryId(checked_u64(row, "entry_id")?);
            let hit = super::optional_scan_session_id(row, "direct_id")?;
            if entry != range.entry
                || hit.is_some_and(|id| id >= range.before || Some(id) < range.first)
            {
                return Err(VoomError::database("invalid direct observation interval"));
            }
            self.0.insert(entry, (range, hit));
            if let Some(id) = hit {
                keys.push((entry, id));
            }
        }
        Ok(keys)
    }
}

async fn direct_evidence(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    keys: &[(InventoryEntryId, ScanSessionId)],
    batches: &mut CheckedBatches,
) -> Result<BTreeMap<InventoryEntryId, voom_core::ScanObservationEvidence>, VoomError> {
    let mut evidence = BTreeMap::new();
    if keys.is_empty() {
        return Ok(evidence);
    }
    // Load the selected rows as a page. A NULL proof is valid on a full
    // scan, but cannot stand in for a verification of the selected path.
    let sql = proof_sql(&format!(
        "SELECT d.*, i.id AS incoming_ordinal, {PROOF_SHAPE},
                EXISTS (SELECT 1 FROM inventory_groups WHERE session_id=d.scan_session_id) AS has_groups
         FROM json_each(?) k
         CROSS JOIN inventory_entries i ON i.id=json_extract(k.value,'$[0]')
         CROSS JOIN scan_observations d ON d.scan_session_id=json_extract(k.value,'$[1]')
            AND d.provider_relative_locator=i.provider_relative_locator",
    ));
    let direct = sqlx::query(&sql)
        .bind(super::serialize_json(&keys, "inventory direct sources")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("inventory direct sources", e))?;
    if direct.len() != keys.len() {
        return Err(VoomError::database("missing inventory direct observation"));
    }
    for row in direct {
        let source = historical_session(&row, session)?;
        batches.include(&row, &source)?;
        timestamp_column(&row, "accepted_at")?;
        // Evidence decoding can include invalid provider values in its errors.
        let observed = super::decode_observation_row(&row).map_err(|_| {
            VoomError::database(format!(
                "invalid direct observation in session {}",
                source.id
            ))
        })?;
        if !super::observation_matches_scope(
            &source.scope,
            &observed,
            super::published_at_acceptance(&row)?,
        ) {
            return Err(VoomError::database("invalid inventory direct observation"));
        }
        if let Some(proof) = observed.evidence {
            validate_proof_shape(&row)?;
            validate_evidence_metadata(&proof).map_err(|_| {
                VoomError::database(format!(
                    "invalid direct proof metadata in session {}",
                    source.id
                ))
            })?;
            evidence.insert(
                InventoryEntryId(checked_u64(&row, "incoming_ordinal")?),
                proof,
            );
        }
    }
    Ok(evidence)
}

pub(super) async fn validate_completion(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
) -> Result<super::membership::Revision, VoomError> {
    let mut history = History::load(tx, session).await?;
    let sql = proof_sql(COMPLETION_SOURCES);
    let mut direct_history = DirectHistory::default();
    let mut predecessors = BTreeMap::new();
    let mut first = Some(i64::MIN);
    let mut seen = 0;
    let mut comparisons: Vec<Comparison> = Vec::new();
    let mut resumed = Vec::new();
    loop {
        if first.is_none() && comparisons.is_empty() {
            if resumed.is_empty() {
                if seen != session.observation_count {
                    return Err(VoomError::database("incomplete inventory index"));
                }
                validate_watermarks(tx, session, &mut history.chronology).await?;
                if history.consistent(session.id)? {
                    break;
                }
                // Only an earlier transition could add an explanation.
                // Resume the whole next batch, including entries on other pages.
                let Some((position, pending)) = history.pending.pop_last() else {
                    return Err(VoomError::database("impossible inventory location hold"));
                };
                history.boundary = position;
                resumed = pending;
            }
            comparisons = resumed.split_off(resumed.len().saturating_sub(256));
            comparisons.sort_by_key(|c: &Comparison| c.entry);
        }
        let entries = comparisons.is_empty();
        let sources =
            completion_sources(tx, session, first, &comparisons, &mut predecessors).await?;
        if sources.is_empty() {
            first = None;
            continue;
        }
        let rows = sqlx::query(&sql)
            .bind(i64_from_u64(session.storage_root_id.0, "inventory root")?)
            .bind(i64_from_u64(session.id.0, "inventory session")?)
            .bind(super::serialize_json(&sources, "inventory comparisons")?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("check inventory entries", e))?;
        if rows.len() != sources.len() {
            return Err(VoomError::database("missing inventory comparison"));
        }
        history.include_walks(tx, session, &rows).await?;
        let keys = direct_history.sources(tx, &rows).await?;
        // Keep every start before a change or deferral can cut off traversal.
        let starts = &mut history.chronology.starts;
        for source in &sources {
            starts.insert(source.source);
            starts.extend(source.previous);
        }
        for row in &rows {
            starts.extend(super::optional_scan_session_id(row, "previous_id")?);
        }
        starts.extend(keys.iter().map(|&(_, id)| id));
        let mut direct = direct_evidence(tx, session, &keys, &mut history.batches).await?;
        let mut next = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let entry = InventoryEntryId(checked_u64(row, "incoming_ordinal")?);
            if entries {
                first = i64_from_u64(entry.0, "inventory cursor")?.checked_add(1);
                if ScanSessionId(checked_u64(row, "scan_session_id")?) == session.id {
                    seen += 1;
                    history.staged +=
                        u64::from(super::optional_scan_session_id(row, "group_id")?.is_some());
                }
            }
            if let Some(comparison) = validate_source(
                row,
                entry,
                session,
                comparisons.get(index),
                direct.remove(&entry),
                &mut history,
            )? {
                next.push(comparison);
            }
        }
        comparisons = next;
    }
    // Include earlier starts used to date holds, even when no entry
    // points to that inventory anymore.
    let first = history
        .chronology
        .local
        .keys()
        .next()
        .copied()
        .unwrap_or(session.id);
    // A superseded stage may be visible only in this ledger. Check
    // those additional starts without extending the ledger again.
    let starts = &mut history.chronology.starts;
    let checked = starts.len();
    super::membership::check_previous(tx, session, first, &mut history.batches, starts).await?;
    if starts.len() != checked {
        validate_watermarks(tx, session, &mut history.chronology).await?;
    }
    super::membership::prepare(tx, session, history.staged, history.changed).await
}

// A successful inventory cannot skip unread paths. A full walk can,
// unless a location at this address was actually retired by the walk.
struct History {
    staged: u64,
    changed: Vec<InventoryEntryId>,
    boundary: (ScanSessionId, u64),
    oldest: ScanSessionId,
    batches: CheckedBatches,
    full: BTreeSet<ScanSessionId>,
    inventories: BTreeSet<ScanSessionId>,
    retirements: BTreeSet<(InventoryEntryId, ScanSessionId)>,
    witnesses: BTreeMap<(InventoryEntryId, ScanSessionId), FileLocationId>,
    witness_sizes: BTreeMap<FileLocationId, u64>,
    immobile_live: BTreeSet<FileLocationId>,
    marks: BTreeMap<ScanSessionId, Option<FileLocationId>>,
    sidecars: BTreeSet<(ScanSessionId, InventoryEntryId)>,
    primaries: Primaries,
    chronology: Watermarks,
    holds: BTreeMap<InventoryEntryId, Holds>,
    pending: BTreeMap<BatchPosition, Vec<Comparison>>,
}

pub(super) fn validate_direct_scope(
    row: &sqlx::sqlite::SqliteRow,
    source: &ScanSession,
) -> Result<(), VoomError> {
    // A direct sighting may end inheritance before its ordinary
    // source is visited. Even a sibling group contradicts this scope.
    if source.scope != ScanScope::Inventory
        && (super::optional_u64_column(row, "scoped_lease_id")?.is_some()
            || checked_u64(row, "has_groups")? != 0)
    {
        return Err(VoomError::database("direct scan has inventory membership"));
    }
    Ok(())
}

// Ordinary sightings, direct evidence and interrupted groups may each
// supply just one endpoint of a gap, in either order and on separate pages.
#[derive(Default)]
pub(super) struct CheckedBatches(BTreeMap<BatchPosition, super::ScanBatchOutcome>);

impl CheckedBatches {
    pub(super) fn include(
        &mut self,
        row: &sqlx::sqlite::SqliteRow,
        source: &ScanSession,
    ) -> Result<(), VoomError> {
        validate_direct_scope(row, source)?;
        // Check every observation, even when its batch is already known.
        self.record(validate_prior_batch(row, source)?)
    }

    fn record(&mut self, batch: super::ScanBatchOutcome) -> Result<(), VoomError> {
        let key = (batch.scan_session_id, batch.sequence);
        if self.0.contains_key(&key) {
            return Ok(());
        }
        let before = self.0.range(..key).next_back();
        let after = self.0.range(key..).next();
        for (prior, later) in [
            before.map(|(_, b)| (b, &batch)),
            after.map(|(_, b)| (&batch, b)),
        ]
        .into_iter()
        .flatten()
        {
            if prior.scan_session_id == later.scan_session_id
                && !valid_batch_gap(
                    prior,
                    later.sequence,
                    later.cumulative_observation_count - later.accepted_observation_count,
                )
            {
                return Err(super::invalid_batch_link(
                    later.scan_session_id,
                    later.sequence,
                ));
            }
        }
        self.0.insert(key, batch);
        Ok(())
    }
}

impl History {
    async fn load(tx: &mut StoreTx<'_>, session: &ScanSession) -> Result<Self, VoomError> {
        let boundary = indexed_from(tx, session.storage_root_id).await?;
        let mut chronology = Watermarks::default();
        chronology.starts.insert(session.id);
        Ok(Self {
            boundary,
            oldest: session.id,
            staged: 0,
            changed: Vec::new(),
            batches: CheckedBatches::default(),
            full: BTreeSet::new(),
            inventories: BTreeSet::new(),
            retirements: BTreeSet::new(),
            witnesses: BTreeMap::new(),
            witness_sizes: BTreeMap::new(),
            immobile_live: BTreeSet::new(),
            marks: BTreeMap::new(),
            sidecars: BTreeSet::new(),
            primaries: Primaries::load(tx, session, &mut chronology).await?,
            chronology,
            holds: BTreeMap::new(),
            pending: BTreeMap::new(),
        })
    }

    // Fetch once for the root, not once per locator. Include every walk
    // between sightings: even the second unread walk constrains epochs.
    async fn include_walks(
        &mut self,
        tx: &mut StoreTx<'_>,
        current: &ScanSession,
        rows: &[sqlx::sqlite::SqliteRow],
    ) -> Result<(), VoomError> {
        // Extend the checked interval only when this page reaches farther back.
        // A previous lower endpoint can now be inside another entry's gap.
        let mut oldest = self.oldest;
        for row in rows {
            let source = ScanSessionId(checked_u64(row, "scan_session_id")?);
            oldest = oldest.min(source.max(self.boundary.0));
        }
        self.extend(tx, current, oldest).await
    }

    async fn extend(
        &mut self,
        tx: &mut StoreTx<'_>,
        current: &ScanSession,
        oldest: ScanSessionId,
    ) -> Result<(), VoomError> {
        let mut after = oldest;
        while after < self.oldest {
            let rows = sqlx::query(
                "SELECT s.*, c.node_id=s.owner_node_id AS owner_incarnation_valid,
                        i.id AS witnessed_entry, v.size_bytes AS witness_size
                 FROM scan_sessions s NOT INDEXED
                 LEFT JOIN node_incarnations c ON c.incarnation_id=s.owner_incarnation_id
                 LEFT JOIN file_locations w ON w.id=s.location_high_watermark_id
                     AND w.retired_at IS NOT NULL AND w.epoch=1
                 LEFT JOIN file_versions v ON v.id=w.file_version_id
                 LEFT JOIN inventory_entries i ON i.storage_root_id=s.storage_root_id
                     AND i.provider_relative_locator=w.provider_relative_locator
                 WHERE s.id>? AND s.id<=? AND s.storage_root_id=?
                   AND (s.started_at IS NOT NULL OR s.status='succeeded')
                 ORDER BY s.id LIMIT ?",
            )
            .bind(i64_from_u64(after.0, "inventory walk cursor")?)
            .bind(i64_from_u64(self.oldest.0, "oldest inventory sighting")?)
            .bind(i64_from_u64(current.storage_root_id.0, "inventory root")?)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("read inventory walks", e))?;
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                let walk = super::row_to_mutation_session(row)?;
                if walk.owner_node_id != current.owner_node_id {
                    return Err(VoomError::database("invalid inventory walk owner"));
                }
                after = walk.id;
                self.chronology.starts.insert(walk.id);
                let mark = walk.location_high_watermark_id;
                self.marks.insert(walk.id, mark);
                // A later start can witness the old occupant even when
                // its eventual retirement does not identify a scan.
                if let Some(entry) = super::optional_u64_column(row, "witnessed_entry")?
                    && let Some(id) = mark
                {
                    self.witnesses
                        .insert((InventoryEntryId(entry), walk.id), id);
                    self.witness_sizes
                        .insert(id, required_version_size(row, "witness_size")?);
                }
                // A failed walk still witnessed a start. Only successful
                // inventory and full completions could omit a location.
                if walk.status != super::ScanSessionStatus::Succeeded
                    || matches!(walk.scope, ScanScope::Verify(_))
                {
                    continue;
                }
                if walk.scope == ScanScope::Inventory {
                    self.inventories.insert(walk.id);
                } else {
                    self.full.insert(walk.id);
                }
            }
        }
        if oldest < self.oldest {
            let walks = self
                .full
                .range((
                    std::ops::Bound::Excluded(oldest),
                    std::ops::Bound::Included(self.oldest),
                ))
                .copied();
            Self::read_sidecars(tx, current.storage_root_id, walks, &mut self.sidecars).await?;
            self.include_retirements(tx, current.storage_root_id, oldest)
                .await?;
            self.oldest = oldest;
        }
        Ok(())
    }

    // Page by observation. A single payload can protect many paths,
    // but should cross the SQLite boundary and be decoded only once.
    async fn read_sidecars(
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        scans: impl IntoIterator<Item = ScanSessionId>,
        sidecars: &mut BTreeSet<(ScanSessionId, InventoryEntryId)>,
    ) -> Result<(), VoomError> {
        for scan in scans {
            let mut cursor = (i64::MIN, i64::MIN);
            loop {
                let rows = sqlx::query(
                    "WITH matches AS MATERIALIZED (
                        SELECT o.batch_sequence, o.ordinal,
                               json_group_array(json_array(i.id,i.provider_relative_locator)) AS entries
                        FROM scan_observations o
                        CROSS JOIN json_each(o.evidence_json,'$.sidecars') member
                        CROSS JOIN inventory_entries i ON i.storage_root_id=?2
                          AND i.provider_relative_locator=json_extract(member.value,'$.provider_relative_locator')
                        WHERE o.scan_session_id=?1 AND (o.batch_sequence,o.ordinal)>(?3,?4)
                        GROUP BY o.batch_sequence,o.ordinal
                        ORDER BY o.batch_sequence,o.ordinal LIMIT ?5
                     )
                     SELECT m.*,o.evidence_json,
                            EXISTS (SELECT 1 FROM json_each(o.evidence_json,'$.sidecars') s
                                    WHERE s.type <> 'object' OR
                                          json_type(s.value,'$.provider_relative_locator') IS NOT 'text')
                            AS invalid_members
                     FROM matches m CROSS JOIN scan_observations o
                       ON o.scan_session_id=?1 AND o.batch_sequence=m.batch_sequence AND o.ordinal=m.ordinal
                     ORDER BY m.batch_sequence,m.ordinal",
                )
                .bind(i64_from_u64(scan.0, "inventory sidecar walk")?)
                .bind(i64_from_u64(root.0, "inventory sidecar root")?)
                .bind(cursor.0)
                .bind(cursor.1)
                .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
                .fetch_all(tx.raw_conn()).await
                .map_err(|e| VoomError::database_context("read inventory sidecars", e))?;
                #[cfg(test)]
                super::tests::count_sidecar_page(rows.len());
                for row in &rows {
                    cursor = (
                        i64_from_u64(checked_u64(row, "batch_sequence")?, "sidecar batch")?,
                        i64_from_u64(checked_u64(row, "ordinal")?, "sidecar ordinal")?,
                    );
                    // Serde also accepts positional structs. SQLite needs a named
                    // locator on every sibling for its retirement exclusion.
                    if checked_u64(row, "invalid_members")? != 0 {
                        return Err(VoomError::database("invalid inventory sidecar object"));
                    }
                    let evidence = voom_core::ScanObservationEvidence::parse_database(
                        &string_column(row, "evidence_json")?,
                    )
                    .map_err(|e| {
                        VoomError::database_context("scan_observations.evidence_json", e)
                    })?;
                    validate_evidence_metadata(&evidence)?;
                    validate_sidecar_metadata(&evidence)?;
                    let entries: Vec<(InventoryEntryId, String)> =
                        serde_json::from_str(&string_column(row, "entries")?).map_err(|e| {
                            VoomError::database_context("inventory sidecar entries", e)
                        })?;
                    for (entry, path) in entries {
                        if !evidence
                            .sidecars
                            .iter()
                            .any(|s| s.provider_relative_locator == path)
                        {
                            return Err(VoomError::database("invalid inventory sidecar evidence"));
                        }
                        sidecars.insert((scan, entry));
                    }
                }
                if i64::try_from(rows.len()).is_ok_and(|n| n < super::COMPLETION_LEDGER_PAGE_SIZE) {
                    break;
                }
            }
        }
        Ok(())
    }

    // Read each interval once. Rejoining all its retirements to every
    // entry page makes an empty inventory after a large omission quadratic.
    async fn include_retirements(
        &mut self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        oldest: ScanSessionId,
    ) -> Result<(), VoomError> {
        let mut scan = oldest;
        let mut location = i64::MAX;
        loop {
            let rows = sqlx::query(
                "SELECT l.id, l.retired_by_scan_session_id AS retirement, l.retired_at, l.epoch,
                        l.address_state, i.id AS entry_id, v.size_bytes AS witness_size,
                        EXISTS (SELECT 1 FROM scan_observations o
                                WHERE o.scan_session_id=l.retired_by_scan_session_id
                                  AND o.provider_relative_locator=l.provider_relative_locator)
                            AS seen
                 FROM (
                     -- A tuple lower bound seeks only to the start of the scan.
                     -- Split off its tail so SQLite also seeks to the location ID.
                     SELECT * FROM file_locations INDEXED BY file_locations_by_retired_scan_session
                     WHERE retired_by_scan_session_id=?1 AND id>?2 AND storage_root_id=?4
                     UNION ALL
                     SELECT * FROM file_locations INDEXED BY file_locations_by_retired_scan_session
                     WHERE retired_by_scan_session_id>?1 AND retired_by_scan_session_id<=?3
                        AND storage_root_id=?4
                 ) l
                 CROSS JOIN inventory_entries i ON i.storage_root_id=l.storage_root_id
                    AND i.provider_relative_locator=l.provider_relative_locator
                 LEFT JOIN file_versions v ON v.id=l.file_version_id
                 ORDER BY l.retired_by_scan_session_id,l.id LIMIT ?5",
            )
            .bind(i64_from_u64(scan.0, "retirement session")?)
            .bind(location)
            .bind(i64_from_u64(self.oldest.0, "inventory history end")?)
            .bind(i64_from_u64(root.0, "inventory root")?)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("read inventory retirements", e))?;
            if rows.is_empty() {
                return Ok(());
            }
            for row in &rows {
                scan = ScanSessionId(checked_u64(row, "retirement")?);
                location = i64_from_u64(checked_u64(row, "id")?, "retired location")?;
                if checked_u64(row, "epoch")? == 0
                    || string_column(row, "address_state")? != "rooted"
                {
                    return Err(VoomError::database("invalid inventory retirement"));
                }
                self.chronology.attribute(
                    scan,
                    root,
                    optional_timestamp_column(row, "retired_at")?,
                    checked_u64(row, "seen")?,
                )?;
                let entry = InventoryEntryId(checked_u64(row, "entry_id")?);
                if self.sidecars.contains(&(scan, entry)) {
                    return Err(VoomError::database(
                        "inventory walk retired a named sidecar",
                    ));
                }
                let key = (entry, scan);
                self.retirements.insert(key);
                if checked_u64(row, "epoch")? == 1 {
                    let id = FileLocationId(checked_u64(row, "id")?);
                    self.witnesses.insert(key, id);
                    self.witness_sizes
                        .insert(id, required_version_size(row, "witness_size")?);
                }
            }
        }
    }

    fn occupants(
        &self,
        entry: InventoryEntryId,
        scan: ScanSessionId,
        live: Option<FileLocationId>,
    ) -> impl Iterator<Item = FileLocationId> {
        use std::ops::Bound::{Excluded, Unbounded};
        // A retired occupant witnessed inside the interval matters even
        // if a replacement is live by the time we read the entry.
        self.witnesses
            .range((Excluded((entry, scan)), Unbounded))
            .next()
            .and_then(|(&(owner, _), d)| (entry == owner).then_some(*d))
            .into_iter()
            .chain(live)
    }

    fn survives(&self, entry: InventoryEntryId, scan: ScanSessionId, id: FileLocationId) -> bool {
        Some(id) > self.marks[&scan]
            || self.sidecars.contains(&(scan, entry))
            || self.primaries.protects(scan, entry, id)
    }

    fn gap(
        &self,
        row: &sqlx::sqlite::SqliteRow,
        entry: InventoryEntryId,
        sightings: (ScanSessionId, ScanSessionId),
        active: bool,
        lookup: Omission,
        held: Option<FileLocationId>,
    ) -> Result<(Gap, Vec<ScanSessionId>), VoomError> {
        use std::ops::Bound::{Excluded, Included};
        let (source, newer) = sightings;
        if source == newer {
            return Ok((Gap::None, Vec::new()));
        }
        if source > newer {
            return Err(VoomError::database("reversed inventory sighting interval"));
        }
        let gap = (Excluded(source), Excluded(newer));
        let at_address = (Excluded((entry, source)), Excluded((entry, newer)));
        let inventory = self.inventories.range(gap).next().copied();
        let retirement = self.retirements.range(at_address).next().map(|&(_, id)| id);
        let deadline = inventory.into_iter().chain(retirement).min();
        let live = if let Some(id) = super::optional_file_location_id(row, "live_id")?
            && checked_u64(row, "live_epoch")? == 0
        {
            Some(id)
        } else {
            None
        };

        // Only definite absence contradicts a latest active entry.
        // A possible omission matters when comparing two sightings.
        if active && deadline.is_none() {
            return Ok((Gap::None, Vec::new()));
        }

        // A readable omission would retire a surviving pre-start
        // occupant unless it was protected. An unread path cannot
        // explain reappearance at the next matching inventory.
        // The deadline lies in the open gap. The retiring walk itself
        // can explain an empty hold, but no later walk can be first.
        let window = (Excluded(source), deadline.map_or(Excluded(newer), Included));
        let mut full = self.full.range(window).copied().filter(|&scan| {
            #[cfg(test)]
            super::tests::count_omission_candidate();
            self.occupants(entry, scan, live)
                .all(|d| self.survives(entry, scan, d))
        });
        let first_full = full.next();
        let first = first_full.into_iter().chain(inventory).min();
        if let Some(last) = deadline
            && first.is_none_or(|id| last < id)
        {
            return Err(VoomError::database("reversed inventory omission window"));
        }

        let mut offers = Vec::new();
        if lookup != Omission::None {
            let end = if held.is_some()
                && checked_u64(row, "held_root")? == checked_u64(row, "storage_root_id")?
            {
                super::optional_scan_session_id(row, "held_retirement")?
            } else {
                None
            };
            let candidates = first_full
                .into_iter()
                .chain(full)
                .chain(inventory.filter(|&id| Some(id) == deadline));
            for scan in candidates {
                if end.is_some_and(|last| scan >= last) {
                    break;
                }
                if self.can_acquire(entry, scan, live, held) {
                    offers.push(scan);
                    // A higher allocation can still exclude an early empty lookup.
                }
            }
            if lookup == Omission::Required && offers.is_empty() {
                return Err(VoomError::database(
                    "inventory absence has no eligible lookup",
                ));
            }
        }
        let gap = if deadline.is_some() {
            Gap::Definite
        } else if first_full.is_some() {
            Gap::Possible
        } else {
            Gap::None
        };
        Ok((gap, offers))
    }

    fn can_acquire(
        &self,
        entry: InventoryEntryId,
        scan: ScanSessionId,
        live: Option<FileLocationId>,
        held: Option<FileLocationId>,
    ) -> bool {
        // Retirement and lookup share one writer. No replacement can
        // arrive between them. A moved hold must itself have survived.
        if self.retirements.contains(&(entry, scan)) {
            return held.is_none();
        }
        if let Some(d) = held
            && self.full.contains(&scan)
            && !self.survives(entry, scan, d)
        {
            return false;
        }
        let allocated = self.marks[&scan].max(held);
        self.occupants(entry, scan, live)
            .all(|d| Some(d) == held || Some(d) > allocated)
    }
}

// A rooted location may have been a primary even if its role has since
// changed. Index ranges of possible completions by ordinal on this root.
#[derive(Default)]
struct Primaries {
    scans: BTreeMap<ScanSessionId, usize>,
    assets: BTreeMap<FileLocationId, FileAssetId>,
    nodes: Vec<WriterNode>,
    fresh: BTreeMap<FileLocationId, Vec<(usize, InventoryEntryId)>>,
    waiting: BTreeMap<(Site, usize), Waiting>,
    pinned: BTreeSet<FileLocationId>,
    sites: BTreeMap<FileLocationId, Site>,
    immobile: BTreeMap<(Site, FileLocationId), usize>,
    stationary: BTreeMap<(Site, Endpoint), FileLocationId>,
    eligible: BTreeMap<FileLocationId, Vec<HeldVisit>>,
    impossible: BTreeSet<InventoryEntryId>,
    addresses: BTreeMap<Site, Arc<Occupancy>>,
    lowest: Vec<Option<FileLocationId>>,
}

// Each checked locator has one identity even if no inventory
// entry names it. The first location represents an unlisted group.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Site {
    Listed(InventoryEntryId),
    Unlisted(FileLocationId),
}

#[derive(Clone, Copy)]
struct Choice {
    id: FileLocationId,
    asset: FileAssetId,
    site: Option<Site>,
    pinned: bool,
}

// An offer can use a different address at lookup if it can reach
// its own destination later. A rename must also beat a lower start.
#[derive(Clone, Copy)]
enum Arrival {
    Fixed,
    Occupant,
    Rename,
    By(Endpoint),
}

#[derive(Default)]
struct WriterNode {
    offers: Vec<Choice>,
    backups: Vec<Choice>,
    shared: BTreeMap<Site, Competition>,
}

impl WriterNode {
    fn unrelated(
        &self,
        q: PrimaryLookup,
        destination: Option<Site>,
        blocked: Option<FileLocationId>,
    ) -> bool {
        self.offers.iter().chain(&self.backups).any(|&v| {
            Some(v.id) != blocked
                && q.allows(v)
                && v.site != Some(Site::Listed(q.entry))
                && (destination.is_none() || v.site != destination)
        })
    }

    // After excluding one asset, three destinations survive two
    // address exclusions. Repeat only for the assets of those three:
    // excluding any other asset cannot invalidate the first answer.
    fn finish(&mut self) {
        let mut offers = std::mem::take(&mut self.offers);
        offers.sort_unstable_by_key(|v| v.id);
        let keep = |kept: &mut Vec<Choice>, skip, omit| {
            let mut sites = Vec::new();
            for &v in &offers {
                if Some(v.asset) != skip && Some(v.id) != omit && !sites.contains(&v.site) {
                    kept.push(v);
                    sites.push(v.site);
                    if sites.len() == 3 {
                        break;
                    }
                }
            }
        };
        // Repeat for each potentially pinned first answer. The
        // summary for a different omitted ID is already sufficient.
        let select = |out: &mut Vec<Choice>, omit| {
            keep(out, None, omit);
            for i in 0..out.len() {
                let asset = out[i].asset;
                keep(out, Some(asset), omit);
            }
        };
        select(&mut self.offers, None);
        for first in &self.offers {
            if first.pinned {
                let mut fallback = Vec::new();
                select(&mut fallback, Some(first.id));
                self.backups.extend(fallback);
            }
        }
        for competing in self.shared.values_mut() {
            competing.early.finish();
            competing.vacant.finish();
            competing.moving.finish();
            competing.late.finish();
        }
    }
}

#[derive(Default)]
struct Competition {
    occupant: Option<Choice>,
    early: Prefix<Endpoint>,
    vacant: Prefix<Endpoint>,
    moving: Prefix<Endpoint>,
    late: Prefix<std::cmp::Reverse<Endpoint>>,
    rename: Vec<Choice>,
}

impl Competition {
    fn can_arrive_after(
        &self,
        index: &Primaries,
        q: PrimaryLookup,
        end: Endpoint,
        blocked: Option<FileLocationId>,
    ) -> bool {
        self.late
            .allows(|by| by.0 > end, |v| Some(v.id) != blocked && q.allows(v))
            || self
                .rename
                .iter()
                .any(|&v| q.allows(v) && index.can_wait(v.id, q.pos, end.0))
    }
}

// Keep the first two IDs for each of the first three assets.
// Removing the film's asset and one pinned ID still leaves the
// lowest eligible ID, if any, at each timing threshold.
struct Prefix<T>(Vec<(T, Vec<Choice>)>);

impl<T: Ord + Copy> Prefix<T> {
    fn push(&mut self, at: T, v: Choice) {
        self.0.push((at, vec![v]));
    }

    fn finish(&mut self) {
        self.0.sort_unstable_by_key(|item| item.0);
        let mut best = Vec::new();
        for (_, choices) in &mut self.0 {
            if !choices[0].pinned && !best.iter().any(|v: &Choice| v.pinned) {
                keep_two(&mut best, choices[0]);
                choices.clone_from(&best);
                continue;
            }
            best.push(choices[0]);
            best.sort_unstable_by_key(|v| v.id);
            let mut assets = BTreeMap::new();
            best.retain(|v| {
                if assets.len() == 3 && !assets.contains_key(&v.asset) {
                    return false;
                }
                let count = assets.entry(v.asset).or_insert(0);
                *count += 1;
                *count <= 2
            });
            choices.clone_from(&best);
        }
    }

    fn allows(&self, mut fits: impl FnMut(T) -> bool, accepts: impl Fn(Choice) -> bool) -> bool {
        let end = self.0.partition_point(|(at, _)| {
            #[cfg(test)]
            tests::count_node();
            fits(*at)
        });
        self.0[..end]
            .last()
            .is_some_and(|(_, choices)| choices.iter().copied().any(accepts))
    }
}

impl<T> Default for Prefix<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

fn keep_two(best: &mut Vec<Choice>, v: Choice) {
    best.push(v);
    best.sort_unstable_by_key(|v| v.id);
    let asset = best[0].asset;
    if let Some(other) = best.iter().copied().find(|v| v.asset != asset) {
        best[1] = other;
        best.truncate(2);
    } else {
        best.truncate(1);
    }
}

#[derive(Clone, Copy)]
struct PrimaryLookup {
    entry: InventoryEntryId,
    id: FileLocationId,
    asset: FileAssetId,
    pos: usize,
    replacement: Option<FileLocationId>,
}

impl PrimaryLookup {
    fn exclude(&mut self, id: FileLocationId) {
        self.replacement = Some(self.replacement.map_or(id, |next| next.min(id)));
    }

    fn allows(self, choice: Choice) -> bool {
        self.asset != choice.asset && self.replacement.is_none_or(|next| choice.id < next)
    }
}

#[derive(Default)]
struct Starts {
    paid_trips: BTreeMap<FileLocationId, Candidate>,
    bound: BTreeMap<(FileLocationId, InventoryEntryId), (usize, bool)>,
    ordered: Vec<Option<FileLocationId>>,
    high: Vec<Option<FileLocationId>>,
    held: BTreeMap<FileLocationId, usize>,
    lookups: BTreeMap<FileLocationId, Vec<usize>>,
    witnessed: BTreeMap<FileLocationId, Vec<usize>>,
    marks: BTreeSet<(Option<FileLocationId>, usize)>,
    lower: BTreeSet<usize>,
}

// The last required arrival may use the final move. Root witnesses
// then bind the location to its destination for that whole stay.
struct Candidate {
    id: FileLocationId,
    allocated: usize,
    excluded: usize,
    immobile: bool,
    affordable: bool,
    arrival_paid: bool,
    delayed: Option<VisitAddress>,
    conditional: Option<usize>,
    last: Option<Endpoint>,
    required: Option<Stay>,
    window: Option<(Endpoint, usize)>,
    visits: Vec<(std::ops::Range<usize>, VisitAddress)>,
}

// A start can yield its address before the same writer. A retirement
// or fresh lookup keeps the address through the writer itself.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Start,
    Writer,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Endpoint(usize, Phase);

impl Endpoint {
    fn release(self) -> usize {
        self.0 + usize::from(self.1 == Phase::Writer)
    }
}

#[derive(Clone, Copy)]
struct Stay {
    by: Endpoint,
    through: Endpoint,
}

impl Stay {
    // An ordinary arrival costs one move. A late round trip costs
    // two and cannot also pay to yield before the last witness.
    fn latest_with_two_moves(self, n: usize, can_keep: impl FnOnce(Endpoint) -> bool) -> Endpoint {
        if can_keep(self.through) {
            Endpoint(n, Phase::Start)
        } else {
            self.by
        }
    }
}

struct HeldVisit {
    range: std::ops::Range<usize>,
    address: HeldAddress,
    initial: Option<InitialStay>,
}

// Before the first exclusion the film can start here or pay
// for a later arrival. That move changes what it can do next.
struct InitialStay {
    allocated: usize,
    until: usize,
    delayed: Option<HeldAddress>,
}

enum HeldAddress {
    Later(Stay),
    Trip(Stay, Endpoint),
    TwoMoves(Stay),
    Free,
    Stay(Endpoint),
    Fixed(Option<InventoryEntryId>, Option<Endpoint>),
    Rename(Option<InventoryEntryId>, Option<Endpoint>, Arc<Occupancy>),
}

enum VisitAddress {
    Free,
    TwoMoves,
    Return(Stay, Option<Endpoint>),
    Retire(Endpoint, usize),
    Rename,
    Fixed,
    Final,
}

impl VisitAddress {
    fn blocked(
        &self,
        id: FileLocationId,
        occupied: &Occupants,
        visits: &VisitWindows,
        n: usize,
    ) -> bool {
        match self {
            // Skip only our own attributed retirement, if present.
            Self::Return(stay, _) => {
                occupied
                    .range(stay.by..)
                    .find(|(_, (_, owner))| *owner != id)
                    .is_some_and(|(_, &(by, _))| by <= stay.through)
                    || visits.deadline(stay.by, n + 1) <= stay.through.0
            }
            Self::Retire(last, after) => occupied
                .range(Endpoint(*after, Phase::Start)..)
                .next()
                .is_some_and(|(_, &(by, _))| by <= *last),
            _ => false,
        }
    }
}

impl Candidate {
    fn new(
        id: FileLocationId,
        allocated: usize,
        excluded: usize,
        moves: u64,
        retirement: Option<usize>,
    ) -> Self {
        Self {
            id,
            allocated,
            excluded,
            immobile: moves == 0,
            affordable: true,
            arrival_paid: false,
            delayed: None,
            conditional: None,
            last: None,
            window: None,
            required: retirement.map(|at| {
                let writer = Endpoint(at, Phase::Writer);
                Stay {
                    by: writer,
                    through: writer,
                }
            }),
            visits: Vec::new(),
        }
    }

    fn visit(
        &mut self,
        range: std::ops::Range<usize>,
        spare: u64,
        kind: impl Fn(u64) -> VisitAddress,
    ) {
        if !range.is_empty() {
            if range.end > self.allocated && range.start < self.excluded {
                self.delayed = spare.checked_sub(1).map(&kind);
            }
            self.visits.push((range, kind(spare)));
        }
    }

    fn held_visit(
        &self,
        kind: &VisitAddress,
        visit: &std::ops::Range<usize>,
        range: std::ops::Range<usize>,
        entry: Option<InventoryEntryId>,
        address: &Arc<Occupancy>,
        n: usize,
    ) -> HeldVisit {
        let held = |kind: &VisitAddress| self.held_address(kind, visit, entry, address, n);
        let delayed = self
            .delayed
            .as_ref()
            .filter(|paid| !paid.blocked(self.id, &address.occupied, &address.visits, n))
            .map(held);
        HeldVisit {
            address: held(kind),
            initial: self.initial_stay(range.start, delayed),
            range,
        }
    }

    fn held_address(
        &self,
        kind: &VisitAddress,
        visit: &std::ops::Range<usize>,
        entry: Option<InventoryEntryId>,
        address: &Arc<Occupancy>,
        n: usize,
    ) -> HeldAddress {
        match kind {
            VisitAddress::Return(stay, Some(until)) => HeldAddress::Trip(*stay, *until),
            VisitAddress::Final | VisitAddress::Fixed => HeldAddress::Fixed(entry, self.last),
            VisitAddress::Rename => HeldAddress::Rename(entry, self.last, Arc::clone(address)),
            // An undated retiree can wait past an excluding
            // start only by leaving and returning. If both
            // moves are reserved, it must stay at the lookup
            // through its last witness on this root.
            VisitAddress::TwoMoves
                if visit.end < n
                    && let Some((last, _)) = self.window
                    && visit.start <= last.0 =>
            {
                let by = Endpoint(visit.end, Phase::Start);
                if address
                    .release_before(self.id, last)
                    .is_some_and(|until| until >= by)
                {
                    HeldAddress::Stay(last)
                } else {
                    HeldAddress::TwoMoves(Stay { by, through: last })
                }
            }
            _ => HeldAddress::Later(self.arrival(kind, n)),
        }
    }

    fn arrival(&self, kind: &VisitAddress, n: usize) -> Stay {
        match kind {
            VisitAddress::Return(stay, _) => *stay,
            VisitAddress::Retire(through, after) => Stay {
                by: Endpoint(*after, Phase::Start),
                through: *through,
            },
            _ => Stay {
                by: Endpoint(n, Phase::Start),
                through: self.last.unwrap_or(Endpoint(0, Phase::Start)),
            },
        }
    }

    fn initial_stay(&self, start: usize, delayed: Option<HeldAddress>) -> Option<InitialStay> {
        (!self.arrival_paid && start < self.excluded).then_some(InitialStay {
            allocated: self.allocated,
            until: self.excluded,
            delayed,
        })
    }

    // A protection visit can require an extra trip. Charge it
    // before deciding whether the last arrival pins the address.
    fn offer_trip(
        &mut self,
        range: std::ops::Range<usize>,
        left: u64,
        returned: Stay,
        until: Option<Endpoint>,
        deadline: Option<usize>,
    ) {
        self.visit(range, left, |spare| match (spare, deadline) {
            (0, _) => VisitAddress::Return(returned, until),
            (1, Some(after)) => VisitAddress::Retire(returned.through, after),
            _ => VisitAddress::Free,
        });
    }

    fn final_stay(
        &mut self,
        range: std::ops::Range<usize>,
        Stay { mut by, through }: Stay,
        spare: u64,
        bound: Option<usize>,
    ) {
        self.last = Some(through);
        // Leaving and returning would require two moves. An inherited
        // hold alone cannot extend survival through the relisting.
        if spare == 1
            && let Some(at) = bound.filter(|at| range.contains(at))
            && Endpoint(at, Phase::Writer) <= through
        {
            self.offer(range.start..at, spare);
            let writer = Endpoint(at, Phase::Writer);
            self.required = Some(Stay {
                by: writer,
                through,
            });
            self.visits.push((at..range.end, VisitAddress::Final));
        } else if spare == 0 {
            if self.immobile {
                by = by.min(Endpoint(self.allocated, Phase::Start));
            }
            self.required = Some(Stay { by, through });
            self.visits.push((range, VisitAddress::Final));
        } else {
            self.offer(range, spare);
        }
    }

    fn offer(&mut self, range: std::ops::Range<usize>, spare: u64) {
        let end = self.conditional.map_or(range.end, |at| range.end.min(at));
        self.visit(range.start..end, spare, |moves| match moves {
            0 => VisitAddress::Fixed,
            1 => VisitAddress::Rename,
            2 => VisitAddress::TwoMoves,
            _ => VisitAddress::Free,
        });
        if end < range.end && !range.is_empty() {
            self.visits
                .push((range.start.max(end)..range.end, VisitAddress::Final));
        }
    }
}

impl Starts {
    async fn load(
        tx: &mut StoreTx<'_>,
        current: &ScanSession,
        scans: &mut BTreeMap<ScanSessionId, usize>,
        chronology: &mut Watermarks,
    ) -> Result<Self, VoomError> {
        let mut starts = Starts::default();
        let mut inventories = BTreeSet::new();
        let root = i64_from_u64(current.storage_root_id.0, "inventory primary root")?;
        let mut first = Some(i64::MIN);
        while let Some(cursor) = first.take() {
            let rows = sqlx::query(
                "SELECT id FROM scan_sessions NOT INDEXED
                 WHERE storage_root_id=? AND id>=? AND id<=? ORDER BY id LIMIT ?",
            )
            .bind(root)
            .bind(cursor)
            .bind(i64_from_u64(current.id.0, "inventory primary session")?)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("read inventory primary starts", e))?;
            let ids = rows
                .iter()
                .map(|row| checked_u64(row, "id").map(ScanSessionId))
                .collect::<Result<Vec<_>, _>>()?;
            // Validate before using a witness or skipping an unstarted
            // session, even before the earliest inventory listing.
            for (session, start) in chronology.read_page(tx, current, &ids).await? {
                first = i64_from_u64(session.id.0, "inventory start cursor")?.checked_add(1);
                chronology.local.insert(session.id, start);
                if session.started_at.is_none() {
                    continue;
                }
                if session.status == super::ScanSessionStatus::Succeeded
                    && session.scope == ScanScope::Inventory
                {
                    inventories.insert(session.id);
                }
                let pos = scans.len();
                scans.insert(session.id, pos);
                let mark = session.location_high_watermark_id;
                starts.ordered.push(mark);
                starts.high.push(mark);
                starts.marks.insert((mark, pos));
                if let Some(id) = mark {
                    starts.witnessed.entry(id).or_default().push(pos);
                }
            }
        }
        starts.active_holds(tx, root, scans, &inventories).await?;
        Ok(starts)
    }

    async fn active_holds(
        &mut self,
        tx: &mut StoreTx<'_>,
        root: i64,
        scans: &BTreeMap<ScanSessionId, usize>,
        inventories: &BTreeSet<ScanSessionId>,
    ) -> Result<(), VoomError> {
        // A missing entry may acquire its hold after the listing.
        // Active holds prove presence by the listing at the latest.
        // Only an unchanged inventory can inherit an active hold at
        // inventory acceptance (see unchanged_inventory_paths).
        // As in History::gap, a successful inventory or a retirement
        // in the open interval proves that the prior entry went missing.
        let rows = sqlx::query(
            "WITH retired AS MATERIALIZED (
                 SELECT i.id, max(l.retired_by_scan_session_id) AS last_walk
                 FROM file_locations l CROSS JOIN inventory_entries i
                    ON i.storage_root_id=l.storage_root_id
                       AND i.provider_relative_locator=l.provider_relative_locator
                 WHERE l.storage_root_id=?1 AND l.retired_by_scan_session_id<i.last_session_id
                    AND i.missing=0 AND i.withheld_location_id IS NOT NULL
                 GROUP BY i.id
             )
             SELECT i.id AS entry, i.withheld_location_id, i.last_session_id AS source, old.id AS prior,
                    s.scope='inventory' AS inventory, a.modified_at,
                    CASE WHEN old.scope='inventory' AND old.root_epoch=s.root_epoch
                              AND (r.last_walk IS NULL OR r.last_walk<=old.id)
                              AND p.size_bytes=a.size_bytes
                              AND p.provider_object_identity=a.provider_object_identity
                         THEN p.modified_at END AS prior_time
             FROM inventory_entries i
             CROSS JOIN scan_sessions s ON s.id=i.last_session_id
             CROSS JOIN scan_observations a ON a.scan_session_id=s.id
                AND a.provider_relative_locator=i.provider_relative_locator
             LEFT JOIN scan_observations p ON p.provider_relative_locator=i.provider_relative_locator
                AND p.scan_session_id=(
                    SELECT o.scan_session_id FROM scan_observations o
                    CROSS JOIN scan_sessions earlier ON earlier.id=o.scan_session_id
                    WHERE o.provider_relative_locator=i.provider_relative_locator
                      AND o.scan_session_id<i.last_session_id AND earlier.storage_root_id=?1
                    ORDER BY o.scan_session_id DESC LIMIT 1)
             LEFT JOIN scan_sessions old ON old.id=p.scan_session_id
             LEFT JOIN retired r ON r.id=i.id
             WHERE i.storage_root_id=?1 AND i.missing=0 AND i.withheld_location_id IS NOT NULL
             ORDER BY i.id",
        )
        .bind(root)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("read active inventory holds", e))?;
        for row in &rows {
            let id = FileLocationId(checked_u64(row, "withheld_location_id")?);
            let scan = ScanSessionId(checked_u64(row, "source")?);
            let &at = scans
                .get(&scan)
                .ok_or_else(|| VoomError::database("missing inventory hold source"))?;
            self.held
                .entry(id)
                .and_modify(|by| *by = (*by).min(at))
                .or_insert(at);
            let prior = super::optional_scan_session_id(row, "prior")?;
            let fresh = checked_u64(row, "inventory")? != 0
                && (inventories.range(..scan).next_back().copied() > prior
                    || optional_timestamp_column(row, "prior_time")?
                        != Some(timestamp_column(row, "modified_at")?));
            self.bound.insert(
                (id, InventoryEntryId(checked_u64(row, "entry")?)),
                (at, fresh),
            );
            if fresh {
                self.lookups.entry(id).or_default().push(at);
            }
            if let Some(high) = self.high.get_mut(at + 1) {
                *high = (*high).max(Some(id));
            }
        }
        let mut highest = None;
        for high in &mut self.high {
            highest = highest.max(*high);
            *high = highest;
        }
        Ok(())
    }

    fn return_stay(&self, id: FileLocationId, first: usize, last: usize, writer: bool) -> Stay {
        // An exact mark requires the destination before that walk's
        // writer. A fresh lookup or a retirement alone does not.
        let arrival = if first == self.ordered.len() || self.ordered[first] == Some(id) {
            Phase::Start
        } else {
            Phase::Writer
        };
        Stay {
            by: Endpoint(first, arrival),
            through: Endpoint(last, if writer { Phase::Writer } else { Phase::Start }),
        }
    }

    // Locations arrive in ID order. A start joins the excluding set
    // only once. A higher mark proves allocation, but only an exact
    // mark witnesses the candidate on this root.
    fn take_witnesses(
        &mut self,
        id: FileLocationId,
        through: Option<usize>,
    ) -> (Vec<usize>, Option<usize>) {
        while let Some(&(mark, pos)) = self.marks.first()
            && mark < Some(id)
        {
            self.marks.pop_first();
            self.lower.insert(pos);
        }
        let mut witnesses = self.witnessed.remove(&id).unwrap_or_default();
        let mut lookup = None;
        if let Some(lookups) = self.lookups.remove(&id) {
            lookup = lookups.iter().copied().max();
            witnesses.extend(lookups);
            witnesses.sort_unstable();
            witnesses.dedup();
        }
        witnesses.extend(through);
        (witnesses, lookup)
    }

    fn candidate(
        &mut self,
        id: FileLocationId,
        moves: u64,
        through: Option<usize>,
        bound: Option<usize>,
    ) -> Candidate {
        let n = self.high.len();
        let (witnesses, lookup) = self.take_witnesses(id, through);
        let next = |from| self.lower.range(from..).next().copied().unwrap_or(n);
        let prior = |until| self.lower.range(..until).next_back().copied();
        let allocated = self.high.partition_point(|&high| high < Some(id));
        let excluded = next(allocated);
        // When an active hold predates even the first exact mark,
        // a lower start after the listing proves a departure too.
        let departed = self.held.get(&id).map_or(n, |&at| next(at + 1));
        let retirement = through.filter(|&at| at < n);
        let mut candidate = Candidate::new(id, allocated, excluded, moves, retirement);
        // An inherited hold is compatible with earlier retirement.
        // Only selecting this location at a later writer requires it
        // to survive there. One move cannot leave and return.
        if moves == 1 && through.is_none() {
            candidate.conditional = bound.filter(|&at| {
                lookup != Some(at) && witnesses.last().is_none_or(|&last| last <= at)
            });
        }
        let Some(&first) = witnesses.first() else {
            // With no dated endpoint the location can vanish before
            // an exclusion, or spend a move arriving after it.
            candidate.offer(0..excluded, moves);
            if let Some(spare) = moves.checked_sub(1) {
                candidate.offer(excluded..departed, spare);
            }
            if let Some(spare) = moves.checked_sub(2) {
                candidate.offer(departed..n, spare);
            }
            return candidate;
        };

        // Each gap between witnesses containing a lower mark needs
        // departure and return. Include marks before the oldest active
        // source, which the ledger reader may never visit.
        let mut remaining = moves;
        let mut stay = first;
        let mut trips = Vec::new();
        for pair in witnesses.windows(2) {
            // A fresh lookup follows its own start. An excluding
            // mark there affects arrival, never a later departure.
            let away = next(pair[0] + 1);
            if away < n
                && away <= pair[1]
                && let Some(back) = prior(pair[1] + 1)
            {
                let Some(left) = remaining.checked_sub(2) else {
                    candidate.affordable = false;
                    return candidate;
                };
                remaining = left;
                stay = pair[1];
                trips.push((away, back, Endpoint(pair[0], Phase::Start)));
            }
        }
        let before = prior(first + 1);
        let arrival = if departed < n && departed <= first {
            2
        } else {
            u64::from(before.is_some_and(|at| at >= allocated))
        };
        if remaining < arrival {
            candidate.affordable = false;
            return candidate;
        }
        let from = before.unwrap_or(0);
        let last = *witnesses.last().unwrap_or(&first);
        let after = next(last + 1);
        // No further departure is required. If the last arrival used
        // the final move, this whole stay must use the final locator.
        let spare = remaining - arrival;
        let until = through.unwrap_or(after);
        let returned = self.return_stay(
            id,
            stay,
            last,
            retirement == Some(last) || lookup == Some(last),
        );
        let deadline = through.is_none().then_some(after);
        // Before the first exclusion, pay for departure and return.
        // After an exclusion, also pay to reach the early visit.
        for (start, end, cost) in [(0, excluded, 2), (excluded, departed, 3), (departed, n, 4)] {
            if let Some(left) = remaining.checked_sub(cost) {
                candidate.offer_trip(start..from.min(end), left, returned, None, deadline);
            }
        }
        let finish = |candidate: &mut Candidate, spare: u64| {
            let mut from = from;
            for &(away, back, until) in &trips {
                candidate.offer_trip(from..away, spare, returned, Some(until), deadline);
                if let Some(left) = spare.checked_sub(2) {
                    candidate.offer_trip(away..back, left, returned, None, deadline);
                }
                from = back;
            }
            candidate.final_stay(from..until, returned, spare, bound);
            if through.is_none() && spare > 0 {
                // A single rename must precede the first exclusion.
                // A round trip can reach the address after it.
                candidate.window = Some((returned.through, if spare == 1 { after } else { n }));
            }
            // An undated retirement can follow another round trip, but
            // that return may have used up the last rename.
            if through.is_none()
                && let Some(left) = spare.checked_sub(2)
            {
                candidate.offer(after..n, left);
            }
        };
        // A compulsory move to reach the first fresh hold affects
        // every visit, including protection after the return. Prepare
        // its cost while the ordered witnesses are still available.
        if arrival == 0 && !trips.is_empty() && lookup.is_some() {
            let mut paid = Candidate::new(id, allocated, excluded, moves, retirement);
            paid.arrival_paid = true;
            if let Some(left) = spare.checked_sub(1) {
                finish(&mut paid, left);
            } else {
                paid.affordable = false;
            }
            self.paid_trips.insert(id, paid);
        }
        finish(&mut candidate, spare);
        candidate
    }

    fn price_trips(&mut self, index: &Primaries, addresses: &mut [Address]) {
        if self.paid_trips.is_empty() {
            return;
        }
        // One current entry identifies one fresh holder. Visit its
        // occupants once, before any destination can prune a choice.
        let mut fresh = BTreeMap::new();
        for (&id, paid) in &self.paid_trips {
            if let Some(&(pos, site)) = index.fresh.get(&id).and_then(|v| v.first())
                && pos < paid.excluded
            {
                let seen = Endpoint(pos, Phase::Writer);
                let at = Endpoint(paid.allocated, Phase::Start).min(seen);
                fresh.insert(site, (id, at, seen));
            }
        }
        let mut charged = BTreeSet::new();
        for address in addresses.iter() {
            let Some(&(id, at, seen)) = address.entry.and_then(|e| fresh.get(&e)) else {
                continue;
            };
            for other in &address.locations {
                #[cfg(test)]
                super::tests::count_primary_candidate();
                if other.id != id
                    && ((other.immobile && other.id > id && other.allocated <= seen.0)
                        || other
                            .required
                            .is_some_and(|stay| stay.by <= seen && stay.through >= at)
                        || other
                            .window
                            .is_some_and(|(last, deadline)| last >= at && deadline <= seen.0))
                {
                    charged.insert(id);
                    break;
                }
            }
        }
        for c in addresses.iter_mut().flat_map(|a| &mut a.locations) {
            if charged.contains(&c.id)
                && let Some(paid) = self.paid_trips.remove(&c.id)
            {
                *c = paid;
            }
        }
    }
}

impl Primaries {
    async fn load(
        tx: &mut StoreTx<'_>,
        current: &ScanSession,
        chronology: &mut Watermarks,
    ) -> Result<Self, VoomError> {
        let mut index = Self::default();
        let root = current.storage_root_id;
        let key = i64_from_u64(root.0, "inventory primary root")?;
        if !sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM asset_bundles)")
            .fetch_one(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("check inventory bundles", e))?
        {
            return Ok(index);
        }
        let mut starts = Starts::load(tx, current, &mut index.scans, chronology).await?;
        index.index_starts(&starts.ordered);
        for (&(id, entry), &(at, fresh)) in &starts.bound {
            if fresh {
                index.fresh.entry(id).or_default().push((at, entry));
            }
        }
        for visits in index.fresh.values_mut() {
            visits.sort_unstable();
        }
        let mut addresses: HashMap<ProviderRelativeLocator, Address> = HashMap::new();
        let mut first = Some(i64::MIN);
        while let Some(cursor) = first.take() {
            let rows = sqlx::query(
                "SELECT l.id, r.id AS root, a.id AS asset, l.provider_relative_locator, l.epoch,
                    l.retired_at, l.retired_by_scan_session_id, i.id AS entry,
                    l.address_state='rooted' AND l.legacy_kind IS NULL
                        AND l.legacy_locator IS NULL AS rooted,
                    EXISTS (SELECT 1 FROM scan_observations o
                            WHERE o.scan_session_id=l.retired_by_scan_session_id
                              AND o.provider_relative_locator=l.provider_relative_locator) AS seen
             FROM file_locations l NOT INDEXED
             LEFT JOIN library_roots r ON r.id=l.storage_root_id
             LEFT JOIN file_versions v ON v.id=l.file_version_id AND v.id>=0
             LEFT JOIN file_assets a ON a.id=v.file_asset_id
             LEFT JOIN inventory_entries i ON i.storage_root_id=l.storage_root_id
                AND i.storage_root_id=? AND i.provider_relative_locator=l.provider_relative_locator
             WHERE l.id>=? AND (l.storage_root_id=? OR
                (l.address_state='rooted' AND
                   (l.storage_root_id IS NULL OR l.epoch > (l.retired_at IS NOT NULL))))
             ORDER BY l.id LIMIT ?",
            )
            .bind(key)
            .bind(cursor)
            .bind(key)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("read inventory primary locations", e))?;
            for row in &rows {
                let id = index.add(row, root, &mut starts, chronology, &mut addresses)?;
                first = i64_from_u64(id.0, "inventory primary cursor")?.checked_add(1);
            }
        }
        if !starts.witnessed.is_empty() {
            return Err(VoomError::database("missing inventory primary watermark"));
        }
        let mut renames = Renames::default();
        let mut addresses = addresses.into_values().collect::<Vec<_>>();
        starts.price_trips(&index, &mut addresses);
        for address in addresses {
            address.index(&mut index, &mut renames)?;
        }
        renames.resolve(&mut index, &starts.ordered);
        index.finish();
        Ok(index)
    }

    fn add(
        &mut self,
        row: &sqlx::sqlite::SqliteRow,
        root: StorageRootId,
        starts: &mut Starts,
        chronology: &mut Watermarks,
        addresses: &mut HashMap<ProviderRelativeLocator, Address>,
    ) -> Result<FileLocationId, VoomError> {
        if checked_u64(row, "rooted")? != 1 {
            return Err(VoomError::database(
                "invalid rooted inventory primary address",
            ));
        }
        let path = ProviderRelativeLocator::parse_database(
            "inventory primary",
            &string_column(row, "provider_relative_locator")?,
        )?;
        let id = FileLocationId(checked_u64(row, "id")?);
        let mandatory = |column| {
            super::optional_u64_column(row, column)?
                .ok_or_else(|| VoomError::database("missing inventory primary link"))
        };
        let asset = FileAssetId(mandatory("asset")?);
        self.assets.insert(id, asset);
        let retired = optional_timestamp_column(row, "retired_at")?;
        let moves = checked_u64(row, "epoch")?
            .checked_sub(u64::from(retired.is_some()))
            .ok_or_else(|| VoomError::database("invalid inventory primary epoch"))?;
        let end = super::optional_scan_session_id(row, "retired_by_scan_session_id")?;
        let destination = StorageRootId(mandatory("root")?);
        if let Some(scan) = end {
            // Check the binding even when this root's scan order
            // cannot date a departure to the destination.
            chronology.attribute(scan, destination, retired, checked_u64(row, "seen")?)?;
        }
        let (budget, through) = if destination != root {
            let budget = moves
                .checked_sub(1)
                .ok_or_else(|| VoomError::database("missing inventory primary departure"))?;
            if starts.witnessed.contains_key(&id) {
                return Err(VoomError::database(
                    "invalid inventory primary watermark root",
                ));
            }
            (budget, None)
        } else if let Some(scan) = end {
            let at = self
                .scans
                .get(&scan)
                .copied()
                .ok_or_else(|| VoomError::database("invalid inventory primary retirement"))?;
            if starts
                .witnessed
                .get(&id)
                .and_then(|seen| seen.last())
                .is_some_and(|&last| last > at)
            {
                return Err(VoomError::database(
                    "inventory primary witnessed after retirement",
                ));
            }
            (moves, Some(at))
        } else {
            (moves, retired.is_none().then_some(self.scans.len()))
        };
        let entry = super::optional_u64_column(row, "entry")?.map(InventoryEntryId);
        let lookup = entry
            .and_then(|entry| starts.bound.get(&(id, entry)))
            .filter(|&&(_, fresh)| fresh || moves < 2)
            .map(|&(at, _)| at);
        let candidate = starts.candidate(id, budget, through, lookup);
        if destination == root {
            let address = addresses.entry(path).or_default();
            address.entry = entry;
            address.locations.push(candidate);
        } else {
            // The reserved departure frees the earlier local address.
            let mut eligible = Vec::new();
            for (range, _) in &candidate.visits {
                self.offer(range.clone(), id, Arrival::Fixed, None);
                eligible.push(HeldVisit {
                    range: range.clone(),
                    address: HeldAddress::Free,
                    initial: candidate.initial_stay(
                        range.start,
                        candidate.delayed.as_ref().map(|_| HeldAddress::Free),
                    ),
                });
            }
            self.eligible.insert(id, eligible);
        }
        Ok(id)
    }

    fn finish(&mut self) {
        for node in &mut self.nodes {
            node.finish();
        }
    }

    fn offer(
        &mut self,
        range: std::ops::Range<usize>,
        id: FileLocationId,
        arrival: Arrival,
        last: Option<Endpoint>,
    ) {
        #[cfg(test)]
        super::tests::count_primary_candidate();
        let site = self.sites.get(&id).copied();
        let choice = Choice {
            id,
            asset: self.assets[&id],
            site,
            pinned: self.pinned.contains(&id),
        };
        // Even at a third destination the primary proves a lower
        // stationary ID was allocated. It must release by arrival.
        if let (Some(site), Arrival::By(by)) = (site, arrival)
            && self
                .stationary_at(site, by)
                .is_some_and(|(_, owner)| owner < id)
        {
            return;
        }
        self.for_writers(range, |node| {
            node.offers.push(choice);
            if let Some(site) = site {
                let group = node.shared.entry(site).or_default();
                match arrival {
                    Arrival::Fixed => {}
                    Arrival::Occupant => group.occupant = Some(choice),
                    Arrival::Rename => keep_two(&mut group.rename, choice),
                    Arrival::By(by) => {
                        group
                            .early
                            .push(last.unwrap_or(Endpoint(0, Phase::Start)), choice);
                        group.late.push(std::cmp::Reverse(by), choice);
                    }
                }
            }
        });
    }

    // The sweep's lowest ID can wait longest but might release last.
    // Index each unswept interval once for the opposite visit order.
    fn release(&mut self, range: std::ops::Range<usize>, candidate: &Candidate, rename: bool) {
        let id = candidate.id;
        let site = self.sites[&id];
        let choice = Choice {
            id,
            asset: self.assets[&id],
            site: Some(site),
            pinned: false,
        };
        let end = candidate.last.unwrap_or(Endpoint(0, Phase::Start));
        self.for_writers(range, |node| {
            let group = node.shared.entry(site).or_default();
            let releases = if rename {
                &mut group.moving
            } else {
                &mut group.vacant
            };
            releases.push(end, choice);
        });
    }

    fn for_writers(
        &mut self,
        range: std::ops::Range<usize>,
        mut visit: impl FnMut(&mut WriterNode),
    ) {
        let mut left = range.start + self.scans.len();
        let mut right = range.end + self.scans.len();
        let mut add = |at: usize| {
            #[cfg(test)]
            tests::count_node();
            visit(&mut self.nodes[at]);
        };
        while left < right {
            if left % 2 == 1 {
                add(left);
                left += 1;
            }
            if right % 2 == 1 {
                right -= 1;
                add(right);
            }
            left /= 2;
            right /= 2;
        }
    }

    fn index_starts(&mut self, marks: &[Option<FileLocationId>]) {
        let n = marks.len();
        self.nodes.resize_with(n * 2, Default::default);
        self.lowest.resize(n * 2, None);
        self.lowest[n..].copy_from_slice(marks);
        for i in (1..n).rev() {
            self.lowest[i] = self.lowest[i * 2].min(self.lowest[i * 2 + 1]);
        }
    }

    // A held film may be absent from the primary sweep's two
    // alternatives. Check its own rename against the lower starts
    // after lookup through release, at most two nodes per level.
    fn can_wait(&self, id: FileLocationId, pos: usize, through: usize) -> bool {
        let n = self.scans.len();
        if through >= n {
            return false;
        }
        let mut left = pos + 1 + n;
        let mut right = through + 1 + n;
        let allows = |at: usize| {
            #[cfg(test)]
            tests::count_node();
            self.lowest[at] >= Some(id)
        };
        while left < right {
            if left % 2 == 1 {
                if !allows(left) {
                    return false;
                }
                left += 1;
            }
            if right % 2 == 1 {
                right -= 1;
                if !allows(right) {
                    return false;
                }
            }
            left /= 2;
            right /= 2;
        }
        true
    }

    fn waiting_site(
        &self,
        candidate: &Candidate,
        visit: &HeldVisit,
        destination: Option<InventoryEntryId>,
    ) -> Option<PinnedVisit> {
        let movement = WaitingMove::from_address(&visit.address)?;
        let range = &visit.range;
        let lookups = self.fresh.get(&candidate.id)?;
        let i = lookups.partition_point(|&(at, _)| at < range.start);
        let &(seen, entry) = lookups.get(i)?;
        if seen >= range.end {
            return None;
        }
        let initial = visit.initial.as_ref().filter(|v| seen < v.until);
        // A witnessed departure splits two stays even when the return
        // uses the very same site. A paid arrival can spend the only
        // spare move and commit both remaining moves to that trip.
        let trip = matches!(movement, WaitingMove::Trip(..))
            || (initial.is_some()
                && matches!(candidate.delayed, Some(VisitAddress::Return(_, Some(_)))));
        if !trip && Some(entry) == destination {
            return None;
        }
        let paid = initial.map(|v| {
            (
                Endpoint(v.allocated, Phase::Start).min(Endpoint(seen, Phase::Writer)),
                v.delayed.as_ref().and_then(WaitingMove::from_address),
            )
        });
        Some(PinnedVisit {
            id: candidate.id,
            range: range.clone(),
            entry,
            seen,
            last: candidate.last,
            retirement: candidate.required.map(|stay| stay.through),
            movement,
            paid,
        })
    }

    // Price ordinary arrival separately from a late return. A
    // successor can force displacement before the chosen writer
    // even when the last recorded witness came before it.
    fn optional_return(&mut self, pin: &PinnedVisit, stay: Stay, by: usize) {
        let divide = by.min(pin.range.end);
        let latest = stay.latest_with_two_moves(self.scans.len(), |end| end.0 < by);
        self.offer(
            pin.range.start..divide,
            pin.id,
            Arrival::By(latest),
            Some(stay.through),
        );
        if divide < pin.range.end {
            self.offer(
                divide..pin.range.end,
                pin.id,
                Arrival::By(stay.by),
                Some(stay.through),
            );
        }
    }

    fn pin(&mut self, mut pin: PinnedVisit) {
        let from = Site::Listed(pin.entry);
        let seen = Endpoint(pin.seen, Phase::Writer);
        // The retirement writer excludes this lookup, yet still allows
        // a rename after its own start. Keep the phase for that deadline.
        let mut by = pin
            .retirement
            .filter(|end| end.0 == pin.range.end)
            .unwrap_or(Endpoint(pin.range.end, Phase::Start));
        let address = self.addresses.get(&from);
        if let Some(address) = address {
            by = by.min(address.conflict(seen, self.scans.len()));
        }
        if by <= seen {
            return;
        }
        if let Some((at, paid)) = pin.paid {
            // A higher mark can prove an undated alias was allocated
            // even if no exact start gives it a compulsory stay.
            let successor = self.next_immobile(from, pin.id).map(|(_, start)| start);
            let prior = address.and_then(|a| a.release_before(pin.id, seen));
            if successor.is_some_and(|start| start <= pin.seen)
                || prior.is_some_and(|end| end >= at)
            {
                let Some(movement) = paid else {
                    return;
                };
                pin.movement = movement;
            } else {
                if let Some(start) = successor {
                    by = by.min(Endpoint(start, Phase::Start));
                }
                // Selecting an earlier writer proves this primary already
                // existed. Until the previous occupant yields, it must pay
                // to arrive here even if the first high mark is later.
                if let Some(first) = prior
                    .map(Endpoint::release)
                    .filter(|&p| p > pin.range.start)
                {
                    if let Some(movement) = paid {
                        self.offer_pin(
                            PinnedVisit {
                                range: pin.range.start..first,
                                movement,
                                ..pin.clone()
                            },
                            by,
                        );
                    }
                    pin.range.start = first;
                }
            }
        }
        self.offer_pin(pin, by);
    }

    fn offer_pin(&mut self, mut pin: PinnedVisit, by: Endpoint) {
        let seen = Endpoint(pin.seen, Phase::Writer);
        let last = pin.last.unwrap_or(seen).max(seen);
        let round_trip = matches!(pin.movement, WaitingMove::Return | WaitingMove::Trip(..));
        let (release, arrival) = match pin.movement {
            WaitingMove::Either(stay) => return self.optional_return(&pin, stay, by.0),
            WaitingMove::Free(stay) => {
                self.offer(pin.range, pin.id, Arrival::By(stay.by), Some(stay.through));
                return;
            }
            WaitingMove::Trip(stay, until) => {
                // Both moves are committed by a later sighting. The
                // last pre-departure witness still needs this site.
                pin.range.end = pin.range.end.min(by.0);
                (seen.max(until), stay.by)
            }
            WaitingMove::Return => {
                pin.range.end = pin.range.end.min(by.0);
                (last, Endpoint(self.scans.len(), Phase::Start))
            }
            WaitingMove::Rename => {
                let destination = self.addresses.get(&self.sites[&pin.id]);
                // An undated rename forced before lookup has to
                // survive at its destination through that writer.
                if pin.retirement.is_none()
                    && let Some(dest) = destination
                {
                    pin.range.end = dest.until_conflict(by, pin.range.end);
                }
                let release = destination
                    .and_then(|a| a.release_before(pin.id, last))
                    .unwrap_or(seen)
                    .max(seen);
                (release, by)
            }
        };
        if release >= by {
            return;
        }
        self.pinned.insert(pin.id);
        self.waiting.insert(
            (Site::Listed(pin.entry), pin.range.start),
            Waiting {
                id: pin.id,
                end: pin.range.end,
                release,
                round_trip,
            },
        );
        self.offer(pin.range, pin.id, Arrival::By(arrival), Some(last));
    }

    // An undated successor also displaces a film that has been
    // here since allocation, if the primary proves its arrival.
    fn successor(&self, q: &mut PrimaryLookup, site: Site, id: FileLocationId) -> Option<usize> {
        let (next, allocated) = self.next_immobile(site, id)?;
        q.exclude(next);
        Some(allocated)
    }

    fn next_immobile(&self, site: Site, id: FileLocationId) -> Option<(FileLocationId, usize)> {
        use std::ops::Bound::{Excluded, Unbounded};
        let mut successors = self.immobile.range((Excluded((site, id)), Unbounded));
        #[cfg(test)]
        let mut successors = successors.by_ref().inspect(|_| tests::count_allocation());
        let (&(owner, next), &allocated) = successors.next()?;
        (owner == site).then_some((next, allocated))
    }

    fn primary_first(
        &self,
        q: PrimaryLookup,
        site: Site,
        visits: &Competition,
        forced: Option<(Endpoint, FileLocationId)>,
        early: impl Fn(Endpoint) -> bool,
    ) -> bool {
        if visits.early.allows(&early, |v| q.allows(v)) {
            return true;
        }
        let writer = Endpoint(q.pos, Phase::Writer);
        let occupant = forced.map(|(end, _)| end).or_else(|| {
            self.addresses
                .get(&site)?
                .occupied
                .range(writer..)
                .next()
                .filter(|(_, (by, _))| *by <= writer)
                .map(|(&end, _)| end)
        });
        if visits.moving.allows(&early, |v| {
            q.allows(v) && occupant.is_none_or(|end| self.can_wait(v.id, q.pos, end.0))
        }) {
            return true;
        }
        if site == Site::Listed(q.entry) {
            return false;
        }
        if let Some((end, id)) = forced {
            // An immobile primary is itself proof of its allocation.
            let ranges = &self.eligible[&id];
            let next = ranges.partition_point(|v| v.range.end <= q.pos);
            return early(end)
                && ranges.get(next).is_some_and(|v| v.range.contains(&q.pos))
                && q.allows(Choice {
                    id,
                    asset: self.assets[&id],
                    site: Some(site),
                    pinned: false,
                });
        }
        if let Some(end) = occupant {
            // Only the sweep can admit the compulsory occupant.
            return early(end) && visits.occupant.is_some_and(|v| q.allows(v));
        }
        visits.vacant.allows(early, |v| q.allows(v))
    }

    fn stationary_at(&self, site: Site, writer: Endpoint) -> Option<(Endpoint, FileLocationId)> {
        let mut stays = self.stationary.range((site, writer)..);
        #[cfg(test)]
        let mut stays = stays.by_ref().inspect(|_| tests::count_allocation());
        let (&(owner, through), &id) = stays.next()?;
        (owner == site).then_some((through, id))
    }

    fn fits(&self, mut q: PrimaryLookup, address: &HeldAddress, allocation: Option<usize>) -> bool {
        let writer = Endpoint(q.pos, Phase::Writer);
        let lookup = Site::Listed(q.entry);
        if let Some((_, owner)) = self.stationary_at(lookup, writer)
            && owner != q.id
        {
            q.exclude(owner);
        }
        let Some(&site) = self.sites.get(&q.id).filter(|&&site| site != lookup) else {
            return self.search(q, address, allocation, None);
        };
        let Some((end, id)) = self.stationary_at(site, writer) else {
            return self.search(q, address, allocation, None);
        };

        // A primary below this ID can let the film retire first.
        // A higher one proves the occupant was here by lookup.
        if self.immobile[&(site, id)] > q.pos {
            let mut before = q;
            before.exclude(id);
            if self.search(before, address, allocation, None) {
                return true;
            }
        }
        // A live occupant never releases. A dated one must be able
        // to stay from lookup through its last required visit.
        if end.0 == self.scans.len()
            || !self.can_wait(id, q.pos, end.0)
            || self.addresses[&site]
                .release_before(id, end)
                .is_some_and(|release| release >= writer)
        {
            return false;
        }
        // No successor can already be allocated at the same address.
        self.successor(&mut q, site, id);
        self.search(q, address, allocation, Some((end, id)))
    }

    fn search(
        &self,
        mut q: PrimaryLookup,
        address: &HeldAddress,
        allocation: Option<usize>,
        forced: Option<(Endpoint, FileLocationId)>,
    ) -> bool {
        let PrimaryLookup { entry, id, pos, .. } = q;
        let writer = Endpoint(pos, Phase::Writer);
        let lookup = Site::Listed(entry);
        let mut destination = None;
        let mut last = writer;
        let mut arrival = None;
        let through = match address {
            HeldAddress::Free => writer,
            HeldAddress::Later(stay) | HeldAddress::TwoMoves(stay) | HeldAddress::Trip(stay, _) => {
                destination = Some(self.sites[&id]);
                last = stay.through.max(writer);
                arrival = Some(stay.by);
                if let HeldAddress::Trip(_, until) = address {
                    writer.max(*until)
                } else {
                    writer
                }
            }
            HeldAddress::Stay(until) => writer.max(*until),
            HeldAddress::Fixed(at, _) if *at != Some(entry) => return false,
            HeldAddress::Rename(at, until, occupied) if *at != Some(entry) => {
                destination = Some(self.sites[&id]);
                last = until.unwrap_or(writer).max(writer);
                occupied
                    .release_before(id, last)
                    .unwrap_or(writer)
                    .max(forced.map_or(writer, |(end, _)| end))
            }
            HeldAddress::Fixed(_, until) | HeldAddress::Rename(_, until, _) => {
                until.unwrap_or(writer).max(writer)
            }
        };
        let from = allocation.map_or(writer, |at| Endpoint(at, Phase::Start));
        let by = allocation.and_then(|_| self.successor(&mut q, lookup, id));
        let fits = |until: Endpoint| {
            if by.is_some_and(|at| at <= until.0)
                || (destination.is_some() && arrival.is_none() && !self.can_wait(id, pos, until.0))
            {
                return false;
            }
            self.addresses.get(&lookup).is_none_or(|occupied| {
                occupied
                    .occupied
                    .range(from..)
                    .find(|(_, (_, owner))| *owner != id)
                    .is_none_or(|(_, &(start, _))| start > until)
                    && occupied.visits.deadline(from, until.0 + 1) > until.0
            })
        };
        if !fits(through) {
            return false;
        }
        // The chosen primary may delay release beyond the first
        // exclusion. Only a film that can stay through its last
        // witness still has both moves for that round trip.
        let arrival = if let HeldAddress::TwoMoves(stay) = address {
            Some(stay.latest_with_two_moves(self.scans.len(), fits))
        } else {
            arrival
        };
        if let Some((end, _)) = forced {
            if arrival.is_some_and(|by| end >= by) {
                return false;
            }
            last = last.max(end);
        }
        let early = |end: Endpoint| arrival.map_or_else(|| fits(through.max(end)), |by| end < by);
        // At most one selected primary must wait at this
        // destination. Even a third address can delay its move.
        let blocked = destination.and_then(|site| {
            let (_, wait) = self.waiting.range((site, 0)..=(site, pos)).next_back()?;
            if pos >= wait.end {
                return None;
            }
            let reciprocal =
                !wait.round_trip && self.sites[&wait.id] == lookup && arrival.is_none();
            (reciprocal || !early(wait.release_at(self, writer))).then_some(wait.id)
        });
        let mut node = pos + self.scans.len();
        while node > 0 {
            #[cfg(test)]
            tests::count_node();
            let offers = &self.nodes[node];
            if offers.unrelated(q, destination, blocked) {
                return true;
            }
            let after = |site, end| {
                offers
                    .shared
                    .get(&site)
                    .is_some_and(|visits| visits.can_arrive_after(self, q, end, blocked))
            };
            // A primary that ends at lookup must first visit elsewhere.
            // At a shared final destination either visit can go first.
            if (destination != Some(lookup) && after(lookup, through))
                || destination.is_some_and(|site| {
                    after(site, last.max(through))
                        || offers.shared.get(&site).is_some_and(|visits| {
                            self.primary_first(q, site, visits, forced, early)
                        })
                })
            {
                return true;
            }
            node /= 2;
        }
        false
    }

    fn protects(&self, scan: ScanSessionId, entry: InventoryEntryId, id: FileLocationId) -> bool {
        #[cfg(test)]
        super::tests::count_primary_candidate();
        if self.impossible.contains(&entry) || !self.assets.contains_key(&id) {
            return false;
        }
        let pos = self.scans[&scan];
        let Some(ranges) = self.eligible.get(&id) else {
            return false;
        };
        let i = ranges.partition_point(|v| v.range.end <= pos);
        let Some(visit) = ranges.get(i).filter(|v| v.range.contains(&pos)) else {
            return false;
        };
        let q = PrimaryLookup {
            entry,
            id,
            asset: self.assets[&id],
            pos,
            replacement: None,
        };
        if let Some(stay) = visit.initial.as_ref().filter(|stay| pos < stay.until) {
            self.fits(q, &visit.address, Some(stay.allocated))
                || stay
                    .delayed
                    .as_ref()
                    .is_some_and(|paid| self.fits(q, paid, None))
        } else {
            self.fits(q, &visit.address, None)
        }
    }
}

// One spare move allows a rename before retiring locally, but cannot
// pay for departure and return. Defer offers at occupied destinations
// until we can bound all of them in one pass over the starts.
#[derive(Default)]
struct Renames {
    pending: BTreeMap<usize, Vec<PendingRename>>,
    pinned: Vec<PinnedVisit>,
}

#[derive(Clone, Copy)]
enum WaitingMove {
    Rename,
    Return,
    Trip(Stay, Endpoint),
    Either(Stay),
    Free(Stay),
}

impl WaitingMove {
    fn from_address(address: &HeldAddress) -> Option<Self> {
        match *address {
            HeldAddress::Stay(_) => Some(Self::Return),
            HeldAddress::Trip(stay, until) => Some(Self::Trip(stay, until)),
            HeldAddress::TwoMoves(stay) => Some(Self::Either(stay)),
            HeldAddress::Rename(..) => Some(Self::Rename),
            HeldAddress::Later(stay) => Some(Self::Free(stay)),
            HeldAddress::Free | HeldAddress::Fixed(..) => None,
        }
    }
}

#[derive(Clone)]
struct PinnedVisit {
    id: FileLocationId,
    range: std::ops::Range<usize>,
    entry: InventoryEntryId,
    seen: usize,
    last: Option<Endpoint>,
    retirement: Option<Endpoint>,
    movement: WaitingMove,
    paid: Option<(Endpoint, Option<WaitingMove>)>,
}

struct Waiting {
    id: FileLocationId,
    end: usize,
    release: Endpoint,
    round_trip: bool,
}

impl Waiting {
    fn release_at(&self, index: &Primaries, writer: Endpoint) -> Endpoint {
        // A single rename must follow occupants that would otherwise
        // displace this primary before its selected lookup. A round
        // trip can leave the waiting site before the destination clears.
        if self.round_trip || writer <= self.release {
            return self.release;
        }
        index
            .addresses
            .get(&index.sites[&self.id])
            .and_then(|address| address.release_before(self.id, writer))
            .map_or(self.release, |end| end.max(self.release))
    }
}

type PendingRename = (FileLocationId, std::ops::Range<usize>);

impl Renames {
    fn resolve(mut self, index: &mut Primaries, starts: &[Option<FileLocationId>]) {
        // Both ends of a pinned visit must have been indexed.
        for pin in self.pinned {
            index.pin(pin);
        }
        if self.pending.is_empty() {
            return;
        }
        // A later lower start supersedes every earlier higher one.
        let mut lower = Vec::new();
        for (at, &mark) in starts.iter().enumerate() {
            #[cfg(test)]
            super::tests::count_primary_candidate();
            while lower.last().is_some_and(|&(_, prior)| prior >= mark) {
                lower.pop();
            }
            lower.push((at, mark));
            if let Some(visits) = self.pending.remove(&at) {
                for (id, mut range) in visits {
                    #[cfg(test)]
                    super::tests::count_primary_candidate();
                    let end = lower.partition_point(|&(_, high)| high < Some(id));
                    if let Some(i) = end.checked_sub(1) {
                        // A visit can start after this exclusion in the
                        // same walk. An earlier one would require a return.
                        range.start = range.start.max(lower[i].0);
                    }
                    index.offer(range, id, Arrival::Rename, None);
                }
            }
        }
    }
}

// Keep the lowest ID per active asset. A lower ID can use every
// slot available to a higher ID at this address and phase.
#[derive(Default)]
struct Visitors {
    lowest: BTreeSet<FileLocationId>,
    by_asset: HashMap<FileAssetId, BTreeSet<FileLocationId>>,
}

impl Visitors {
    fn update(&mut self, add: bool, id: FileLocationId, asset: FileAssetId) {
        let ids = self.by_asset.entry(asset).or_default();
        if let Some(first) = ids.first() {
            self.lowest.remove(first);
        }
        if add {
            ids.insert(id);
        } else {
            ids.remove(&id);
        }
        if let Some(&first) = ids.first() {
            self.lowest.insert(first);
        }
    }
}

// An undated retirement must reach this address sometime after
// the last witness and before the deadline. Only a stay covering
// that entire window can rule it out.
#[derive(Default)]
struct VisitWindows(Vec<(Endpoint, usize)>);

impl VisitWindows {
    fn order(&mut self) {
        self.0
            .sort_unstable_by_key(|&(last, deadline)| (last, std::cmp::Reverse(deadline)));
        // Discard containing windows. Any stay covering one also
        // blocks the narrower window. Both bounds now increase.
        let mut kept = 0;
        for i in 0..self.0.len() {
            while kept > 0 && self.0[kept - 1].1 >= self.0[i].1 {
                kept -= 1;
            }
            self.0[kept] = self.0[i];
            kept += 1;
        }
        self.0.truncate(kept);
    }

    fn latest_visit(&self, through: Endpoint) -> Option<Endpoint> {
        let end = self.0.partition_point(|&(_, deadline)| {
            #[cfg(test)]
            super::tests::count_window_comparison();
            deadline <= through.0
        });
        self.0[..end].last().map(|&(last, _)| last)
    }

    fn earliest_writer(&self, through: Endpoint) -> usize {
        self.latest_visit(through).map_or(0, Endpoint::release)
    }

    fn deadline(&self, by: Endpoint, end: usize) -> usize {
        let i = self.0.partition_point(|&(last, _)| {
            #[cfg(test)]
            super::tests::count_window_comparison();
            last < by
        });
        self.0.get(i).map_or(end, |&(_, at)| end.min(at))
    }
}

type Occupants = BTreeMap<Endpoint, (Endpoint, FileLocationId)>;

struct Occupancy {
    occupied: Occupants,
    visits: VisitWindows,
}

impl Occupancy {
    fn until_conflict(&self, from: Endpoint, end: usize) -> usize {
        self.conflict(from, end).0
    }

    fn conflict(&self, from: Endpoint, end: usize) -> Endpoint {
        let until = Endpoint(self.visits.deadline(from, end), Phase::Start);
        self.occupied
            .range(from..)
            .next()
            .map_or(until, |(_, (by, _))| until.min(*by))
    }

    // The destination can be vacant at lookup and still be needed
    // later. A final rename has to follow every compulsory occupant
    // through the last witness. Skip the film's own dated retirement.
    fn release_before(&self, id: FileLocationId, through: Endpoint) -> Option<Endpoint> {
        let stay = self
            .occupied
            .range(through..)
            .next()
            .filter(|(_, (by, owner))| *by <= through && *owner != id)
            .or_else(|| {
                self.occupied
                    .range(..through)
                    .rev()
                    .find(|(_, (_, owner))| *owner != id)
            });
        stay.map(|(&until, _)| until)
            .max(self.visits.latest_visit(through))
    }
}

type Changes = BTreeMap<usize, Vec<(bool, FileLocationId)>>;

#[derive(Default)]
struct Address {
    entry: Option<InventoryEntryId>,
    locations: Vec<Candidate>,
}

impl Address {
    fn stays_fit(&self, occupied: &Occupants, visits: &VisitWindows, n: usize) -> bool {
        // Missing the budget for a compulsory move invalidates the
        // destination, even if another location could offer a visit.
        if self.locations.iter().any(|c| !c.affordable) {
            return false;
        }
        // An immobile successor must fit by its allocation,
        // even if the protection writer preceded that deadline.
        let mut release = 0;
        for c in self.locations.iter().filter(|c| c.immobile) {
            if release > c.allocated {
                return false;
            }
            if let Some(stay) = c.required {
                release = stay.through.0 + 1;
            }
        }

        // Check every required arrival before offering any visits.
        // A stay spanning two retirements can invalidate even the
        // earlier visitor, whose immediate successor alone would fit.
        let mut previous = None;
        for (&through, &(by, _)) in occupied {
            if previous.is_some_and(|prior| prior >= by) || visits.deadline(by, n + 1) <= through.0
            {
                return false;
            }
            previous = Some(through);
        }
        true
    }

    fn index(self, index: &mut Primaries, renames: &mut Renames) -> Result<(), VoomError> {
        let n = index.scans.len();
        let mut occupied = Occupants::new();
        let mut visits = VisitWindows::default();
        let mut fixed = Changes::new();
        for c in &self.locations {
            visits.0.extend(c.window);
            if let Some(stay) = c.required {
                // SQLite only enforces uniqueness for live locations.
                if occupied.insert(stay.through, (stay.by, c.id)).is_some() {
                    return Err(VoomError::database("duplicate inventory primary occupancy"));
                }
                fixed.entry(stay.by.0).or_default();
                fixed.entry(stay.through.release()).or_default();
            }
        }

        visits.order();
        if !self.stays_fit(&occupied, &visits, n) {
            index.impossible.extend(self.entry);
            return Ok(());
        }
        if let Some(first) = self.locations.first() {
            let site = self.entry.map_or(Site::Unlisted(first.id), Site::Listed);
            for c in &self.locations {
                index.sites.insert(c.id, site);
                if c.immobile {
                    index.immobile.insert((site, c.id), c.allocated);
                    if let Some(stay) = c.required {
                        index.stationary.insert((site, stay.through), c.id);
                    }
                }
            }
        }
        let address = Arc::new(Occupancy { occupied, visits });
        self.index_visits(index, &address, fixed, renames);
        if let Some(first) = self.locations.first()
            && !(address.occupied.is_empty() && address.visits.0.is_empty())
        {
            index.addresses.insert(index.sites[&first.id], address);
        }
        Ok(())
    }

    fn index_visits(
        &self,
        index: &mut Primaries,
        address: &Arc<Occupancy>,
        mut fixed: Changes,
        renames: &mut Renames,
    ) {
        let n = index.scans.len();
        let Occupancy { occupied, visits } = address.as_ref();
        let mut moving = Changes::new();
        let permanent = occupied.get(&Endpoint(n, Phase::Start));
        let mut immobile = self.locations.iter().filter(|c| c.immobile).peekable();
        let mut earliest = 0;
        let mut implied_start = 0;
        for c in &self.locations {
            #[cfg(test)]
            super::tests::count_primary_candidate();
            let mut end = permanent
                .filter(|(_, owner)| *owner != c.id)
                .map_or(n, |(by, _)| by.0);
            // A fixed visit also proves every lower immobile ID
            // allocated at this address. Wait for their release.
            let prior_release = earliest;
            let mut start = 0;
            if c.immobile {
                // Only immobile pairs occupy the address in ID order.
                start = earliest;
                immobile.next();
                if let Some(next) = immobile.peek() {
                    end = end.min(next.allocated);
                }
                if let Some(stay) = c.required {
                    earliest = earliest.max(stay.through.release());
                } else {
                    let by = Endpoint(c.allocated, Phase::Start);
                    end = address.until_conflict(by, end);
                }
            }

            if let Some(stay) = c.required {
                use std::ops::Bound::{Excluded, Unbounded};
                start = start.max(visits.earliest_writer(stay.through));
                end = visits.deadline(stay.by, end);
                if let Some((&prior, _)) = occupied.range(..stay.through).next_back() {
                    start = start.max(prior.release());
                }
                if let Some((_, &(next, _))) =
                    occupied.range((Excluded(stay.through), Unbounded)).next()
                {
                    end = end.min(next.0);
                }
            }

            // Selecting a higher ID implies this immobile occupant was
            // allocated by the writer. Its single final visit starts
            // after the last excluding mark. Prior stays may delay it
            // further, even when the primary can arrive much later.
            if c.immobile {
                implied_start = start;
                if c.required.is_some()
                    && let Some((range, _)) = c.visits.first()
                {
                    implied_start = implied_start.max(range.start);
                }
            }

            if let Some(at) = c.conditional {
                let by = Endpoint(at, Phase::Writer);
                // A conflict during the stay rules out a later
                // selection even after the other occupant left.
                end = end.min(address.until_conflict(by, end).max(at));
            }
            let mut eligible = Vec::new();
            for (visit, kind) in &c.visits {
                let mut range = visit.start.max(implied_start)..visit.end.min(end);
                if kind.blocked(c.id, occupied, visits, n) {
                    continue;
                }
                if c.immobile || matches!(kind, VisitAddress::Final) {
                    range.start = range.start.max(start);
                }
                if matches!(kind, VisitAddress::Fixed | VisitAddress::Final) {
                    range.start = range.start.max(prior_release);
                }
                if range.is_empty() {
                    continue;
                }
                let held = c.held_visit(kind, visit, range.clone(), self.entry, address, n);
                let pin = index.waiting_site(c, &held, self.entry);
                eligible.push(held);
                if let Some(pin) = pin {
                    renames.pinned.push(pin);
                    continue;
                }
                let changes = match kind {
                    VisitAddress::Return(..)
                    | VisitAddress::Retire(_, _)
                    | VisitAddress::TwoMoves
                    | VisitAddress::Free => {
                        let Stay { by, through } = c.arrival(kind, n);
                        index.offer(range, c.id, Arrival::By(by), Some(through));
                        continue;
                    }
                    VisitAddress::Rename => &mut moving,
                    VisitAddress::Fixed | VisitAddress::Final => &mut fixed,
                };
                index.release(range.clone(), c, matches!(kind, VisitAddress::Rename));
                for (at, add) in [(range.start, true), (range.end, false)] {
                    changes.entry(at).or_default().push((add, c.id));
                }
            }
            index.eligible.insert(c.id, eligible);
        }
        for &at in moving.keys() {
            fixed.entry(at).or_default();
        }
        Self::sweep(index, occupied, fixed, moving, renames);
    }

    fn sweep(
        index: &mut Primaries,
        occupied: &Occupants,
        fixed: Changes,
        mut moving: Changes,
        renames: &mut Renames,
    ) {
        let mut active = Visitors::default();
        let mut moving_now = Visitors::default();
        let mut from = 0;
        for (at, updates) in fixed {
            #[cfg(test)]
            super::tests::count_primary_candidate();
            let occupant = occupied
                .range(Endpoint(from, Phase::Writer)..)
                .next()
                .filter(|(_, (by, _))| by.0 <= from);

            // Each query excludes just one asset. Two distinct assets
            // suffice, using their lowest IDs for delayed renames.
            for &id in moving_now.lowest.iter().take(2) {
                // An alias implied by this primary may own the
                // destination even before its first recorded start.
                let implied = index
                    .stationary_at(index.sites[&id], Endpoint(from, Phase::Writer))
                    .filter(|&(_, owner)| owner < id)
                    .map(|(until, _)| until);
                if let Some(until) = implied.max(occupant.map(|(&end, _)| end)) {
                    renames
                        .pending
                        .entry(until.0)
                        .or_default()
                        .push((id, from..at));
                } else {
                    index.offer(from..at, id, Arrival::Rename, None);
                }
            }
            if let Some((_, &(_, id))) = occupant {
                let asset = index.assets[&id];
                if active
                    .by_asset
                    .get(&asset)
                    .is_some_and(|ids| ids.contains(&id))
                {
                    index.offer(from..at, id, Arrival::Occupant, None);
                }
            } else {
                for &id in active.lowest.iter().take(2) {
                    index.offer(from..at, id, Arrival::Fixed, None);
                }
            }
            for (add, id) in moving.remove(&at).unwrap_or_default() {
                moving_now.update(add, id, index.assets[&id]);
            }
            for (add, id) in updates {
                active.update(add, id, index.assets[&id]);
            }
            from = at;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Omission {
    None,
    Optional,
    Required,
}

#[derive(PartialEq, Eq)]
enum Gap {
    None,
    Possible,
    Definite,
}

// Publishing other bytes would have retired a conflicting version.
// Only an unmoved location present by that scan's start can disprove
// publication. A later delivery alone tells us nothing about it.
fn established_publication(
    row: &sqlx::sqlite::SqliteRow,
    source: &ScanSession,
    observed: &super::ScanObservation,
) -> Result<Option<bool>, VoomError> {
    let Some(evidence) = &observed.evidence else {
        return Ok(None);
    };
    let Some(live) = super::optional_file_location_id(row, "live_id")? else {
        return Ok(None);
    };
    if checked_u64(row, "live_epoch")? != 0 || Some(live) > source.location_high_watermark_id {
        return Ok(None);
    }
    let size = checked_u64(row, "live_size")?;
    let hash = string_column(row, "live_hash")?;
    Ok(Some(
        evidence.size_bytes == size && evidence.content_hash == hash,
    ))
}

// A missing LEFT JOIN row must not decode as a zero-byte version.
fn required_version_size(
    row: &sqlx::sqlite::SqliteRow,
    column: &'static str,
) -> Result<u64, VoomError> {
    super::optional_u64_column(row, column)?
        .ok_or_else(|| VoomError::database(format!("missing inventory version size {column}")))
}

type BatchPosition = (ScanSessionId, u64);

// Entries are unique by rooted address. All that name the same location
// must share its address updates, even when they fall on different pages.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Visit {
    Lookup(u64),
    Omission,
    Witness,
}

type Point = (ScanSessionId, Visit);

#[derive(Clone)]
struct Movement {
    remaining: u64,
    here: bool,
    live: bool,
    retirement: Option<ScanSessionId>,
    by: ScanSessionId,
    destination: Option<usize>,
    paths: usize,
    offers: BTreeMap<Point, Vec<usize>>,
    visits: Vec<(Point, Option<ScanSessionId>)>,
}

// Consecutive visits with the same last excluding start share one
// trip. Only the first occupied run can be free, and only if it
// starts by the earliest bound on presence.
#[derive(Default, PartialEq, Eq)]
struct Run {
    early: bool,
    required: bool,
    slots: Vec<Vec<usize>>,
}

impl Movement {
    fn visit(&mut self, at: Point, excluded: Option<ScanSessionId>) -> Result<(), VoomError> {
        if at.1 != Visit::Witness && self.retirement.is_some_and(|scan| scan <= at.0) {
            return Err(VoomError::database(
                "inventory hold acquired after retirement",
            ));
        }
        self.visits.push((at, excluded));
        Ok(())
    }

    // Dropping a prefix can only remove choices. Find the latest
    // feasible first lookup if it constrains a lower occupant.
    fn latest_start(
        mut self,
        excluded: &BTreeSet<ScanSessionId>,
        witness: Option<ScanSessionId>,
        needs_bound: bool,
    ) -> Result<Option<Point>, VoomError> {
        let points = self.offers.keys().copied().collect::<Vec<_>>();
        for &at in &points {
            self.visit(at, excluded.range(..=at.0).next_back().copied())?;
        }
        if let Some(scan) = witness {
            self.visit(
                (scan, Visit::Witness),
                excluded.range(..=scan).next_back().copied(),
            )?;
            self.visits.sort_unstable();
        }
        if !self.possible() {
            return Ok(None);
        }
        if !needs_bound {
            return Ok(points.first().copied());
        }
        let count = points.partition_point(|&at| {
            if at == points[0] {
                return true;
            }
            let mut later = self.clone();
            later.offers.retain(|&p, _| p >= at);
            later
                .visits
                .retain(|&(p, _)| p >= at || p.1 == Visit::Witness);
            later.possible()
        });
        Ok(count.checked_sub(1).and_then(|i| points.get(i).copied()))
    }

    fn possible(&self) -> bool {
        let Some(destination) = self.destination else {
            return self.fits(None, self.remaining);
        };
        // Paying for a departure allows either order. Otherwise no
        // lookup or compulsory trip can follow the destination.
        if self.remaining > 0 && self.fits(None, self.remaining - 1) {
            return true;
        }
        self.offers
            .iter()
            .rev()
            .any(|(&at, paths)| paths.contains(&destination) && self.fits(Some(at), self.remaining))
    }

    fn fits(&self, end: Option<Point>, budget: u64) -> bool {
        let mut runs = Vec::<Run>::new();
        let mut previous = None;
        let mut after_witness = None;
        for &(at, excluded) in &self.visits {
            #[cfg(test)]
            super::tests::count_assignment_step();
            if runs.is_empty() || previous != excluded {
                previous = excluded;
                runs.push(Run {
                    early: excluded <= Some(self.by),
                    ..Run::default()
                });
            }
            let Some(run) = runs.last_mut() else {
                return false;
            };
            match at.1 {
                Visit::Lookup(_) if !self.offers.contains_key(&at) => {
                    if end.is_some_and(|last| at > last) {
                        return false;
                    }
                    run.required = true;
                }
                Visit::Witness => {
                    if end.is_some_and(|last| excluded > Some(last.0)) {
                        return false;
                    }
                    // Before the first lookup a witness only forces
                    // a return after an exclusion beyond the bound.
                    if run.early && !runs.iter().any(|r| r.required) {
                        after_witness =
                            Some((runs.len() - 1, runs.last().map_or(0, |r| r.slots.len())));
                    }
                    if let Some(last) = runs.last_mut() {
                        last.required = true;
                    }
                }
                Visit::Omission | Visit::Lookup(_) => {
                    if end.is_some_and(|last| at > last) {
                        continue;
                    }
                    let mut paths = self.offers[&at].clone();
                    if let (Some(last), Some(final_path)) = (end, self.destination) {
                        // Reserve the destination statement for this path.
                        paths.retain(|&path| (path == final_path) == (at == last));
                    }
                    if !paths.is_empty() {
                        run.slots.push(paths);
                    }
                }
            }
        }
        if affordable(&mut runs, self.paths, budget) {
            return true;
        }
        if let Some((index, count)) = after_witness {
            runs[index].required = false;
            runs[index].slots.drain(..count);
            return affordable(&mut runs[index..], self.paths, budget);
        }
        false
    }
}

// Extend a maximum matching by one statement. Search through owners
// of already covered paths and flip an alternating path iteratively.
struct Matching<'a> {
    owners: Vec<Option<&'a [usize]>>,
    matched: usize,
}

impl<'a> Matching<'a> {
    fn offer(&mut self, slot: &'a [usize]) {
        let mut parents = vec![None; self.owners.len()];
        let mut queue = std::collections::VecDeque::from([(None, slot)]);
        while let Some((from, choices)) = queue.pop_front() {
            for &path in choices {
                #[cfg(test)]
                super::tests::count_assignment_edge();
                if parents[path].is_some() {
                    continue;
                }
                parents[path] = Some((from, choices));
                if let Some(owner) = self.owners[path] {
                    queue.push_back((Some(path), owner));
                } else {
                    let mut next = Some(path);
                    while let Some(index) = next {
                        let Some((prior, owner)) = parents[index] else {
                            return;
                        };
                        self.owners[index] = Some(owner);
                        next = prior;
                    }
                    self.matched += 1;
                    return;
                }
            }
        }
    }
}

// A path with a single possible run makes the whole trip compulsory,
// even if there are many statements for it within that run.
fn required_runs(runs: &[Run], paths: usize) -> Vec<bool> {
    let mut first = vec![None; paths];
    let mut last = vec![None; paths];
    let mut required: Vec<_> = runs.iter().map(|run| run.required).collect();
    for (i, run) in runs.iter().enumerate() {
        for &path in run.slots.iter().flatten() {
            first[path].get_or_insert(i);
            last[path] = Some(i);
        }
    }
    for (start, end) in first.into_iter().zip(last) {
        if let Some(index) = start
            && end == start
        {
            required[index] = true;
        }
    }
    required
}

// Allow one statement per trip without sharing. Each additional
// statement must cover a distinct path from the other slots. Set
// aside the widest slot in each run to tighten this upper bound.
fn shared_capacity(runs: &[Run], groups: &[usize]) -> Vec<usize> {
    let mut shared = BTreeSet::<usize>::new();
    let mut capacity = vec![0; groups.len() + 1];
    for (index, &group) in groups.iter().enumerate().rev() {
        let slots = &runs[group].slots;
        // Optional groups have at least two slots, widest last.
        shared.extend(slots[..slots.len() - 1].iter().flatten());
        capacity[index] = shared.len();
    }
    capacity
}

fn affordable(runs: &mut [Run], paths: usize, budget: u64) -> bool {
    let budget = usize::try_from(budget).unwrap_or(usize::MAX);
    let mut paid = required_runs(runs, paths);
    let mandatory = paid.iter().filter(|&&v| v).count();
    let mut groups: Vec<_> = runs
        .iter()
        .enumerate()
        .filter(|(i, run)| !paid[*i] && run.slots.len() > 1)
        .map(|(i, _)| i)
        .collect();
    // Within a trip, the order of eligible statements no longer
    // matters after filtering by destination. Only sort optional
    // runs: the witness run still needs its prefix for the retry.
    for &index in &groups {
        runs[index]
            .slots
            .sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    }
    groups.sort_unstable_by_key(|&i| {
        let run = &runs[i];
        (std::cmp::Reverse(run.slots.len()), run.early, &run.slots)
    });

    let shared = shared_capacity(runs, &groups);

    // Try paying once for each multiply used run. Everything else
    // may be charged by statement. This covers the optimal grouping
    // without enumerating assignments, even for non-convex choices.
    let mut selected: Vec<(usize, usize)> = Vec::new();
    let mut next = 0;
    let mut complete = false;
    loop {
        #[cfg(test)]
        super::tests::count_assignment_group();
        let fixed = mandatory + selected.len();
        let mut early = false;
        let mut matching = Matching {
            owners: vec![None; paths],
            matched: 0,
        };
        for (run, &open) in runs.iter().zip(&paid) {
            if open {
                early |= run.early;
                for slot in &run.slots {
                    if matching.matched == paths {
                        break;
                    }
                    matching.offer(slot);
                }
            }
        }
        let extra = paths - matching.matched;
        // Once a full matching exists, every maximum on prepaid
        // statements extends to one. Try early individual slots first
        // when one of them could still earn the first-trip refund.
        if !complete || (!early && fixed + extra == budget.saturating_add(1)) {
            for (run, &open) in runs.iter().zip(&paid) {
                if !open {
                    for slot in &run.slots {
                        if matching.matched == paths {
                            break;
                        }
                        let before = matching.matched;
                        matching.offer(slot);
                        early |= run.early && matching.matched > before;
                    }
                }
            }
            if matching.matched < paths {
                return false;
            }
            complete = true;
        }
        if fixed + extra <= budget.saturating_add(usize::from(early)) {
            return true;
        }

        // Even with a refund, only this many further trips fit.
        // A trip gains at most its slot count over the current rank.
        let left = budget.saturating_add(1).saturating_sub(fixed);
        let capacity = groups[next..]
            .iter()
            .take(left)
            .map(|&i| runs[i].slots.len() - 1)
            .sum::<usize>();
        // Adding more slots cannot increase this group's marginal
        // rank. A single extra match can be bought individually.
        let useful = selected.last().is_none_or(|&(_, prior)| prior >= extra + 2);
        if useful
            && next < groups.len()
            && left > 0
            && extra <= left.saturating_add(capacity.min(shared[next]))
        {
            paid[groups[next]] = true;
            selected.push((next, extra));
            next += 1;
        } else if let Some((prior, _)) = selected.pop() {
            paid[groups[prior]] = false;
            // A later identical run can take the same assignments.
            // Try each multiplicity just once.
            let removed = &runs[groups[prior]];
            next = prior + 1;
            while next < groups.len() && runs[groups[next]] == *removed {
                next += 1;
            }
        } else {
            return false;
        }
    }
}

impl History {
    fn hold(
        &mut self,
        row: &sqlx::sqlite::SqliteRow,
        id: FileLocationId,
        root: StorageRootId,
        path: &ProviderRelativeLocator,
        at: BatchPosition,
    ) -> Result<Delivery, VoomError> {
        // The root join requires a complete rooted address even after a move.
        let destination = super::optional_u64_column(row, "held_root")?
            .map(StorageRootId)
            .ok_or_else(|| VoomError::database(format!("invalid inventory hold address {id}")))?;
        let address = ProviderRelativeLocator::parse_database(
            "held location",
            &string_column(row, "held_locator")?,
        )?;
        let retired = optional_timestamp_column(row, "held_retired")?;
        let epoch = checked_u64(row, "held_epoch")?;
        let size = required_version_size(row, "held_size")?;
        let here = destination == root;
        let retirement = super::optional_scan_session_id(row, "held_retirement")?;
        if let Some(scan) = retirement {
            self.chronology.attribute(
                scan,
                destination,
                retired,
                checked_u64(row, "held_seen")?,
            )?;
        }
        // Scans on different roots can overlap. B may start before A's
        // lookup, then retire the location after it has moved from A to B.
        let retirement = retirement.filter(|_| here);

        let moves = self.chronology.movements.entry(id).or_insert(Movement {
            remaining: epoch
                .checked_sub(u64::from(retired.is_some()))
                .ok_or_else(|| VoomError::database("invalid inventory hold epoch"))?,
            here,
            live: retired.is_none(),
            retirement,
            by: at.0,
            destination: None,
            paths: 0,
            offers: BTreeMap::new(),
            visits: Vec::new(),
        });
        let path_index = moves.paths;
        moves.paths += 1;
        if here && &address == path {
            moves.destination = Some(path_index);
        } else {
            moves.remaining = moves.remaining.checked_sub(1).ok_or_else(|| {
                VoomError::database("inventory holds require more moves than the location epoch")
            })?;
        }
        Ok(Delivery {
            id,
            size,
            path_index,
        })
    }

    // Keep a conditional first listing, including an empty full hold.
    // The entire batch must resume if another entry forces indexing.
    fn defer(&mut self, position: BatchPosition, newer: &Comparison) -> Result<(), VoomError> {
        #[cfg(test)]
        super::tests::INDEX_DEFERRALS.set(super::tests::INDEX_DEFERRALS.get() + 1);
        self.pending
            .entry(position)
            .or_default()
            .push(newer.clone());
        newer.first(self.holds.entry(newer.entry).or_default())
    }

    // Use the latest witness from either a start or an attributed
    // retirement, even when retries load older intervals last.
    fn immobile_through(&self, current: ScanSessionId) -> BTreeMap<FileLocationId, ScanSessionId> {
        let mut through = BTreeMap::new();
        for &id in &self.immobile_live {
            through.insert(id, current);
        }
        for (&(_, scan), &id) in &self.witnesses {
            let end = through.entry(id).or_insert(scan);
            *end = (*end).max(scan);
        }
        through
    }

    // Test a whole index boundary. Only feasibility may fail softly.
    // Starts, path evidence and each ID's fixed movement costs are shared.
    fn consistent(&self, current: ScanSessionId) -> Result<bool, VoomError> {
        #[cfg(test)]
        super::tests::INDEX_TRIALS.set(super::tests::INDEX_TRIALS.get() + 1);
        // An unmoved location has to remain on this root from
        // allocation through its last witness, even without a hold.
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for (&entry, holds) in &self.holds {
            groups.entry(holds.held()).or_default().push((entry, holds));
        }
        let through = self.immobile_through(current);
        for &id in through.keys() {
            groups.entry(Some(id)).or_default();
        }
        let minimum = groups.keys().flatten().next().copied();
        let mut allocated_by = current;
        let mut lookup_by = current;
        // Higher IDs can imply the presence of lower, unmoved occupants.
        // For each ID take the latest feasible first lookup. This leaves
        // the most freedom to every lower group.
        let mut known = BTreeMap::new();
        let mut excluded = BTreeSet::new();
        let mut marks = Vec::new();
        let mut last = BTreeMap::new();
        for &scan in &self.chronology.starts {
            // Retirements on other roots need structural verification
            // but cannot establish a visit here.
            let Some(start) = self.chronology.local.get(&scan) else {
                continue;
            };
            let mark = start.mark;
            marks.push((mark, scan));
            excluded.insert(scan);
            if let Some(id) = mark {
                last.insert(id, scan);
                record_allocation(&mut known, (scan, Visit::Lookup(0)), id);
            }
        }
        marks.sort_unstable();
        for (held, entries) in groups.into_iter().rev() {
            let Some(id) = held else {
                return Ok(entries.into_iter().all(|(entry, h)| {
                    h.empty
                        || h.options()
                            .any(|(at, first)| self.available(entry, h, at, first, &known))
                }));
            };
            while let Some(&(mark, scan)) = marks.last()
                && mark >= Some(id)
            {
                marks.pop();
                allocated_by = allocated_by.min(scan);
                excluded.remove(&scan);
            }
            // Allocation can follow a scan's own start. A later
            // excluding start needs a move to reach this root.
            if let Some(&end) = through.get(&id)
                && excluded
                    .range(..=end)
                    .next_back()
                    .is_some_and(|&s| s > allocated_by)
            {
                return Ok(false);
            }
            if entries.is_empty() {
                continue;
            }
            let mut moves = self
                .chronology
                .movements
                .get(&id)
                .ok_or_else(|| VoomError::database("missing inventory hold history"))?
                .clone();
            // Propagate the selected high lookups to lower holds. We
            // also know where an immobile ID was when a mark proved
            // its allocation, even after an unattributed retirement.
            moves.by = if moves.paths == 1 && moves.destination.is_some() && moves.remaining == 0 {
                allocated_by
            } else {
                lookup_by
            };
            for (entry, h) in entries {
                if !self.offer_path(entry, h, &known, &mut moves)? {
                    return Ok(false);
                }
            }
            let witness = if moves.here && moves.live {
                Some(current)
            } else if moves.here {
                moves.retirement.or_else(|| last.get(&id).copied())
            } else {
                None
            };
            let needs_bound = minimum.is_some_and(|other| other < id);
            let Some(first) = moves.latest_start(&excluded, witness, needs_bound)? else {
                return Ok(false);
            };
            if needs_bound {
                lookup_by = lookup_by.min(first.0);
                allocated_by = allocated_by.min(first.0);
                record_allocation(&mut known, first, id);
            }
        }
        Ok(true)
    }

    fn offer_path(
        &self,
        entry: InventoryEntryId,
        h: &Holds,
        known: &BTreeMap<Point, FileLocationId>,
        moves: &mut Movement,
    ) -> Result<bool, VoomError> {
        let delivery = h
            .delivery
            .as_ref()
            .ok_or_else(|| VoomError::database("missing inventory delivery"))?;
        let mut latest = None;
        for (at, first) in h.options() {
            if moves.retirement.is_some_and(|end| end <= at.0)
                || !self.available(entry, h, at, first, known)
            {
                continue;
            }
            moves
                .offers
                .entry(at)
                .or_default()
                .push(delivery.path_index);
            latest = latest.max(Some(at.0));
        }
        let Some(by) = latest else {
            return Ok(false);
        };
        moves.by = moves.by.min(by);
        Ok(true)
    }

    fn available(
        &self,
        entry: InventoryEntryId,
        h: &Holds,
        at: Point,
        first: Option<u64>,
        known: &BTreeMap<Point, FileLocationId>,
    ) -> bool {
        if at.1 == Visit::Omission && self.retirements.contains(&(entry, at.0)) {
            return h.held().is_none();
        }
        let allocated = known
            .range(..=at)
            .next_back()
            .map(|(_, id)| *id)
            .max(h.held());
        self.occupants(entry, at.0, h.live.map(|(id, _)| id))
            .all(|other| {
                Some(other) == h.held()
                    || Some(other) > allocated
                    || (h.held().is_none()
                        && first.is_some_and(|size| {
                            h.live == Some((other, size))
                                || self.witness_sizes.get(&other) == Some(&size)
                        }))
            })
    }
}

fn record_allocation(known: &mut BTreeMap<Point, FileLocationId>, at: Point, id: FileLocationId) {
    if known
        .range(..=at)
        .next_back()
        .is_some_and(|(_, &high)| high >= id)
    {
        return;
    }
    known.insert(at, id);
    while let Some((&later, _)) = known
        .range((std::ops::Bound::Excluded(at), std::ops::Bound::Unbounded))
        .next()
        .filter(|(_, high)| **high <= id)
    {
        known.remove(&later);
    }
}

struct Delivery {
    id: FileLocationId,
    size: u64,
    path_index: usize,
}

#[derive(Default)]
struct Holds {
    delivery: Option<Delivery>,
    live: Option<(FileLocationId, u64)>,
    empty: bool,
    first: Option<(Point, u64)>,
    lookups: Vec<Point>,
}

impl Holds {
    fn read(
        history: &mut History,
        row: &sqlx::sqlite::SqliteRow,
        source: &ScanSession,
        position: BatchPosition,
        path: &ProviderRelativeLocator,
        held: Option<FileLocationId>,
    ) -> Result<Self, VoomError> {
        let delivery = held
            .map(|id| history.hold(row, id, source.storage_root_id, path, position))
            .transpose()?;
        let live = if let Some(id) = super::optional_file_location_id(row, "live_id")?
            && checked_u64(row, "live_epoch")? == 0
        {
            // Verification clears the hold, but the live location still
            // constrains higher allocations through the current scan.
            history.immobile_live.insert(id);
            Some((id, required_version_size(row, "live_size")?))
        } else {
            None
        };
        Ok(Self {
            delivery,
            live,
            ..Self::default()
        })
    }

    fn held(&self) -> Option<FileLocationId> {
        self.delivery.as_ref().map(|d| d.id)
    }

    fn options(&self) -> impl Iterator<Item = (Point, Option<u64>)> + '_ {
        self.lookups
            .iter()
            .map(|&at| (at, None))
            .chain(self.first.map(|(at, size)| (at, Some(size))))
    }

    fn omit(&mut self, offers: &[ScanSessionId]) {
        self.lookups
            .extend(offers.iter().map(|&scan| (scan, Visit::Omission)));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Publication {
    Listing,
    Published,
    Unpublished,
    Unknown,
}

fn indexed_source(
    row: &sqlx::sqlite::SqliteRow,
    source: &ScanSession,
    observed: &super::ScanObservation,
    (missing, verified_at): (bool, Option<OffsetDateTime>),
    unchanged: Option<bool>,
    gap: &Gap,
    cleared: bool,
) -> Result<(bool, Publication), VoomError> {
    // An indexed source may be valid but supply no matching verification.
    // Only failures specific to the indexed explanation allow a fallback.
    let selected = matches!(source.scope, ScanScope::Verify(_));
    let publication = established_publication(row, source, observed)?;
    let verified = verified_at.is_some();
    let active = unchanged.is_none() && !missing;
    let supported = supports_discovery(row, observed, &source.scope, active, verified_at)?;
    if *gap == Gap::Definite && (verified || active) {
        return Err(VoomError::database("lost inventory absence"));
    }
    if missing && *gap == Gap::None {
        return Err(VoomError::database("inventory absence has no source"));
    }

    if (verified || selected) && publication == Some(false) {
        return Err(VoomError::database(
            "verification conflicts with established live version",
        ));
    }
    if active && !verified && publication == Some(true) {
        return Err(VoomError::database("missing full verification"));
    }
    let matches = supported && unchanged == Some(true);
    if unchanged.is_some() && !matches && verified {
        return Err(VoomError::database(
            "inventory verification contradicts its source",
        ));
    }
    // Selected verification must publish. A full observation may
    // have protected a replacement and cleared the earlier proof.
    if matches
        && *gap == Gap::None
        && !verified
        && !cleared
        && (selected || publication == Some(true))
    {
        return Err(VoomError::database("lost direct verification"));
    }
    let evidence = if source.scope == ScanScope::Inventory {
        Publication::Listing
    } else if selected || publication == Some(true) {
        Publication::Published
    } else if observed.evidence.is_none() || publication == Some(false) {
        Publication::Unpublished
    } else {
        Publication::Unknown
    };
    Ok((matches, evidence))
}

impl History {
    // Current progress has already passed the ledger check. Earlier
    // sightings have to establish their own source and batch position.
    fn source_session(
        &mut self,
        row: &sqlx::sqlite::SqliteRow,
        session: &ScanSession,
        missing: bool,
    ) -> Result<ScanSession, VoomError> {
        if ScanSessionId(checked_u64(row, "scan_session_id")?) == session.id {
            if missing {
                return Err(VoomError::database(
                    "current inventory entry marked missing",
                ));
            }
            return Ok(session.clone());
        }
        let earlier = prior_session(row, session)?;
        self.batches.include(row, &earlier)?;
        Ok(earlier)
    }

    // Both changed groups and newly omitted entries acquire holds at
    // completion. Even a moved location must have a readable version.
    fn prepare_hold(
        &mut self,
        row: &sqlx::sqlite::SqliteRow,
        entry: InventoryEntryId,
        changed: bool,
        omitted: bool,
    ) -> Result<(), VoomError> {
        if (changed || omitted)
            && let Some(id) = super::optional_file_location_id(row, "live_id")?
        {
            if checked_u64(row, "live_complete")? != 1 {
                return Err(VoomError::database(format!(
                    "invalid inventory hold address {id}"
                )));
            }
            required_version_size(row, "live_size")?;
        }
        if changed {
            self.changed.push(entry);
        }
        Ok(())
    }
}

fn validate_source(
    row: &sqlx::sqlite::SqliteRow,
    entry: InventoryEntryId,
    session: &ScanSession,
    next: Option<&Comparison>,
    proof: Option<voom_core::ScanObservationEvidence>,
    history: &mut History,
) -> Result<Option<Comparison>, VoomError> {
    let path = ProviderRelativeLocator::parse_database(
        "inventory entry",
        &string_column(row, "entry_locator")?,
    )?;
    let (missing, verified_at) = entry_state(row)?;
    let held = held_location(row, verified_at)?;
    let source = &history.source_session(row, session, missing)?;
    let id = source.id;
    let observed = super::decode_observation_row(row)?;
    let current = id == session.id;
    let changed = super::membership::changed(row, &observed, proof, current)?;
    // Only the latest sighting can be omitted by finish_in_tx.
    let omitted = next.is_none() && !current && !missing;
    history.prepare_hold(row, entry, current && changed, omitted)?;
    // Only a historical change can explain an existing hold. The
    // current one will replace the hold after this validation.
    let replaced = changed && !current;
    let position = (id, checked_u64(row, "batch_sequence")?);
    let verified = verified_at.is_some();
    let unchanged = next
        .map(|n| n.matches(entry, source, &observed))
        .transpose()?;
    if let Some(newer) = next
        && !verified
        && position < history.boundary
    {
        history.defer(position, newer)?;
        return Ok(None);
    }
    let mut holds = if next.is_none() {
        Holds::read(history, row, source, position, &path, held)?
    } else {
        history.holds.remove(&entry).unwrap_or_default()
    };
    // The predecessor was indexed. Keep alternatives already found in
    // later gaps, but the first-listing explanation no longer applies.
    holds.empty = false;
    holds.first = None;
    let lookup = match (missing, next.map(|n| n.origin)) {
        (true, _) => Omission::Required,
        (false, Some(Origin::Full)) => Omission::Optional,
        _ => Omission::None,
    };
    let newer = next.map_or(session.id, |n| n.newer);
    let (gap, offers) = history.gap(
        row,
        entry,
        (id, newer),
        next.is_none() && !missing,
        lookup,
        held,
    )?;
    let (matches, publication) = indexed_source(
        row,
        source,
        &observed,
        (missing, verified_at),
        unchanged,
        &gap,
        next.is_some_and(|n| n.cleared) || !holds.lookups.is_empty(),
    )?;
    history.marks.insert(id, source.location_high_watermark_id);
    let origin = if verified {
        if replaced {
            return Err(VoomError::database(
                "verification survived changed inventory membership",
            ));
        }
        if source.scope != ScanScope::Inventory {
            return Ok(None);
        }
        Origin::Verified
    } else {
        let follow = if missing {
            holds.omit(&offers);
            false
        } else if let Some(newer) = next {
            newer.inherits(&mut holds, &gap, &offers, matches, publication)
        } else {
            true
        };
        if follow && replaced {
            // Changed groups acquire the live address in the completion
            // writer, after the batch lookups and alongside omissions.
            holds.lookups.push((source.id, Visit::Omission));
        }
        history.holds.insert(entry, holds);
        if !follow || replaced {
            return Ok(None);
        }
        if source.scope == ScanScope::Inventory {
            Origin::Listing(position.1)
        } else {
            Origin::Full
        }
    };
    Comparison::previous(
        row,
        entry,
        source,
        observed,
        origin,
        source.scope == ScanScope::Full || next.is_some_and(|n| n.cleared),
        &mut history.holds,
    )
}

impl Comparison {
    fn previous(
        row: &sqlx::sqlite::SqliteRow,
        entry: InventoryEntryId,
        source: &ScanSession,
        mut observed: super::ScanObservation,
        origin: Origin,
        cleared: bool,
        holds: &mut BTreeMap<InventoryEntryId, Holds>,
    ) -> Result<Option<Self>, VoomError> {
        let previous = super::optional_scan_session_id(row, "previous_id")?;
        // Deferred predecessors need only the discovery fields.
        observed.evidence = None;
        let comparison = Comparison {
            entry,
            source: previous.unwrap_or(source.id),
            newer: source.id,
            epoch: source.root_epoch,
            listing: observed,
            origin,
            cleared,
        };
        if previous.is_none() {
            comparison.first(holds.entry(entry).or_default())?;
            return Ok(None);
        }
        Ok(Some(comparison))
    }

    fn inherits(
        &self,
        holds: &mut Holds,
        gap: &Gap,
        offers: &[ScanSessionId],
        matches: bool,
        publication: Publication,
    ) -> bool {
        let published = publication == Publication::Published;
        let can_clear = self.cleared
            && holds.held().is_none()
            && (published || publication == Publication::Unknown);
        if let Origin::Listing(sequence) = self.origin {
            let unchanged = matches && *gap != Gap::Definite;
            if unchanged && can_clear {
                holds.empty = true;
                return false;
            }
            // A direct unpublished predecessor has no verification to
            // retain. A possible unread gap can permit either outcome.
            if !unchanged
                || *gap != Gap::None
                || matches!(publication, Publication::Unpublished | Publication::Unknown)
            {
                holds.lookups.push((self.newer, Visit::Lookup(sequence)));
            }
            return unchanged && publication == Publication::Listing;
        }
        if *gap != Gap::None {
            holds.omit(offers);
            if *gap == Gap::Definite {
                return false;
            }
        }
        if can_clear {
            holds.empty = true;
            return false;
        }
        !published
    }
}

// Aggregate each start on one page, including walks reached only through
// a hold or through another walk's watermark.
const WATERMARK_PAGE: &str = "
    WITH totals AS MATERIALIZED (
        SELECT k.value AS id, count(l.id) AS actual, max(l.id) AS highest,
               count(l.id) FILTER (WHERE l.storage_root_id IS NOT walk.storage_root_id) AS wrong_root
        FROM json_each(?) k
        CROSS JOIN scan_sessions walk ON walk.id=k.value
        LEFT JOIN file_locations l ON l.retired_by_scan_session_id=k.value
        GROUP BY k.value
    )
    SELECT s.*, t.actual AS attributed_count, t.highest AS highest_retired, t.wrong_root,
           CASE WHEN s.owner_incarnation_id IS NULL OR c.node_id=s.owner_node_id
                THEN 1 ELSE 0 END AS owner_incarnation_valid,
           r.owner_node_id AS root_owner, r.root_epoch AS current_epoch,
           w.storage_root_id AS mark_root, w.provider_relative_locator AS mark_locator,
           w.epoch AS mark_epoch, w.retired_at AS retired,
           w.retired_by_scan_session_id AS retirement,
           EXISTS (SELECT 1 FROM scan_observations o
                   WHERE o.scan_session_id=w.retired_by_scan_session_id
                     AND o.provider_relative_locator=w.provider_relative_locator) AS seen
    FROM totals t CROSS JOIN scan_sessions s ON s.id=t.id
    LEFT JOIN node_incarnations c ON c.incarnation_id=s.owner_incarnation_id
    LEFT JOIN library_roots r ON r.id=s.storage_root_id
    LEFT JOIN file_locations w ON w.id=s.location_high_watermark_id
        AND w.address_state='rooted' AND w.legacy_kind IS NULL AND w.legacy_locator IS NULL
    ORDER BY s.id";

struct Start {
    started: bool,
    epoch: u64,
    mark: Option<FileLocationId>,
    retired: bool,
    retirement: Option<ScanSessionId>,
    full_completion: Option<OffsetDateTime>,
}

async fn validate_watermarks(
    tx: &mut StoreTx<'_>,
    current: &ScanSession,
    chronology: &mut Watermarks,
) -> Result<(), VoomError> {
    // Keep the primary reader's local starts, including those before
    // the proven boundary. Load each additional start only once.
    chronology.starts.extend(chronology.retiring.keys());
    let mut pending: Vec<_> = chronology
        .starts
        .iter()
        .copied()
        .filter(|id| !chronology.local.contains_key(id) && !chronology.foreign.contains_key(id))
        .collect();
    while !pending.is_empty() {
        let page = pending.split_off(pending.len().saturating_sub(256));
        for (walk, start) in chronology.read_page(tx, current, &page).await? {
            if let Some(id) = start.retirement
                && chronology.starts.insert(id)
            {
                pending.push(id);
            }
            if walk.storage_root_id == current.storage_root_id {
                chronology.local.insert(walk.id, start);
            } else {
                chronology
                    .foreign
                    .insert(walk.id, (walk.storage_root_id, start));
            }
        }
    }
    let mut roots = BTreeMap::<_, BTreeMap<_, _>>::new();
    for id in &chronology.starts {
        let (root, start) = if let Some(start) = chronology.local.get(id) {
            (current.storage_root_id, start)
        } else {
            let (root, start) = chronology
                .foreign
                .get(id)
                .ok_or_else(|| VoomError::database("missing inventory start"))?;
            (*root, start)
        };
        roots.entry(root).or_default().insert(*id, start);
    }
    for (scan, (root, retired)) in std::mem::take(&mut chronology.retiring) {
        let completion = roots
            .get(&root)
            .and_then(|starts| starts.get(&scan))
            .and_then(|start| start.full_completion);
        if completion != Some(retired) {
            return Err(VoomError::database(
                "invalid inventory retirement attribution",
            ));
        }
    }
    for starts in roots.values() {
        for (&id, start) in starts {
            if let Some(mark) = start.mark {
                chronology.last_start.insert(mark, id);
            }
        }
    }
    for starts in roots.values() {
        chronology.check_root(starts)?;
    }
    Ok(())
}

#[derive(Default)]
struct Watermarks {
    local: BTreeMap<ScanSessionId, Start>,
    foreign: BTreeMap<ScanSessionId, (StorageRootId, Start)>,
    starts: BTreeSet<ScanSessionId>,
    retiring: BTreeMap<ScanSessionId, (StorageRootId, OffsetDateTime)>,
    movements: BTreeMap<FileLocationId, Movement>,
    last_start: BTreeMap<FileLocationId, ScanSessionId>,
}

impl Watermarks {
    // Every address attributed to a walk must agree about its root and
    // completion time. Check those against the walk once all pages arrive.
    fn attribute(
        &mut self,
        scan: ScanSessionId,
        root: StorageRootId,
        retired: Option<OffsetDateTime>,
        seen: u64,
    ) -> Result<(), VoomError> {
        let at = retired.ok_or_else(|| VoomError::database("missing inventory retirement time"))?;
        if seen != 0
            || self
                .retiring
                .insert(scan, (root, at))
                .is_some_and(|prior| prior != (root, at))
        {
            return Err(VoomError::database("invalid inventory retirement"));
        }
        Ok(())
    }

    async fn read_page(
        &mut self,
        tx: &mut StoreTx<'_>,
        current: &ScanSession,
        page: &[ScanSessionId],
    ) -> Result<Vec<(ScanSession, Start)>, VoomError> {
        if page.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(WATERMARK_PAGE)
            .bind(super::serialize_json(page, "inventory starts")?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("read inventory watermarks", e))?;
        if rows.len() != page.len() {
            return Err(VoomError::database("missing inventory session"));
        }
        let mut checked = Vec::with_capacity(rows.len());
        for row in &rows {
            let walk = super::row_to_mutation_session(row)?;
            if walk.storage_root_id == current.storage_root_id && walk.id > current.id {
                return Err(VoomError::database("inventory start after active session"));
            }
            let start = self.read_start(row, &walk)?;
            checked.push((walk, start));
        }
        Ok(checked)
    }

    fn read_start(
        &mut self,
        row: &sqlx::sqlite::SqliteRow,
        walk: &ScanSession,
    ) -> Result<Start, VoomError> {
        super::validate_scan_session_integrity(walk, checked_u64(row, "attributed_count")?)?;
        let mark = walk.location_high_watermark_id;
        // Incarnation membership alone cannot bind a walk to a root.
        // Its owner is fixed after activation, but its epoch can advance.
        let owner = super::optional_u64_column(row, "root_owner")?.map(voom_core::NodeId);
        if owner != Some(walk.owner_node_id)
            || walk.root_epoch > checked_u64(row, "current_epoch")?
            || checked_u64(row, "wrong_root")? != 0
            || super::optional_file_location_id(row, "highest_retired")? > mark
        {
            return Err(VoomError::database("invalid inventory start binding"));
        }
        let retired = optional_timestamp_column(row, "retired")?;
        let retirement = super::optional_scan_session_id(row, "retirement")?;
        if mark.is_some() {
            ProviderRelativeLocator::parse_database(
                "inventory watermark",
                &string_column(row, "mark_locator")?,
            )?;
            let root = super::optional_u64_column(row, "mark_root")?.map(StorageRootId);
            if root != Some(walk.storage_root_id)
                || checked_u64(row, "mark_epoch")? < u64::from(retired.is_some())
            {
                return Err(VoomError::database("invalid inventory watermark"));
            }
        }
        if let Some(scan) = retirement {
            // A walk may retire its own mark. An earlier walk on this
            // same root would have removed the location before the start.
            if scan < walk.id {
                return Err(VoomError::database(
                    "invalid inventory watermark retirement",
                ));
            }
            self.attribute(
                scan,
                walk.storage_root_id,
                retired,
                checked_u64(row, "seen")?,
            )?;
        }
        Ok(Start {
            started: super::has_start_bindings(walk),
            epoch: walk.root_epoch,
            mark,
            retired: retired.is_some(),
            retirement,
            full_completion: walk.terminal_at.filter(|_| {
                walk.scope == ScanScope::Full && walk.status == super::ScanSessionStatus::Succeeded
            }),
        })
    }

    fn check_root(&self, starts: &BTreeMap<ScanSessionId, &Start>) -> Result<(), VoomError> {
        let Some((&last, _)) = starts.last_key_value() else {
            return Ok(());
        };
        let mut epoch = 0;
        // Increasing lower bounds with decreasing last proven live sessions.
        let mut live = Vec::new();
        for (&source, start) in starts {
            while live.last().is_some_and(|&(_, end)| end < source) {
                live.pop();
            }
            if !start.started || start.epoch < epoch || start.mark < live.last().map(|&(id, _)| id)
            {
                return Err(VoomError::database("inconsistent inventory start order"));
            }
            epoch = start.epoch;
            let Some(mark) = start.mark else {
                continue;
            };
            let end = if let Some(scan) = start.retirement {
                scan
            } else if start.retired {
                // Without an attributed retirement only a later start can
                // witness continued life.
                *self
                    .last_start
                    .get(&mark)
                    .ok_or_else(|| VoomError::database("missing inventory watermark witness"))?
            } else {
                last
            };
            while live.last().is_some_and(|&(_, until)| until <= end) {
                live.pop();
            }
            live.push((mark, end));
        }
        Ok(())
    }
}

impl SqliteScanSessionRepo {
    pub async fn inventory_page(
        &self,
        root: StorageRootId,
        after: Option<InventoryEntryId>,
        limit: u32,
    ) -> Result<Vec<InventoryEntry>, VoomError> {
        let mut tx =
            super::begin_read_only(&super::StorePool::wrap(&self.pool), "list inventory").await?;
        let entries = Self::inventory_page_in_tx(&mut tx, root, after, limit).await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("list inventory", e))?;
        Ok(entries)
    }

    pub(super) async fn inventory_page_in_tx(
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        after: Option<InventoryEntryId>,
        limit: u32,
    ) -> Result<Vec<InventoryEntry>, VoomError> {
        let sql = page_sql(&format!(
            "{SELECT_ENTRY} WHERE i.storage_root_id = ? AND i.id > ? ORDER BY i.id LIMIT ?"
        ));
        let rows = sqlx::query(&sql)
            .bind(i64_from_u64(root.0, "inventory root")?)
            .bind(i64_from_u64(
                after.map_or(0, |id| id.0),
                "inventory cursor",
            )?)
            .bind(i64::from(limit))
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("list inventory", e))?;
        let mut entries = Vec::with_capacity(rows.len());
        let mut page = PublicationPage::default();
        for row in &rows {
            entries.push(entry(tx, row, &mut page).await?.0);
        }
        Ok(entries)
    }

    /// The raw revision is a waiting key during a full walk, never proof
    /// of membership. Only the filtered entry can authorize selection.
    pub async fn inventory_selection_in_tx(
        tx: &mut StoreTx<'_>,
        id: InventoryEntryId,
    ) -> Result<(InventoryEntry, Option<ScanSessionId>), VoomError> {
        let not_found = || {
            VoomError::NotFound(format!(
                "inventory entry {id} not found. Run scan --root <id> --inventory-only and inventory list --root <id>"
            ))
        };
        let sql = page_sql(&format!("{SELECT_ENTRY} WHERE i.id = ?"));
        let row = sqlx::query(&sql)
            .bind(i64::try_from(id.0).map_err(|_| not_found())?)
            .fetch_optional(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("inspect inventory", e))?
            .ok_or_else(not_found)?;
        let (item, _) = entry(tx, &row, &mut PublicationPage::default()).await?;
        Ok((
            item,
            super::optional_scan_session_id(&row, "membership_session_id")?,
        ))
    }

    pub async fn inventory_target_in_tx(
        tx: &mut StoreTx<'_>,
        id: InventoryEntryId,
    ) -> Result<InventoryEntry, VoomError> {
        let (item, _) = Self::inventory_selection_in_tx(tx, id).await?;
        if item.membership_session_id.is_none() {
            return Err(VoomError::Conflict(format!(
                "inventory entry {id} is missing, stale or has no current group. Run scan --root {0} --inventory-only and inventory list --root {0}",
                item.storage_root_id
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
        let unchanged = if session.scope == ScanScope::Inventory {
            if !verified.is_empty() {
                return Err(VoomError::Conflict(
                    "inventory cannot publish verification".to_owned(),
                ));
            }
            unchanged_inventory_paths(tx, session, sequence).await?
        } else {
            Vec::new()
        };
        // An unchanged listing can retain the previous verification time, never renew it.
        // Keep the latest verified facts of pre-upgrade locations available unless
        // a sighting contradicts them. Withhold only the affected location, not its aliases.
        let sql = "WITH incoming AS (
            SELECT o.provider_relative_locator AS path, o.scan_session_id AS session_id,
                   i.verified_at, i.verified_session_id, i.withheld_location_id, l.id AS live_location,
                   o.provider_relative_locator IN (SELECT value FROM json_each(?1)) AS published,
                   o.provider_relative_locator IN (SELECT value FROM json_each(?2)) AS unchanged,
                   i.id IS NULL AND v.size_bytes = o.size_bytes AS legacy_match
            FROM scan_observations o
            LEFT JOIN inventory_entries i ON i.storage_root_id = ?3
                AND i.provider_relative_locator = o.provider_relative_locator
            LEFT JOIN file_locations l ON l.storage_root_id = ?3 AND l.address_state = 'rooted'
                AND l.provider_relative_locator = o.provider_relative_locator AND l.retired_at IS NULL
            LEFT JOIN file_versions v ON v.id = l.file_version_id
            WHERE o.scan_session_id = ?4 AND o.batch_sequence = ?5
        )
        INSERT INTO inventory_entries(storage_root_id, provider_relative_locator, last_session_id,
                                      verified_at, verified_session_id, withheld_location_id)
        SELECT ?3, path, session_id,
               CASE WHEN published THEN ?6 WHEN ?7 AND unchanged THEN verified_at END,
               CASE WHEN published THEN session_id WHEN ?7 AND unchanged THEN verified_session_id END,
               CASE WHEN published OR legacy_match THEN NULL
                    WHEN unchanged OR NOT ?7 THEN withheld_location_id ELSE live_location END
        FROM incoming WHERE true
        ON CONFLICT(storage_root_id, provider_relative_locator) DO UPDATE SET
            last_session_id = excluded.last_session_id, missing = 0,
            verified_session_id = excluded.verified_session_id,
            withheld_location_id = excluded.withheld_location_id, verified_at = excluded.verified_at";
        sqlx::query(sql)
            .bind(super::serialize_json(verified, "verified scan locators")?)
            .bind(super::serialize_json(
                &unchanged,
                "unchanged inventory locators",
            )?)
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

#[cfg(test)]
#[path = "inventory_test.rs"]
mod tests;
