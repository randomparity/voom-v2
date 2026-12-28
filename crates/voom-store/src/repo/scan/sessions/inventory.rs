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
use std::collections::BTreeMap;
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
    missing: bool,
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
        || (matches!(scope, ScanScope::Verify(_)) && !missing && verified_at.is_none())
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
    Ok(verified_at.is_some()
        && modified_at == prior.modified_at
        && proof.size_bytes == prior.size_bytes)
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
        let supported = supports_discovery(&row, &prior, &source.scope, missing, verified_at)?;
        let modified_at = timestamp_column(&row, "incoming_time")?;
        let size = checked_u64(&row, "incoming_size")?;
        let identity = string_column(&row, "incoming_identity")?;
        super::validate_provider_object_identity(&identity)?;
        if supported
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
    SELECT a.*, i.id AS incoming_ordinal, i.provider_relative_locator AS entry_locator,
           i.missing, i.verified_at, i.withheld_location_id,
           EXISTS (SELECT 1 FROM scan_observations later
               CROSS JOIN scan_sessions newer ON newer.id=later.scan_session_id
               WHERE later.provider_relative_locator=i.provider_relative_locator
                 AND later.scan_session_id>i.last_session_id
                 AND later.scan_session_id<=?2 AND newer.storage_root_id=?1) AS superseded
    FROM inventory_entries i
    LEFT JOIN scan_observations a ON a.scan_session_id=i.last_session_id
        AND a.provider_relative_locator=i.provider_relative_locator
    WHERE i.storage_root_id=?1 AND i.id>=?3
    ORDER BY i.id LIMIT ?4";

pub(super) async fn validate_completion(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
) -> Result<(), VoomError> {
    let sql = proof_sql(COMPLETION_SOURCES);
    let mut first = Some(i64::MIN);
    let mut seen = 0;
    let mut batches = BTreeMap::new();
    // An empty walk still has a start watermark.
    let mut earliest = session.id;
    let mut chronology = Watermarks::default();
    chronology.record(session);
    while let Some(cursor) = first {
        let rows = sqlx::query(&sql)
            .bind(i64_from_u64(session.storage_root_id.0, "inventory root")?)
            .bind(i64_from_u64(session.id.0, "inventory session")?)
            .bind(cursor)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("check inventory sources", e))?;
        for row in &rows {
            let entry = InventoryEntryId(checked_u64(row, "incoming_ordinal")?);
            first = i64_from_u64(entry.0, "inventory cursor")?.checked_add(1);
            ProviderRelativeLocator::parse_database(
                "inventory entry",
                &string_column(row, "entry_locator")?,
            )?;
            let (missing, verified_at) = entry_state(row)?;
            if super::optional_file_location_id(row, "withheld_location_id")?.is_some()
                && verified_at.is_some()
            {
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
                seen += 1;
                session
            } else {
                earlier = prior_session(row, session)?;
                let batch = validate_prior_batch(row, &earlier)?;
                batches.insert((id, batch.sequence), batch);
                earliest = earliest.min(id);
                chronology.record(&earlier);
                &earlier
            };
            let observed = super::decode_observation_row(row)?;
            supports_discovery(row, &observed, &source.scope, missing, verified_at)?;
        }
        if rows.is_empty() {
            break;
        }
    }
    if seen != session.observation_count {
        return Err(VoomError::database("incomplete inventory index"));
    }
    // Entry order can reverse batch order across pages. Compare each
    // distinct pair of consecutive references within the same session.
    let mut previous: Option<super::ScanBatchOutcome> = None;
    for batch in batches.into_values() {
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
    validate_watermarks(tx, session, earliest, chronology).await
}

// Read each directly referenced session once, independent of entry order.
// Seek by session ID rather than sorting all earlier starts on every page.
const WATERMARK_PAGE: &str = "
         WITH marks AS MATERIALIZED (
             SELECT s.id AS source_id, s.root_epoch AS source_epoch,
                    s.location_high_watermark_id AS mark,
                    s.retired_location_count AS source_retired_count,
                    w.provider_relative_locator AS mark_locator,
                    w.storage_root_id AS mark_root, w.address_state AS mark_state,
                    w.epoch AS mark_epoch, w.retired_at AS retired,
                    w.retired_by_scan_session_id AS retirement
             FROM scan_sessions s NOT INDEXED
             LEFT JOIN file_locations w ON w.id=s.location_high_watermark_id
             WHERE s.id BETWEEN ?1 AND ?2 AND s.storage_root_id=?3
               AND (s.id=?2 OR EXISTS (
                   SELECT 1 FROM inventory_entries i INDEXED BY inventory_by_observation
                   WHERE i.last_session_id=s.id AND i.storage_root_id=?3))
             ORDER BY s.id LIMIT ?4
         ), totals AS MATERIALIZED (
             SELECT k.id, count(l.id) AS actual, max(l.id) AS highest
             FROM (SELECT source_id AS id FROM marks
                   UNION SELECT retirement FROM marks WHERE retirement IS NOT NULL) k
             LEFT JOIN file_locations l ON l.retired_by_scan_session_id=k.id
             GROUP BY k.id
         )
         SELECT m.*, t.actual AS attributed_count, t.highest AS highest_retired,
                u.actual AS retiring_count, u.highest AS retiring_highest,
                EXISTS (SELECT 1 FROM scan_observations o
                        WHERE o.scan_session_id=m.retirement
                          AND o.provider_relative_locator=m.mark_locator) AS seen,
                r.*, c.node_id=r.owner_node_id AS owner_incarnation_valid
         FROM marks m JOIN totals t ON t.id=m.source_id
         LEFT JOIN scan_sessions r ON r.id=m.retirement
         LEFT JOIN totals u ON u.id=r.id
         LEFT JOIN node_incarnations c ON c.incarnation_id=r.owner_incarnation_id
         ORDER BY m.source_id";

async fn validate_watermarks(
    tx: &mut StoreTx<'_>,
    current: &ScanSession,
    earliest: ScanSessionId,
    mut chronology: Watermarks,
) -> Result<(), VoomError> {
    let mut first = i64_from_u64(earliest.0, "earliest inventory source")?;
    loop {
        let rows = sqlx::query(WATERMARK_PAGE)
            .bind(first)
            .bind(i64_from_u64(current.id.0, "inventory session")?)
            .bind(i64_from_u64(current.storage_root_id.0, "inventory root")?)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("read inventory watermarks", e))?;
        if rows.is_empty() {
            return Err(VoomError::database("missing inventory session"));
        }
        for row in &rows {
            let id = ScanSessionId(checked_u64(row, "source_id")?);
            chronology.check(row, id, current)?;
            if id == current.id {
                return Ok(());
            }
            first = i64_from_u64(id.0, "inventory source")? + 1;
        }
    }
}

#[derive(Default)]
struct Watermarks {
    epoch: u64,
    last_start: BTreeMap<FileLocationId, ScanSessionId>,
    // Increasing lower bounds with decreasing last proven live sessions.
    live: Vec<(FileLocationId, ScanSessionId)>,
}

impl Watermarks {
    fn record(&mut self, source: &ScanSession) {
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
            super::validate_scan_session_integrity(&walk, checked_u64(row, "retiring_count")?)?;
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
                || super::optional_file_location_id(row, "retiring_highest")?
                    > walk.location_high_watermark_id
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
