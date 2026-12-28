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
use std::collections::{BTreeMap, BTreeSet};
use time::OffsetDateTime;
use voom_core::{
    FileLocationId, InventoryEntryId, ProviderRelativeLocator, ScanScope, ScanSessionId,
    StorageRootId, VoomError,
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

fn entry(row: &sqlx::sqlite::SqliteRow) -> Result<InventoryEntry, VoomError> {
    let root = StorageRootId(checked_u64(row, "storage_root_id")?);
    if root.0 != checked_u64(row, "observed_root")? {
        return Err(VoomError::database(
            "inventory observation belongs to another root",
        ));
    }
    let (missing, verified_at) = entry_state(row)?;
    let verified_at = verified_at.map(iso8601).transpose()?;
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

/// A previous indexed sighting came from a started session. One active
/// session per root means that source has ended, possibly by interruption.
fn prior_session(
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
        || checked_u64(row, "superseded")? != 0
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
    let sequence = checked_u64(row, "batch_sequence")?;
    let batch = super::validate_batch_link(row, session.id, sequence)?;
    let count = batch.accepted_observation_count;
    let ordinal = checked_u64(row, "ordinal")?;
    let first = checked_u64(row, "first_ordinal")?;
    let last = checked_u64(row, "last_ordinal")?;
    let actual = checked_u64(row, "actual_count")?;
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
    let modified_at = parse_iso8601(&proof.modified_at)?;
    i64_from_u64(proof.size_bytes, "published inventory size")?;
    Ok(modified_at == prior.modified_at && proof.size_bytes == prior.size_bytes)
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
        let withheld = super::optional_file_location_id(&row, "withheld_location_id")?;
        if withheld.is_some() && verified_at.is_some() {
            return Err(VoomError::database(
                "verified inventory location is withheld",
            ));
        }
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

// The two projections supply only fixed SQL. Keep the batch position
// check shared and count each referenced batch once per page.
fn proof_sql(projection: &str) -> String {
    format!(
        "WITH prior AS MATERIALIZED ({projection}
         ), positions AS MATERIALIZED (
            SELECT k.scan_session_id, k.batch_sequence, count(*) AS actual_count,
                   min(n.ordinal) AS first_ordinal, max(n.ordinal) AS last_ordinal
            FROM (SELECT DISTINCT scan_session_id, batch_sequence FROM prior) k
            CROSS JOIN scan_observations n ON n.scan_session_id=k.scan_session_id
                AND n.batch_sequence=k.batch_sequence
            GROUP BY k.scan_session_id, k.batch_sequence
         )
         SELECT p.*, s.*, pos.actual_count, pos.first_ordinal, pos.last_ordinal,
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
         FROM prior p
         LEFT JOIN positions pos ON pos.scan_session_id=p.scan_session_id
             AND pos.batch_sequence=p.batch_sequence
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

// Page by entry ID, including an invalid first locator. Never let a
// dangling observation join hide an entry that finish_in_tx will touch.
const COMPLETION_SOURCES: &str = "
    WITH page AS (
        SELECT id, last_session_id AS source_id
        FROM inventory_entries
        WHERE ?5 IS NULL AND storage_root_id=?1 AND id>=?3
        ORDER BY id LIMIT ?4
    ), sources AS MATERIALIZED (
        SELECT * FROM page
        UNION ALL
        SELECT json_extract(value,'$.entry'), json_extract(value,'$.source')
        FROM json_each(?5)
    )
    SELECT a.*, i.id AS incoming_ordinal, i.withheld_location_id,
           i.provider_relative_locator AS entry_locator, i.missing, i.verified_at,
           h.address_state AS held_state, h.storage_root_id AS held_root,
           h.provider_relative_locator AS held_locator, h.epoch AS held_epoch,
           h.retired_at AS held_retired, h.retired_by_scan_session_id AS held_retirement,
           hv.size_bytes AS held_size, live.id AS live_id, live.epoch AS live_epoch,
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
    LEFT JOIN file_locations h ON h.id=i.withheld_location_id
    LEFT JOIN file_versions hv ON hv.id=h.file_version_id
    LEFT JOIN file_locations live ON live.storage_root_id=i.storage_root_id
        AND live.provider_relative_locator=i.provider_relative_locator
        AND live.address_state='rooted' AND live.retired_at IS NULL
    LEFT JOIN file_versions v ON v.id=live.file_version_id";

#[derive(Serialize)]
struct Comparison {
    entry: InventoryEntryId,
    source: ScanSessionId,
    #[serde(skip)]
    newer: ScanSessionId,
    #[serde(skip)]
    epoch: u64,
    #[serde(skip)]
    // A full sighting can carry a hold without retaining verification.
    listing: Option<super::ScanObservation>,
    #[serde(skip)]
    cleared: bool,
}

impl Comparison {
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
        Ok(self.listing.as_ref().is_some_and(|listing| {
            self.epoch == source.root_epoch
                && listing.size_bytes == observed.size_bytes
                && listing.modified_at == observed.modified_at
                && listing.provider_object_identity == observed.provider_object_identity
        }))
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

pub(super) async fn validate_completion(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
) -> Result<(), VoomError> {
    let boundary = indexed_from(tx, session.storage_root_id).await?;
    let mut history = History {
        boundary,
        starts: BTreeMap::new(),
        witnesses: BTreeMap::new(),
        oldest: session.id,
        batches: BTreeMap::new(),
        full: BTreeSet::new(),
        inventories: BTreeSet::new(),
        retirements: BTreeSet::new(),
        chronology: Watermarks::default(),
    };
    history.chronology.record(session);
    let sql = proof_sql(COMPLETION_SOURCES);
    let mut first = Some(i64::MIN);
    let mut seen = 0;
    let mut comparisons: Vec<Comparison> = Vec::new();
    while first.is_some() || !comparisons.is_empty() {
        let entries = comparisons.is_empty();
        let requested = (!entries)
            .then(|| super::serialize_json(&comparisons, "inventory comparisons"))
            .transpose()?;
        let rows = sqlx::query(&sql)
            .bind(i64_from_u64(session.storage_root_id.0, "inventory root")?)
            .bind(i64_from_u64(session.id.0, "inventory session")?)
            .bind(first)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .bind(requested)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("check inventory entries", e))?;
        if !entries && rows.len() != comparisons.len() {
            return Err(VoomError::database("missing inventory comparison"));
        }
        if rows.is_empty() {
            break;
        }
        history.include_walks(tx, session, &rows).await?;
        let mut next = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let entry = InventoryEntryId(checked_u64(row, "incoming_ordinal")?);
            if entries {
                first = i64_from_u64(entry.0, "inventory cursor")?.checked_add(1);
                if ScanSessionId(checked_u64(row, "scan_session_id")?) == session.id {
                    seen += 1;
                }
            }
            if let Some(comparison) =
                validate_source(row, entry, session, comparisons.get(index), &mut history)?
            {
                next.push(comparison);
            }
        }
        comparisons = next;
    }
    history.check_holds()?;
    if seen != session.observation_count {
        return Err(VoomError::database("incomplete inventory index"));
    }
    // Entry order can reverse batch order across pages. Compare each
    // distinct pair of consecutive references within the same session.
    let mut previous: Option<super::ScanBatchOutcome> = None;
    for batch in history.batches.into_values() {
        if let Some(prior) = &previous
            && prior.scan_session_id == batch.scan_session_id
            && !valid_batch_gap(
                prior,
                batch.sequence,
                batch.cumulative_observation_count - batch.accepted_observation_count,
            )
        {
            return Err(super::invalid_batch_link(
                batch.scan_session_id,
                batch.sequence,
            ));
        }
        previous = Some(batch);
    }
    validate_watermarks(tx, session, history.chronology).await
}

// A successful inventory cannot skip unread paths. A full walk can,
// unless a location at this address was actually retired by the walk.
struct History {
    boundary: (ScanSessionId, u64),
    oldest: ScanSessionId,
    starts: BTreeMap<ScanSessionId, Start>,
    batches: BTreeMap<(ScanSessionId, u64), super::ScanBatchOutcome>,
    full: BTreeSet<ScanSessionId>,
    inventories: BTreeSet<ScanSessionId>,
    retirements: BTreeSet<(InventoryEntryId, ScanSessionId)>,
    witnesses: BTreeMap<(InventoryEntryId, ScanSessionId), Delivery>,
    chronology: Watermarks,
}

struct Start {
    mark: Option<FileLocationId>,
    holds: Vec<Acquisition>,
}

// Check at the last start through which this ID is known to stay on the root.
struct Acquisition {
    id: FileLocationId,
    first: ScanSessionId,
    last: ScanSessionId,
    conflicting: Option<FileLocationId>,
}

impl History {
    fn check_holds(&self) -> Result<(), VoomError> {
        // Keep the last start excluding each ID. A lower mark supersedes
        // every higher one, so the remaining starts are in time order too.
        let mut exclusions = BTreeMap::new();
        for (&scan, start) in &self.starts {
            while exclusions
                .last_key_value()
                .is_some_and(|(&mark, _)| mark >= start.mark)
            {
                exclusions.pop_last();
            }
            exclusions.insert(start.mark, scan);
            for hold in &start.holds {
                let Some((_, &excluded)) = exclusions.range(..Some(hold.id)).next_back() else {
                    continue;
                };
                if excluded <= hold.first {
                    continue;
                }
                if excluded > hold.last {
                    return Err(VoomError::database("inventory hold predates delivery"));
                }
                // Delivery can occur during the excluding scan. Only a
                // successful full walk can precede the final candidate.
                let first = self
                    .full
                    .range(excluded..hold.last)
                    .next()
                    .unwrap_or(&hold.last);
                let candidate = self
                    .starts
                    .get(first)
                    .ok_or_else(|| VoomError::database("missing inventory omission start"))?;
                if let Some(other) = hold.conflicting
                    && Some(other) <= candidate.mark
                {
                    return Err(VoomError::database(
                        "inventory hold conflicts at first possible omission",
                    ));
                }
            }
        }
        Ok(())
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
            oldest = oldest.min(source);
        }
        // Extend backwards. Include interrupted starts as delivery bounds,
        // but only a successful walk can have committed an omission.
        let from = i64_from_u64(oldest.0, "oldest inventory sighting")?;
        let mut through = i64_from_u64(self.oldest.0, "inventory walk cursor")?
            - i64::from(!self.starts.is_empty());
        while from <= through {
            let rows = sqlx::query(
                "SELECT s.*, c.node_id=s.owner_node_id AS owner_incarnation_valid,
                        i.id AS witnessed_entry, v.size_bytes AS witnessed_size
                 FROM scan_sessions s NOT INDEXED
                 LEFT JOIN node_incarnations c ON c.incarnation_id=s.owner_incarnation_id
                 LEFT JOIN file_locations w ON w.id=s.location_high_watermark_id
                   AND w.retired_at IS NOT NULL AND w.epoch=1
                 LEFT JOIN inventory_entries i ON i.storage_root_id=s.storage_root_id
                   AND i.provider_relative_locator=w.provider_relative_locator
                 LEFT JOIN file_versions v ON v.id=w.file_version_id
                 WHERE s.id>=? AND s.id<=? AND s.storage_root_id=?
                   AND s.started_at IS NOT NULL
                 ORDER BY s.id DESC LIMIT ?",
            )
            .bind(from)
            .bind(through)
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
                through = i64_from_u64(walk.id.0, "inventory walk cursor")? - 1;
                let mark = walk.location_high_watermark_id;
                // The start proves this unmoved ID was still live even
                // when its later retirement names no scan.
                if let Some(entry) = super::optional_u64_column(row, "witnessed_entry")?
                    && let Some(id) = mark
                {
                    self.witnesses.insert(
                        (InventoryEntryId(entry), walk.id),
                        Delivery {
                            id,
                            size: checked_u64(row, "witnessed_size")?,
                        },
                    );
                }
                self.starts.insert(
                    walk.id,
                    Start {
                        mark,
                        holds: Vec::new(),
                    },
                );
                self.chronology.record(&walk);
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
            self.include_retirements(tx, current.storage_root_id, oldest)
                .await?;
            self.oldest = oldest;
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
                        l.address_state, i.id AS entry_id, s.terminal_at, v.size_bytes,
                        EXISTS (SELECT 1 FROM scan_observations o
                                WHERE o.scan_session_id=s.id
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
                 LEFT JOIN scan_sessions s ON s.id=l.retired_by_scan_session_id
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
                // Watermarks also checks the count and highest retired ID
                // for each of these full walks, across all locations.
                if !self.full.contains(&scan)
                    || checked_u64(row, "seen")? != 0
                    || checked_u64(row, "epoch")? == 0
                    || string_column(row, "address_state")? != "rooted"
                    || timestamp_column(row, "retired_at")? != timestamp_column(row, "terminal_at")?
                {
                    return Err(VoomError::database("invalid inventory retirement"));
                }
                let key = (InventoryEntryId(checked_u64(row, "entry_id")?), scan);
                self.retirements.insert(key);
                if checked_u64(row, "epoch")? == 1 {
                    self.witnesses.insert(
                        key,
                        Delivery {
                            id: FileLocationId(checked_u64(row, "id")?),
                            size: checked_u64(row, "size_bytes")?,
                        },
                    );
                }
            }
        }
    }

    fn gap(&self, entry: InventoryEntryId, source: ScanSessionId, newer: ScanSessionId) -> Gap {
        use std::ops::Bound::Excluded;
        if source == newer {
            return Gap::default();
        }
        let gap = (Excluded(source), Excluded(newer));
        let at_address = (Excluded((entry, source)), Excluded((entry, newer)));
        let inventory = self.inventories.range(gap).next().copied();
        let retirement = self.retirements.range(at_address).next().map(|&(_, id)| id);
        let definite = inventory.into_iter().chain(retirement).min();
        let mut full = self.full.range(gap);
        let last = definite.or_else(|| full.clone().next_back().copied());
        let first = full.next().copied().into_iter().chain(inventory).min();
        Gap {
            omissions: first.zip(last),
            definite: definite.is_some(),
        }
    }
}

#[derive(Default)]
struct Gap {
    // Unread full walks can delay the first omission, but a completed
    // inventory or attributed retirement ends that uncertainty.
    omissions: Option<(ScanSessionId, ScanSessionId)>,
    definite: bool,
}

struct Delivery {
    id: FileLocationId,
    size: u64,
}

struct Hold {
    entry: InventoryEntryId,
    held: Option<FileLocationId>,
    held_size: Option<u64>,
    live_through: Option<ScanSessionId>,
    retirement: Option<ScanSessionId>,
    unmoved: Option<Delivery>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Publication {
    Listing,
    Published,
    Protected,
    Unknown,
}

impl Hold {
    // Return true only when we still need the preceding observation.
    fn inherited(
        &self,
        history: &mut History,
        next: Option<&Comparison>,
        gap: &Gap,
        matches: bool,
        publication: Publication,
    ) -> Result<bool, VoomError> {
        let Some(newer) = next else {
            return Ok(true);
        };
        let can_clear = newer.cleared
            && self.held.is_none()
            && matches!(publication, Publication::Published | Publication::Unknown);
        if newer.listing.is_some() {
            let acquire = self.possible(history, (newer.newer, newer.newer), None)?;
            // Reappearance, changed facts and an unpublished direct
            // predecessor all require a fresh address lookup.
            if !matches || gap.definite || (gap.omissions.is_some() && acquire) {
                require_hold(acquire)?;
                return Ok(false);
            }
            if publication != Publication::Listing {
                require_hold(can_clear || (publication != Publication::Published && acquire))?;
                return Ok(false);
            }
        } else if let Some(window) = gap.omissions {
            // An unpublished full sighting can carry a first omission's
            // hold even after retirement and replacement.
            let possible = self.possible(history, window, None)?;
            if possible || gap.definite {
                require_hold(possible)?;
                return Ok(false);
            }
        }
        if can_clear {
            return Ok(false);
        }
        require_hold(publication != Publication::Published)?;
        Ok(true)
    }

    fn read(
        row: &sqlx::sqlite::SqliteRow,
        root: StorageRootId,
        entry: InventoryEntryId,
        path: &ProviderRelativeLocator,
        history: &History,
    ) -> Result<Self, VoomError> {
        let live = super::optional_file_location_id(row, "live_id")?;
        let unmoved = if let Some(id) = live
            && checked_u64(row, "live_epoch")? == 0
        {
            Some(Delivery {
                id,
                size: checked_u64(row, "live_size")?,
            })
        } else {
            None
        };
        let held = super::optional_file_location_id(row, "withheld_location_id")?;
        let retirement = super::optional_scan_session_id(row, "held_retirement")?;
        let (held_size, live_through) = if let Some(id) = held {
            let address = ProviderRelativeLocator::parse_database(
                "held location",
                &string_column(row, "held_locator")?,
            )?;
            let same_root = StorageRootId(checked_u64(row, "held_root")?) == root;
            let moved = !same_root || &address != path;
            let epoch = checked_u64(row, "held_epoch")?;
            let retired = optional_timestamp_column(row, "held_retired")?.is_some();
            if string_column(row, "held_state")? != "rooted"
                || epoch < u64::from(moved) + u64::from(retired)
                || (retirement.is_some() && !retired)
            {
                return Err(VoomError::database("invalid inventory hold address"));
            }
            // Leaving the root and returning would require two moves.
            let through = if !same_root || epoch - u64::from(retired) >= 2 {
                None
            } else if retired {
                retirement.or_else(|| history.chronology.last_start.get(&id).copied())
            } else {
                history.starts.last_key_value().map(|(&scan, _)| scan)
            };
            (Some(checked_u64(row, "held_size")?), through)
        } else {
            (None, None)
        };
        Ok(Self {
            entry,
            held,
            held_size,
            live_through,
            retirement,
            unmoved,
        })
    }

    // The writer reads the live address at acceptance or first omission.
    // Matching size is an exception only when no index entry existed.
    fn possible(
        &self,
        history: &mut History,
        (first, last): (ScanSessionId, ScanSessionId),
        first_size: Option<u64>,
    ) -> Result<bool, VoomError> {
        use std::ops::Bound::{Excluded, Unbounded};
        if first_size.is_some() && first_size == self.held_size {
            return Ok(false);
        }
        // Retirement and reconciliation share the writer lock. The
        // retiring omission could only have acquired an empty address.
        // A nonempty hold would need an earlier possible full omission.
        let retiring = history.retirements.contains(&(self.entry, last));
        if retiring && self.held.is_none() {
            return Ok(true);
        }
        // A moved alias can itself retire before the final candidate.
        let last = if let Some(end) = self
            .retirement
            .filter(|&end| end <= last)
            .or(retiring.then_some(last))
        {
            if end <= first {
                return Ok(false);
            }
            let Some(&earlier) = history.full.range(first..end).next_back() else {
                return Ok(false);
            };
            earlier
        } else {
            last
        };
        let start = history
            .starts
            .get(&first)
            .ok_or_else(|| VoomError::database("missing inventory acquisition start"))?;
        // A later direct start or attributed retirement can witness
        // the previous delivery. Only look beyond the acquisition.
        let retired = history
            .witnesses
            .range((Excluded((self.entry, last)), Unbounded))
            .next()
            .and_then(|(&(entry, _), delivery)| (entry == self.entry).then_some(delivery));
        // If an intervening start rules out this first walk, the same
        // address evidence constrains every later possible omission.
        let mut conflicting: Option<FileLocationId> = None;
        for delivery in self.unmoved.iter().chain(retired) {
            if Some(delivery.id) <= start.mark {
                let expected = (first_size != Some(delivery.size)).then_some(delivery.id);
                if self.held != expected {
                    return Ok(false);
                }
            } else if self.held != Some(delivery.id) {
                conflicting = Some(conflicting.map_or(delivery.id, |id| id.min(delivery.id)));
            }
        }
        if let (Some(id), Some(end)) = (self.held, self.live_through)
            && end > first
        {
            history
                .starts
                .get_mut(&end)
                .ok_or_else(|| VoomError::database("missing held location witness"))?
                .holds
                .push(Acquisition {
                    id,
                    first,
                    last,
                    conflicting,
                });
        }
        Ok(true)
    }

    fn initial(
        &self,
        history: &mut History,
        id: ScanSessionId,
        listing: Option<&super::ScanObservation>,
    ) -> Result<bool, VoomError> {
        match listing {
            Some(file) => self.possible(history, (id, id), Some(file.size_bytes)),
            None => Ok(self.held.is_none()),
        }
    }

    // A later delivery alone tells us nothing about earlier publication.
    fn publication(
        &self,
        row: &sqlx::sqlite::SqliteRow,
        source: &ScanSession,
        observed: &super::ScanObservation,
    ) -> Result<Publication, VoomError> {
        if source.scope == ScanScope::Inventory {
            return Ok(Publication::Listing);
        }
        let Some(evidence) = &observed.evidence else {
            return Ok(Publication::Protected);
        };
        if let Some(live) = &self.unmoved
            && Some(live.id) <= source.location_high_watermark_id
        {
            let hash = string_column(row, "live_hash")?;
            if evidence.size_bytes != live.size || evidence.content_hash != hash {
                return Ok(Publication::Protected);
            }
            return Ok(Publication::Published);
        }
        if matches!(source.scope, ScanScope::Verify(_)) {
            return Ok(Publication::Published);
        }
        Ok(Publication::Unknown)
    }
}

fn validate_source(
    row: &sqlx::sqlite::SqliteRow,
    entry: InventoryEntryId,
    session: &ScanSession,
    next: Option<&Comparison>,
    history: &mut History,
) -> Result<Option<Comparison>, VoomError> {
    let path = ProviderRelativeLocator::parse_database(
        "inventory entry",
        &string_column(row, "entry_locator")?,
    )?;
    let (missing, verified_at) = entry_state(row)?;
    let hold = Hold::read(row, session.storage_root_id, entry, &path, history)?;
    if hold.held.is_some() && verified_at.is_some() {
        return Err(VoomError::database(
            "verified inventory location is withheld",
        ));
    }
    let id = ScanSessionId(checked_u64(row, "scan_session_id")?);
    let earlier;
    let source = if id == session.id {
        if missing {
            return Err(VoomError::database(
                "current inventory entry marked missing",
            ));
        }
        session
    } else {
        earlier = prior_session(row, session)?;
        let batch = validate_prior_batch(row, &earlier)?;
        history.batches.insert((id, batch.sequence), batch);
        &earlier
    };
    let observed = super::decode_observation_row(row)?;
    let verified = verified_at.is_some();
    let unchanged = next
        .map(|n| n.matches(entry, source, &observed))
        .transpose()?
        .unwrap_or(false);
    let gap = history.gap(entry, id, next.map_or(session.id, |n| n.newer));
    if gap.definite && (verified || (next.is_none() && !missing)) {
        return Err(VoomError::database("lost inventory absence"));
    }
    if let Some(newer) = next
        && !verified
        && (id, checked_u64(row, "batch_sequence")?) < history.boundary
    {
        // A full observation before the proven boundary might predate
        // indexing. Try the first-listing rule as well as the indexed one.
        if hold.initial(history, newer.newer, newer.listing.as_ref())? {
            return Ok(None);
        }
    }
    history.chronology.record(source);
    let supported = supports_discovery(
        row,
        &observed,
        &source.scope,
        next.is_none() && !missing,
        verified_at,
    )?;
    let publication = hold.publication(row, source, &observed)?;
    let selected = matches!(source.scope, ScanScope::Verify(_));
    if (verified || selected) && publication == Publication::Protected {
        return Err(VoomError::database(
            "verification conflicts with established live version",
        ));
    }
    if next.is_none() && !missing && !verified && publication == Publication::Published {
        return Err(VoomError::database("missing full verification"));
    }
    if missing {
        let Some(window) = gap.omissions else {
            return Err(VoomError::database("inventory absence has no source"));
        };
        require_hold(hold.possible(history, window, None)?)?;
        return Ok(None);
    }
    let matches = supported && unchanged;
    if verified {
        if next.is_some() && !matches {
            return Err(VoomError::database(
                "inventory verification contradicts its source",
            ));
        }
        if source.scope != ScanScope::Inventory {
            return Ok(None);
        }
    } else if !hold.inherited(history, next, &gap, matches, publication)? {
        return Ok(None);
    }
    let listing = (source.scope == ScanScope::Inventory).then_some(observed);
    let Some(previous) = super::optional_scan_session_id(row, "previous_id")? else {
        if verified {
            return Err(VoomError::database("unsupported initial verification"));
        }
        require_hold(hold.initial(history, id, listing.as_ref())?)?;
        return Ok(None);
    };
    Ok(Some(Comparison {
        entry,
        source: previous,
        newer: id,
        epoch: source.root_epoch,
        listing,
        cleared: next.is_some_and(|n| n.cleared) || source.scope == ScanScope::Full,
    }))
}

fn require_hold(possible: bool) -> Result<(), VoomError> {
    if possible {
        Ok(())
    } else {
        Err(VoomError::database("impossible inventory location hold"))
    }
}

// Check the distinct sightings and omission walks together in start order.
const WATERMARK_PAGE: &str = "
         WITH marks AS MATERIALIZED (
             SELECT s.id AS source_id, s.root_epoch AS source_epoch,
                    s.location_high_watermark_id AS mark,
                    s.retired_location_count AS source_retired_count,
                    w.provider_relative_locator AS mark_locator,
                    w.storage_root_id AS mark_root, w.address_state AS mark_state,
                    w.epoch AS mark_epoch, w.retired_at AS retired,
                    w.retired_by_scan_session_id AS retirement
             FROM json_each(?) ids CROSS JOIN scan_sessions s ON s.id=ids.value
             LEFT JOIN file_locations w ON w.id=s.location_high_watermark_id
         ), totals AS MATERIALIZED (
             SELECT m.source_id AS id, count(l.id) AS actual, max(l.id) AS highest
             FROM marks m
             LEFT JOIN file_locations l ON l.retired_by_scan_session_id=m.source_id
             GROUP BY m.source_id
         )
         SELECT m.*, t.actual AS attributed_count, t.highest AS highest_retired,
                EXISTS (SELECT 1 FROM scan_observations o
                        WHERE o.scan_session_id=m.retirement
                          AND o.provider_relative_locator=m.mark_locator) AS seen,
                r.*, c.node_id=r.owner_node_id AS owner_incarnation_valid
         FROM marks m JOIN totals t ON t.id=m.source_id
         LEFT JOIN scan_sessions r ON r.id=m.retirement
         LEFT JOIN node_incarnations c ON c.incarnation_id=r.owner_incarnation_id
         ORDER BY m.source_id";

async fn validate_watermarks(
    tx: &mut StoreTx<'_>,
    current: &ScanSession,
    mut chronology: Watermarks,
) -> Result<(), VoomError> {
    let mut starts = std::mem::take(&mut chronology.starts).into_iter();
    while starts.len() > 0 {
        let page: Vec<_> = starts.by_ref().take(256).collect();
        let rows = sqlx::query(WATERMARK_PAGE)
            .bind(super::serialize_json(&page, "inventory starts")?)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("read inventory watermarks", e))?;
        if rows.len() != page.len() {
            return Err(VoomError::database("missing inventory session"));
        }
        for row in &rows {
            let id = ScanSessionId(checked_u64(row, "source_id")?);
            chronology.check(row, id, current)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Watermarks {
    starts: BTreeSet<ScanSessionId>,
    epoch: u64,
    last_start: BTreeMap<FileLocationId, ScanSessionId>,
    // Increasing lower bounds with decreasing last proven live sessions.
    live: Vec<(FileLocationId, ScanSessionId)>,
}

impl Watermarks {
    fn record(&mut self, source: &ScanSession) {
        self.starts.insert(source.id);
        if let Some(mark) = source.location_high_watermark_id {
            let last = self.last_start.entry(mark).or_insert(source.id);
            *last = (*last).max(source.id);
        }
    }

    fn check(
        &mut self,
        row: &sqlx::sqlite::SqliteRow,
        source: ScanSessionId,
        current: &ScanSession,
    ) -> Result<(), VoomError> {
        // A scan's own retirements take effect after its start. Session IDs
        // order starts even with tied timestamps.
        while self.live.last().is_some_and(|&(_, end)| end < source) {
            self.live.pop();
        }
        let epoch = checked_u64(row, "source_epoch")?;
        let mark = super::optional_file_location_id(row, "mark")?;
        if super::optional_file_location_id(row, "highest_retired")? > mark
            || checked_u64(row, "source_retired_count")? != checked_u64(row, "attributed_count")?
        {
            return Err(VoomError::database(
                "inconsistent inventory source retirements",
            ));
        }
        if epoch < self.epoch || mark < self.live.last().map(|&(id, _)| id) {
            return Err(VoomError::database("inconsistent inventory start order"));
        }
        self.epoch = epoch;
        let Some(mark) = mark else {
            return Ok(());
        };
        ProviderRelativeLocator::parse_database(
            "inventory watermark",
            &string_column(row, "mark_locator")?,
        )?;
        let retired = optional_timestamp_column(row, "retired")?;
        if StorageRootId(checked_u64(row, "mark_root")?) != current.storage_root_id
            || string_column(row, "mark_state")? != "rooted"
            || checked_u64(row, "mark_epoch")? < u64::from(retired.is_some())
        {
            return Err(VoomError::database("invalid inventory watermark"));
        }
        let end = if let Some(id) = super::optional_scan_session_id(row, "retirement")? {
            let walk = super::row_to_mutation_session(row)?;
            // Every valid retirement is a started scan in this same
            // interval. Its own source row checks count and maximum once,
            // even when many pages of starts reference the same retirement.
            if checked_u64(row, "seen")? != 0
                || id < source
                || id >= current.id
                || walk.storage_root_id != current.storage_root_id
                || walk.owner_node_id != current.owner_node_id
                || walk.root_epoch < epoch
                || walk.root_epoch > current.root_epoch
                || walk.scope != ScanScope::Full
                || walk.status != super::ScanSessionStatus::Succeeded
                || walk.terminal_at != retired
            {
                return Err(VoomError::database(
                    "invalid inventory watermark retirement",
                ));
            }
            id
        } else if retired.is_some() {
            // A later direct start proves continued life even when the
            // retirement itself has no scan attribution.
            *self
                .last_start
                .get(&mark)
                .ok_or_else(|| VoomError::database("missing inventory watermark witness"))?
        } else {
            current.id
        };
        // The new mark is at least as high as every surviving bound.
        // Keep older marks only if they outlive it.
        while self.live.last().is_some_and(|&(_, until)| until <= end) {
            self.live.pop();
        }
        self.live.push((mark, end));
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
                   i.verified_at, i.withheld_location_id, l.id AS live_location,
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
