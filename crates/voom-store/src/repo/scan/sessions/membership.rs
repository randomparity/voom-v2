//! Inventory groups become current together at completion (ADR 0188).
use super::{
    ScanSession, SqliteScanSessionRepo, checked_u64, i64_from_u64, iso8601,
    optional_scan_session_id, optional_u64_column, parse_iso8601, serialize_json, string_column,
};
use crate::StoreTx;
use sqlx::{Row, sqlite::SqliteRow};
use std::collections::BTreeSet;
use voom_core::{
    InventoryEntryId, InventoryGroup, InventoryMember, ProviderRelativeLocator,
    ScanObservationEvidence, ScanScope, ScanSessionId, ScanSessionStatus, VoomError,
};

impl SqliteScanSessionRepo {
    /// Stage 1–256 nonempty groups. The caller authorizes delivery and owns
    /// the outer transaction, which can still commit after a rejected page.
    pub async fn stage_inventory_groups_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: ScanSessionId,
        groups: &[InventoryGroup],
    ) -> Result<(), VoomError> {
        let session = self
            .mutation_session_in_tx(tx, id)
            .await?
            .ok_or_else(mismatch)?;
        if !grouped(tx, &session).await?
            || session.status != ScanSessionStatus::Running
            || !(1..=256).contains(&groups.len())
        {
            return Err(VoomError::Conflict(
                "expected a bounded page for a running grouped inventory".to_owned(),
            ));
        }

        let mut page = crate::tx::begin_savepoint(tx, "inventory group page").await?;
        for group in groups {
            group.validate()?;
            stage_group(&mut page, &session, group).await?;
        }
        page.commit()
            .await
            .map_err(|e| VoomError::database_context("commit inventory group page", e))
    }
}

async fn grouped(tx: &mut StoreTx<'_>, session: &ScanSession) -> Result<bool, VoomError> {
    let binding = sqlx::query(
        "SELECT s.scoped_lease_id, l.id AS lease_id FROM scan_sessions s
             LEFT JOIN leases l ON l.id=s.scoped_lease_id WHERE s.id=?",
    )
    .bind(i64_from_u64(session.id.0, "inventory session")?)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("inventory binding", e))?;
    lease_bound(&binding, "scoped_lease_id", "lease_id", &session.scope)
}

fn lease_bound(
    row: &SqliteRow,
    binding: &'static str,
    linked: &'static str,
    scope: &ScanScope,
) -> Result<bool, VoomError> {
    let lease = optional_u64_column(row, binding)?;
    if lease != optional_u64_column(row, linked)?
        || (lease.is_some() && *scope != ScanScope::Inventory)
    {
        return Err(VoomError::database("invalid inventory lease binding"));
    }
    Ok(lease.is_some())
}

fn mismatch() -> VoomError {
    VoomError::Conflict("inventory grouping requires matching sightings".to_owned())
}

async fn stage_group(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    group: &InventoryGroup,
) -> Result<(), VoomError> {
    let id = i64_from_u64(session.id.0, "inventory session")?;
    let path = group.primary.provider_relative_locator.as_str();
    // Read both sides of the key. An orphaned group is corrupt, even
    // when its primary would otherwise look like a missing sighting.
    let row = sqlx::query(
        "SELECT o.*, g.session_id AS staged_session, g.sidecars_json,
                b.observation_count AS batch_observation_count,
                b.cumulative_observation_count, b.published_at_acceptance, b.previous_sequence,
                prev.sequence AS predecessor_sequence,
                prev.cumulative_observation_count AS predecessor_cumulative_observation_count
         FROM (SELECT ? AS session, ? AS path) k
         LEFT JOIN scan_observations o ON o.scan_session_id=k.session
             AND o.provider_relative_locator=k.path
         LEFT JOIN scan_observation_batches b ON b.scan_session_id=o.scan_session_id
             AND b.sequence=o.batch_sequence
         LEFT JOIN scan_observation_batches prev ON prev.scan_session_id=b.scan_session_id
             AND prev.sequence=b.previous_sequence
         LEFT JOIN inventory_groups g ON g.session_id=k.session AND g.primary_locator=k.path",
    )
    .bind(id)
    .bind(path)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("staged inventory sighting", e))?;
    let staged = optional_scan_session_id(&row, "staged_session")?.is_some();
    if !staged && optional_scan_session_id(&row, "scan_session_id")?.is_none() {
        return Err(mismatch());
    }
    let observed = super::decode_observation_row(&row)?;
    let sequence = checked_u64(&row, "batch_sequence")?;
    let batch = super::validate_batch_link(&row, session.id, sequence)?;
    if sequence >= session.batch_count
        || checked_u64(&row, "ordinal")? >= batch.accepted_observation_count
        || !super::observation_matches_scope(
            &session.scope,
            &observed,
            super::published_at_acceptance(&row)?,
        )
    {
        return Err(VoomError::database(
            "invalid inventory sighting position or scope",
        ));
    }

    // Every accepted batch contributes 1–1,000 observations. A final batch
    // leaves zero batches and must therefore account for the full session.
    let before = batch.cumulative_observation_count - batch.accepted_observation_count;
    let remaining = session.batch_count - sequence - 1;
    if !(sequence..=sequence * 1_000).contains(&before)
        || !session
            .observation_count
            .checked_sub(batch.cumulative_observation_count)
            .is_some_and(|n| (remaining..=remaining * 1_000).contains(&n))
    {
        return Err(super::invalid_batch_link(session.id, sequence));
    }
    if remaining != 0 {
        super::validate_batch_replay_parent_frontier_in_tx(tx, session, &batch).await?;
    }

    if staged {
        members(&string_column(&row, "sidecars_json")?, &observed, true)?;
        return Err(VoomError::Conflict("repeated inventory group".to_owned()));
    }
    if group.sidecars.is_empty()
        || observed.size_bytes != group.primary.size_bytes
        || observed.modified_at != parse_iso8601(&group.primary.modified_at)?
        || observed.provider_object_identity != group.primary.provider_object_identity
    {
        return Err(mismatch());
    }

    sqlx::query(
        "INSERT INTO inventory_groups(session_id,primary_locator,sidecars_json) VALUES(?,?,?)",
    )
    .bind(id)
    .bind(path)
    .bind(serialize_json(&group.sidecars, "inventory sidecars")?)
    .execute(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("stage inventory group", e))?;
    Ok(())
}

fn members(
    json: &str,
    observed: &super::ScanObservation,
    staged: bool,
) -> Result<Vec<InventoryMember>, VoomError> {
    let group = InventoryGroup {
        primary: InventoryMember {
            provider_relative_locator: observed.provider_relative_locator.clone(),
            provider_object_identity: observed.provider_object_identity.clone(),
            size_bytes: observed.size_bytes,
            modified_at: iso8601(observed.modified_at)?,
            kind: None,
        },
        sidecars: serde_json::from_str(json)
            .map_err(|e| VoomError::database_context("inventory sidecars", e))?,
    };
    if staged && group.sidecars.is_empty() {
        return Err(VoomError::database("empty staged inventory association"));
    }
    group
        .validate()
        .map_err(|e| VoomError::database_context("inventory group", e))?;
    // Serde accepts positional arrays for structs. The stored format
    // requires named fields so SQLite can read the member locators.
    let _: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_str(json)
        .map_err(|e| VoomError::database_context("inventory sidecar object", e))?;
    Ok(group.sidecars)
}

#[derive(Debug)]
pub(super) struct Revision {
    staged: u64,
    changed: Vec<InventoryEntryId>,
}

#[derive(Clone, Copy)]
enum Walk<'a> {
    Source(&'a ScanSession),
    Previous,
}

enum Membership {
    Legacy,
    Absent,
    Staged(Vec<InventoryMember>),
    Completed(Vec<InventoryMember>),
}

// A legacy listing can carry a hold from an older grouped inventory.
// Validate each position on its own, even after its reference was cleared.
fn membership(
    row: &SqliteRow,
    observed: &super::ScanObservation,
    walk: Walk<'_>,
    revisions: &mut BTreeSet<ScanSessionId>,
) -> Result<Membership, VoomError> {
    let (id, sighting, bound, complete, group, json) = match walk {
        Walk::Source(source) => (
            Some(source.id),
            optional_scan_session_id(row, "scan_session_id")?,
            lease_bound(row, "scoped_lease_id", "source_lease", &source.scope)?,
            source.scope == ScanScope::Inventory && source.status == ScanSessionStatus::Succeeded,
            optional_scan_session_id(row, "group_source")?,
            "group_members",
        ),
        Walk::Previous => (
            optional_scan_session_id(row, "previous_inventory")?,
            optional_scan_session_id(row, "previous_sighting")?,
            lease_bound(
                row,
                "previous_binding",
                "previous_lease",
                &ScanScope::Inventory,
            )?,
            true,
            optional_scan_session_id(row, "previous_group")?,
            "previous_members",
        ),
    };
    if sighting.is_some() && sighting != id
        || group.is_some() && (!bound || group != sighting)
        || bound && complete && group != sighting
    {
        return Err(VoomError::database("invalid inventory group coverage"));
    }
    let Some(id) = id else {
        return Ok(Membership::Absent);
    };
    // An unbound walk must have no groups anywhere, even when this
    // path was omitted and another primary still has a stored group.
    if complete {
        revisions.insert(id);
    }
    if !bound {
        return Ok(Membership::Legacy);
    }
    if sighting.is_none() {
        return Ok(Membership::Absent);
    }
    let sidecars = if group.is_some() {
        members(&string_column(row, json)?, observed, !complete)?
    } else {
        members("[]", observed, false)?
    };
    Ok(if complete {
        Membership::Completed(sidecars)
    } else {
        Membership::Staged(sidecars)
    })
}

pub(super) fn changed(
    row: &SqliteRow,
    source: &ScanSession,
    observed: &super::ScanObservation,
    revisions: &mut BTreeSet<ScanSessionId>,
) -> Result<bool, VoomError> {
    let next = match membership(row, observed, Walk::Source(source), revisions)? {
        Membership::Completed(next) => next,
        // Only a running completion can propose a singleton from absent staging.
        Membership::Staged(next) if source.status == ScanSessionStatus::Running => next,
        _ => return Ok(false),
    };
    let previous = match membership(row, observed, Walk::Previous, revisions)? {
        Membership::Completed(old) => old,
        Membership::Legacy | Membership::Absent => Vec::new(),
        Membership::Staged(_) => return Err(VoomError::database("unfinished previous inventory")),
    };
    let mut differs = next.len() != previous.len();
    for (a, b) in next.iter().zip(&previous) {
        differs |= a.provider_relative_locator != b.provider_relative_locator
            || a.provider_object_identity != b.provider_object_identity
            || a.size_bytes != b.size_bytes
            || a.kind != b.kind
            || parse_iso8601(&a.modified_at)? != parse_iso8601(&b.modified_at)?;
    }
    // Direct scans can publish after the last inventory. They carry
    // digest, role and size, but no sidecar object identity or mtime.
    let proof: Option<String> = row
        .try_get("direct_evidence")
        .map_err(|e| VoomError::database_context("inventory direct evidence", e))?;
    if let Some(json) = proof {
        let mut proof = ScanObservationEvidence::parse_database(&json)
            .map_err(|e| VoomError::database_context("inventory direct evidence", e))?;
        super::inventory::validate_evidence_metadata(&proof)?;
        // Direct evidence can arrive in discovery order. Compare one to
        // one so a repeated locator cannot stand in for a missing member.
        proof.sidecars.sort_unstable_by(|a, b| {
            a.provider_relative_locator
                .cmp(&b.provider_relative_locator)
        });
        differs |= proof.sidecars.len() != next.len();
        for (index, member) in proof.sidecars.into_iter().enumerate() {
            let path = ProviderRelativeLocator::parse_database(
                "published sidecar",
                &member.provider_relative_locator,
            )?;
            i64_from_u64(member.size_bytes, "published sidecar size")?;
            differs |= !next.get(index).is_some_and(|m| {
                m.provider_relative_locator == path
                    && m.kind.as_deref() == Some(member.role.as_str())
                    && m.size_bytes == member.size_bytes
            });
        }
    }
    Ok(differs)
}

async fn group_count(tx: &mut StoreTx<'_>, id: ScanSessionId) -> Result<u64, VoomError> {
    let row = sqlx::query("SELECT count(*) AS total FROM inventory_groups WHERE session_id=?")
        .bind(i64_from_u64(id.0, "inventory session")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("count inventory groups", e))?;
    checked_u64(&row, "total")
}

// Let SQLite sort the validated ownership set, including singletons.
async fn overlaps(tx: &mut StoreTx<'_>, id: ScanSessionId) -> Result<bool, VoomError> {
    sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT locator FROM (
              SELECT provider_relative_locator AS locator FROM scan_observations WHERE scan_session_id=?1
              UNION ALL
              SELECT json_extract(j.value,'$.provider_relative_locator')
              FROM inventory_groups g CROSS JOIN json_each(g.sidecars_json) j WHERE g.session_id=?1
           ) GROUP BY locator HAVING count(*)>1
         )",
    )
    .bind(i64_from_u64(id.0, "inventory session")?)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("inventory member overlap", e))
}

pub(super) async fn check_previous(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    mut revisions: BTreeSet<ScanSessionId>,
) -> Result<(), VoomError> {
    let root = i64_from_u64(session.storage_root_id.0, "inventory root")?;
    let row = sqlx::query(
        "SELECT max(id) AS latest FROM scan_sessions
         WHERE storage_root_id=? AND scope='inventory' AND status='succeeded' AND id<?",
    )
    .bind(root)
    .bind(i64_from_u64(session.id.0, "inventory session")?)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("previous inventory", e))?;
    let latest = optional_scan_session_id(&row, "latest")?;
    revisions.extend(latest);

    // The latest revision owns the references. Older revisions explain
    // holds, even when all of their pointers have since been replaced.
    let mut expected = 0;
    for id in revisions {
        let row = sqlx::query(super::MUTATION_SELECT_SCAN_SESSION)
            .bind(i64_from_u64(id.0, "inventory session")?)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("inventory revision", e))?;
        let prior = super::row_to_mutation_session(&row)?;
        if prior.storage_root_id != session.storage_root_id
            || prior.scope != ScanScope::Inventory
            || prior.status != ScanSessionStatus::Succeeded
            || prior.owner_node_id != session.owner_node_id
            || prior.root_epoch > session.root_epoch
            || !super::has_start_bindings(&prior)
        {
            return Err(VoomError::database("invalid prior inventory authority"));
        }
        if !grouped(tx, &prior).await? {
            if group_count(tx, id).await? != 0 {
                return Err(VoomError::database("unbound inventory has groups"));
            }
            continue;
        }
        check_coverage(tx, &prior).await?;
        if overlaps(tx, id).await? {
            return Err(VoomError::database(
                "overlapping completed inventory groups",
            ));
        }
        if Some(id) == latest {
            expected = prior.observation_count;
        }
    }
    check_references(tx, session, latest, expected).await
}

async fn check_references(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    latest: Option<ScanSessionId>,
    expected: u64,
) -> Result<(), VoomError> {
    let row = sqlx::query(
        "SELECT count(*) AS total, count(g.session_id) AS matched
         FROM inventory_entries i
         LEFT JOIN inventory_groups g ON g.session_id=?2 AND g.session_id=i.membership_session_id
            AND g.primary_locator=i.provider_relative_locator AND i.last_session_id>=g.session_id
         WHERE i.storage_root_id=?1 AND i.membership_session_id IS NOT NULL",
    )
    .bind(i64_from_u64(session.storage_root_id.0, "inventory root")?)
    .bind(
        latest
            .map(|id| i64_from_u64(id.0, "inventory session"))
            .transpose()?,
    )
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("inventory references", e))?;
    if checked_u64(&row, "total")? != expected || checked_u64(&row, "matched")? != expected {
        return Err(VoomError::database("invalid inventory revision reference"));
    }
    Ok(())
}

async fn check_coverage(tx: &mut StoreTx<'_>, prior: &ScanSession) -> Result<(), VoomError> {
    // A missing observation and group look like an omission until the
    // accepted batch positions and totals are checked independently.
    super::validate_completion_ledger_in_tx(tx, prior).await?;
    if group_count(tx, prior.id).await? != prior.observation_count {
        return Err(VoomError::database("invalid completed inventory coverage"));
    }
    let mut after = String::new();
    loop {
        let rows = sqlx::query(
            "SELECT o.*, g.sidecars_json
             FROM scan_observations o
             LEFT JOIN inventory_groups g ON g.session_id=o.scan_session_id
                AND g.primary_locator=o.provider_relative_locator
             WHERE o.scan_session_id=? AND o.provider_relative_locator>?
             ORDER BY o.provider_relative_locator LIMIT ?",
        )
        .bind(i64_from_u64(prior.id.0, "inventory session")?)
        .bind(&after)
        .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("completed inventory groups", e))?;
        let Some(last) = rows.last() else {
            break;
        };
        after = string_column(last, "provider_relative_locator")?;
        for row in rows {
            members(
                &string_column(&row, "sidecars_json")?,
                &super::decode_observation_row(&row)?,
                false,
            )?;
        }
    }
    Ok(())
}

pub(super) async fn prepare(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    changed: Vec<InventoryEntryId>,
) -> Result<Option<Revision>, VoomError> {
    let staged = group_count(tx, session.id).await?;
    if !grouped(tx, session).await? {
        if staged != 0 {
            return Err(VoomError::database(
                "inventory associations without binding",
            ));
        }
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT count(*) AS total FROM inventory_groups g
         JOIN scan_observations o ON o.scan_session_id=g.session_id
            AND o.provider_relative_locator=g.primary_locator
         WHERE g.session_id=?",
    )
    .bind(i64_from_u64(session.id.0, "inventory session")?)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("inventory association coverage", e))?;
    if checked_u64(&row, "total")? != staged {
        return Err(VoomError::database("orphaned inventory association"));
    }
    if overlaps(tx, session.id).await? {
        return Err(VoomError::Conflict(
            "overlapping inventory assignments".to_owned(),
        ));
    }
    Ok(Some(Revision { staged, changed }))
}

pub(super) async fn publish(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    revision: Option<Revision>,
    count: Option<u64>,
) -> Result<(), VoomError> {
    let id = i64_from_u64(session.id.0, "inventory session")?;
    let root = i64_from_u64(session.storage_root_id.0, "inventory root")?;
    if let Some(revision) = revision {
        if count != Some(revision.staged) || group_count(tx, session.id).await? != revision.staged {
            return Err(VoomError::Conflict(
                "inventory group count mismatch".to_owned(),
            ));
        }
        sqlx::query(
            "INSERT INTO inventory_groups(session_id,primary_locator,sidecars_json)
             SELECT scan_session_id,provider_relative_locator,'[]' FROM scan_observations
             WHERE scan_session_id=? ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("inventory singletons", e))?;
        let result = sqlx::query(
            "WITH changes(id) AS MATERIALIZED (SELECT value FROM json_each(?2))
             UPDATE inventory_entries SET membership_session_id=?1,
              verified_at=CASE WHEN id NOT IN changes THEN verified_at END,
              withheld_location_id=CASE WHEN id IN changes THEN (
                SELECT id FROM file_locations WHERE storage_root_id=inventory_entries.storage_root_id
                AND provider_relative_locator=inventory_entries.provider_relative_locator
                AND address_state='rooted' AND retired_at IS NULL)
                ELSE withheld_location_id END
             WHERE last_session_id=?1 AND storage_root_id=?3",
        )
        .bind(id).bind(serialize_json(&revision.changed, "changed inventory groups")?)
        .bind(root).execute(tx.raw_conn()).await
        .map_err(|e| VoomError::database_context("publish inventory groups",e))?;
        if result.rows_affected() != session.observation_count {
            return Err(VoomError::database("incomplete inventory publication"));
        }
    }
    // Omitted and legacy entries no longer describe the completed inventory.
    sqlx::query(
        "UPDATE inventory_entries SET membership_session_id=NULL
         WHERE storage_root_id=? AND membership_session_id<>?",
    )
    .bind(root)
    .bind(id)
    .execute(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("clear former inventory references", e))?;
    Ok(())
}
