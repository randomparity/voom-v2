//! Staged groups belong to the walking session. They confer no membership (ADR 0188).
use super::{
    ScanSession, SqliteScanSessionRepo, checked_u64, i64_from_u64, iso8601,
    optional_scan_session_id, optional_u64_column, parse_iso8601, serialize_json, string_column,
};
use crate::StoreTx;
use sqlx::Row;
use voom_core::{
    InventoryEntryId, InventoryGroup, InventoryMember, LeaseId, ProviderRelativeLocator,
    ScanObservationEvidence, ScanScope, ScanSessionId, ScanSessionStatus, TicketId, VoomError,
};

impl SqliteScanSessionRepo {
    /// Read the original lease without adopting another lease of the ticket.
    pub async fn inventory_lease_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
    ) -> Result<Option<LeaseId>, VoomError> {
        inventory_binding(tx, session).await
    }

    /// Bind once, in the transaction that starts the authorized inventory.
    pub async fn bind_inventory_lease_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: ScanSessionId,
        lease: LeaseId,
    ) -> Result<(), VoomError> {
        let result = sqlx::query(
            "UPDATE scan_sessions SET scoped_lease_id=? WHERE id=? AND scope='inventory'
             AND status='requested' AND scoped_lease_id IS NULL",
        )
        .bind(i64_from_u64(lease.0, "inventory lease")?)
        .bind(i64_from_u64(id.0, "inventory session")?)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("bind inventory lease", e))?;
        if result.rows_affected() != 1 {
            return Err(VoomError::Conflict(
                "inventory cannot bind this lease".to_owned(),
            ));
        }
        Ok(())
    }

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
        if self.inventory_lease_in_tx(tx, &session).await?.is_none()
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

async fn inventory_binding(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
) -> Result<Option<LeaseId>, VoomError> {
    let binding = sqlx::query(
        "SELECT s.scoped_lease_id, l.id AS lease_id FROM scan_sessions s
             LEFT JOIN leases l ON l.id=s.scoped_lease_id WHERE s.id=?",
    )
    .bind(i64_from_u64(session.id.0, "inventory session")?)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("inventory binding", e))?;
    binding_id(&binding, &session.scope)
}

fn binding_id(
    row: &sqlx::sqlite::SqliteRow,
    scope: &ScanScope,
) -> Result<Option<LeaseId>, VoomError> {
    let lease = optional_u64_column(row, "scoped_lease_id")?;
    if lease != optional_u64_column(row, "lease_id")?
        || (lease.is_some() && *scope != ScanScope::Inventory)
    {
        return Err(VoomError::database("invalid inventory lease binding"));
    }
    Ok(lease.map(LeaseId))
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
    let (observed, saved) = group_sighting(tx, session, path)
        .await?
        .ok_or_else(mismatch)?;
    if let Some(json) = saved {
        members(&json, &observed, true)?;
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

/// Read the same checked observation and batch position at staging and selection.
async fn group_sighting(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    path: &str,
) -> Result<Option<(super::ScanObservation, Option<String>)>, VoomError> {
    let id = i64_from_u64(session.id.0, "inventory session")?;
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
        return Ok(None);
    }
    // Timestamp and evidence decoding errors can quote stored values.
    let observed = super::decode_observation_row(&row)
        .map_err(|_| VoomError::database("invalid inventory group sighting"))?;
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

    let saved = staged
        .then(|| string_column(&row, "sidecars_json"))
        .transpose()?;
    Ok(Some((observed, saved)))
}

fn members(
    json: &str,
    observed: &super::ScanObservation,
    staged: bool,
) -> Result<Vec<InventoryMember>, VoomError> {
    Ok(decode_group(json, observed, staged)?.sidecars)
}

fn decode_group(
    json: &str,
    observed: &super::ScanObservation,
    staged: bool,
) -> Result<InventoryGroup, VoomError> {
    // Serde's display text can include an invalid member value.
    let decode_error = |e: serde_json::Error| {
        VoomError::database(format!(
            "inventory sidecars: {:?} error at line {} column {}",
            e.classify(),
            e.line(),
            e.column()
        ))
    };
    let group = InventoryGroup {
        primary: InventoryMember {
            provider_relative_locator: observed.provider_relative_locator.clone(),
            provider_object_identity: observed.provider_object_identity.clone(),
            size_bytes: observed.size_bytes,
            modified_at: iso8601(observed.modified_at)?,
            kind: None,
        },
        sidecars: serde_json::from_str(json).map_err(decode_error)?,
    };
    if staged && group.sidecars.is_empty() {
        return Err(VoomError::database("empty staged inventory association"));
    }
    group
        .validate()
        .map_err(|e| VoomError::database_context("inventory group", e))?;
    // Serde accepts positional arrays for structs. The stored format
    // requires named fields so SQLite can read the member locators.
    let _: Vec<serde_json::Map<String, serde_json::Value>> =
        serde_json::from_str(json).map_err(decode_error)?;
    Ok(group)
}

// Include the proposed revision as well as completed groups. The paged
// revision check below separately verifies coverage, links and siblings,
// including when a change ends the search for the origin of a hold.
pub(super) fn changed(
    row: &sqlx::sqlite::SqliteRow,
    observed: &super::ScanObservation,
    proof: Option<ScanObservationEvidence>,
    current: bool,
) -> Result<bool, VoomError> {
    if optional_scan_session_id(row, "grouped_source")?.is_none() {
        return Ok(false);
    }
    let next = if current && optional_scan_session_id(row, "group_id")?.is_none() {
        members("[]", observed, false)?
    } else {
        members(&string_column(row, "group_members")?, observed, current)?
    };
    let previous = if optional_scan_session_id(row, "previous_group")?.is_some() {
        members(&string_column(row, "previous_members")?, observed, false)?
    } else {
        Vec::new()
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
    if let Some(mut proof) = proof {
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
            i64::try_from(member.size_bytes)
                .map_err(|e| VoomError::database_context("published sidecar size", e))?;
            differs |= !next.get(index).is_some_and(|m| {
                m.provider_relative_locator == path
                    && m.kind.as_deref() == Some(member.role.as_str())
                    && m.size_bytes == member.size_bytes
            });
        }
    }
    Ok(differs)
}

// A lost group and observation can erase the only route to the
// preceding revision. Include that baseline even on an empty walk.
pub(super) async fn check_previous(
    tx: &mut StoreTx<'_>,
    current: &ScanSession,
    earliest: ScanSessionId,
    batches: &mut super::inventory::CheckedBatches,
    starts: &mut std::collections::BTreeSet<ScanSessionId>,
) -> Result<(), VoomError> {
    let root = i64_from_u64(current.storage_root_id.0, "inventory root")?;
    let row = sqlx::query(
        "SELECT max(id) AS baseline FROM scan_sessions
         WHERE storage_root_id=? AND scope='inventory' AND status='succeeded' AND id<?",
    )
    .bind(root)
    .bind(i64_from_u64(earliest.0, "inventory start")?)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("inventory baseline", e))?;
    let first = optional_scan_session_id(&row, "baseline")?.unwrap_or(earliest);
    let lower = i64_from_u64(first.0, "inventory baseline")?;
    let mut before = i64_from_u64(current.id.0, "inventory session")?;
    let mut latest = None;
    let mut expected = 0;
    // Check each completed inventory once, however many entries or
    // earlier starts were involved in the history check.
    while before > lower {
        let rows = sqlx::query(
            "SELECT s.*, c.node_id=s.owner_node_id AS owner_incarnation_valid,
                    l.id AS lease_id,
                    (SELECT count(*) FROM file_locations
                     WHERE retired_by_scan_session_id=s.id) AS attributed_count,
                    (SELECT count(*) FROM inventory_groups WHERE session_id=s.id) AS groups_count
             FROM scan_sessions s
             LEFT JOIN node_incarnations c ON c.incarnation_id=s.owner_incarnation_id
             LEFT JOIN leases l ON l.id=s.scoped_lease_id
             WHERE s.storage_root_id=? AND s.scope='inventory'
               AND (s.status='succeeded' OR (s.id>=? AND (s.started_at IS NOT NULL
                   OR EXISTS (SELECT 1 FROM inventory_groups WHERE session_id=s.id))))
               AND s.id>=? AND s.id<?
             ORDER BY s.id DESC LIMIT ?",
        )
        .bind(root)
        .bind(i64_from_u64(earliest.0, "inventory start")?)
        .bind(lower)
        .bind(before)
        .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("completed inventories", e))?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let prior = super::row_to_mutation_session(&row)?;
            super::validate_scan_session_integrity(&prior, checked_u64(&row, "attributed_count")?)?;
            if prior.owner_node_id != current.owner_node_id
                || prior.root_epoch > current.root_epoch
                || prior.terminal_at.is_none()
            {
                return Err(VoomError::database("invalid prior inventory authority"));
            }
            super::validate_completion_high_watermark_in_tx(tx, &prior).await?;
            let count = checked_u64(&row, "groups_count")?;
            // Empty walks can date a move without supplying any group
            // evidence. Keep those witnesses in the primary reader.
            if count != 0 {
                starts.insert(prior.id);
            }
            if binding_id(&row, &prior.scope)?.is_some() {
                check_groups(tx, &prior, count, batches).await?;
            } else if count != 0 {
                return Err(VoomError::database("unbound inventory has groups"));
            }
            if latest.is_none() && prior.status == ScanSessionStatus::Succeeded {
                latest = Some(prior.id);
                expected = count;
            }
            before = i64_from_u64(prior.id.0, "inventory cursor")?;
        }
    }
    check_references(tx, current, latest, expected).await
}

async fn check_groups(
    tx: &mut StoreTx<'_>,
    prior: &ScanSession,
    count: u64,
    batches: &mut super::inventory::CheckedBatches,
) -> Result<(), VoomError> {
    let completed = prior.status == ScanSessionStatus::Succeeded;
    if completed {
        // Paired group and sighting loss is visible only to the ledger.
        super::validate_completion_ledger_in_tx(tx, prior, None).await?;
        if count != prior.observation_count {
            return Err(VoomError::database("invalid completed inventory coverage"));
        }
    }
    // Drive from groups so even an interrupted walk may omit a page,
    // but every row it did stage needs a matching primary.
    let page = "SELECT o.*, g.sidecars_json, g.primary_locator AS incoming_ordinal
         FROM inventory_groups g
         LEFT JOIN scan_observations o ON o.scan_session_id=g.session_id
            AND o.provider_relative_locator=g.primary_locator
         WHERE g.session_id=? AND g.primary_locator>?
         ORDER BY g.primary_locator LIMIT ?";
    // Completed ledgers were checked in full above. An interrupted
    // group can be the sole remaining reference to its accepted batch.
    let sql = if completed {
        page.to_owned()
    } else {
        super::inventory::proof_sql(page)
    };
    let mut decoded = 0;
    let mut after = String::new();
    while decoded < count {
        let rows = sqlx::query(&sql)
            .bind(i64_from_u64(prior.id.0, "inventory session")?)
            .bind(&after)
            .bind(super::COMPLETION_LEDGER_PAGE_SIZE)
            .fetch_all(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("historical inventory groups", e))?;
        let Some(last) = rows.last() else {
            return Err(VoomError::database("missing inventory group"));
        };
        after = string_column(last, "provider_relative_locator")?;
        for row in rows {
            let observed = super::decode_observation_row(&row)?;
            if !completed {
                batches.include(&row, prior)?;
                super::timestamp_column(&row, "accepted_at")?;
                if !super::observation_matches_scope(
                    &prior.scope,
                    &observed,
                    super::published_at_acceptance(&row)?,
                ) {
                    return Err(VoomError::database("invalid staged inventory sighting"));
                }
            }
            members(
                &string_column(&row, "sidecars_json")?,
                &observed,
                !completed,
            )?;
            decoded += 1;
        }
    }
    if completed && overlaps(tx, prior.id).await? {
        return Err(VoomError::database(
            "overlapping completed inventory groups",
        ));
    }
    Ok(())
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

#[derive(Debug)]
pub(super) struct Revision {
    lease: Option<LeaseId>,
    staged: u64,
    writes: u64,
    changed: Vec<InventoryEntryId>,
}

async fn state(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
) -> Result<(Option<LeaseId>, u64, u64), VoomError> {
    let row = sqlx::query(
        "SELECT s.scoped_lease_id, l.id AS lease_id, total_changes() AS writes,
                (SELECT count(*) FROM inventory_groups WHERE session_id=s.id) AS staged
         FROM scan_sessions s LEFT JOIN leases l ON l.id=s.scoped_lease_id WHERE s.id=?",
    )
    .bind(i64_from_u64(session.id.0, "inventory session")?)
    .fetch_one(tx.raw_conn())
    .await
    .map_err(|e| VoomError::database_context("inventory publication state", e))?;
    let lease = binding_id(&row, &session.scope)?;
    let count = checked_u64(&row, "staged")?;
    if lease.is_none() && count != 0 {
        return Err(VoomError::database("unbound inventory has groups"));
    }
    Ok((lease, count, checked_u64(&row, "writes")?))
}

pub(super) async fn prepare(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    staged: u64,
    changed: Vec<InventoryEntryId>,
) -> Result<Revision, VoomError> {
    let (lease, count, writes) = state(tx, session).await?;
    if count != staged {
        return Err(VoomError::database("orphaned inventory association"));
    }
    if lease.is_some() && overlaps(tx, session.id).await? {
        return Err(VoomError::Conflict(
            "overlapping inventory assignments".to_owned(),
        ));
    }
    Ok(Revision {
        lease,
        staged,
        writes,
        changed,
    })
}

impl Revision {
    pub(super) async fn stale(
        &self,
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
    ) -> Result<bool, VoomError> {
        let (lease, count, writes) = state(tx, session).await?;
        if lease != self.lease {
            return Err(VoomError::database("inventory lease changed"));
        }
        Ok(count != self.staged || writes != self.writes)
    }

    pub(super) async fn publish(
        self,
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
        count: Option<u64>,
    ) -> Result<(), VoomError> {
        if count != self.lease.map(|_| self.staged) {
            return Err(VoomError::Conflict(
                "inventory group count mismatch".to_owned(),
            ));
        }
        let id = i64_from_u64(session.id.0, "inventory session")?;
        let root = i64_from_u64(session.storage_root_id.0, "inventory root")?;
        if self.lease.is_some() {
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
                  verified_session_id=CASE WHEN id NOT IN changes THEN verified_session_id END,
                  withheld_location_id=CASE WHEN id IN changes THEN (
                    SELECT id FROM file_locations WHERE storage_root_id=inventory_entries.storage_root_id
                    AND provider_relative_locator=inventory_entries.provider_relative_locator
                    AND address_state='rooted' AND retired_at IS NULL)
                    ELSE withheld_location_id END
                 WHERE last_session_id=?1 AND storage_root_id=?3",
            )
            .bind(id)
            .bind(serialize_json(&self.changed, "changed inventory groups")?)
            .bind(root)
            .execute(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("publish inventory groups", e))?;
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
}

// Both lookups must stay local to one movie, including a miss after other attempts.
pub(super) const VERIFICATION_GROUP_SQL: &str = "SELECT (SELECT digest FROM verification_groups
             WHERE inventory_session_id=?1 AND primary_locator=?2) AS digest,
            EXISTS(SELECT 1 FROM verification_membership
                   WHERE inventory_session_id=?1 AND primary_locator=?2) AS attempted";

/// The request pins a ticket and group. Only an authorized start can add a lease.
#[derive(Debug)]
pub struct VerificationPin {
    pub inventory_session_id: ScanSessionId,
    pub ticket_id: TicketId,
    pub lease_id: Option<LeaseId>,
    pub digest: [u8; 32],
}

fn decode_pin(
    row: &sqlx::sqlite::SqliteRow,
    session: &ScanSession,
) -> Result<VerificationPin, VoomError> {
    let primary = string_column(row, "primary_locator")?;
    if !matches!(&session.scope, ScanScope::Verify(path) if path.as_str() == primary) {
        return Err(VoomError::database(
            "verification binding contradicts scan scope",
        ));
    }
    let ticket_id = TicketId(checked_u64(row, "ticket_id")?);
    let lease_id = optional_u64_column(row, "lease_id")?.map(LeaseId);
    let digest: Vec<u8> = row
        .try_get("digest")
        .map_err(|e| VoomError::database_context("verification digest", e))?;
    if optional_u64_column(row, "linked_ticket")?.map(TicketId) != Some(ticket_id)
        || optional_u64_column(row, "lease_ticket")?.map(TicketId) != lease_id.map(|_| ticket_id)
        || lease_id.is_some() != session.started_at.is_some()
    {
        return Err(VoomError::database(
            "invalid verification ticket or lease link",
        ));
    }
    let inventory_session_id = ScanSessionId(checked_u64(row, "inventory_session_id")?);
    Ok(VerificationPin {
        inventory_session_id,
        ticket_id,
        lease_id,
        digest: digest
            .try_into()
            .map_err(|_| VoomError::database("invalid verification digest"))?,
    })
}

// Each sighting of this movie between the inventory and admission must
// itself be a selection of the same group. Check the prior session and
// its own ticket and lease in the same seek, including pre-request pins.
pub(super) const PRIOR_SELECTIONS_SQL: &str =
    "SELECT s.*, p.*, g.digest, t.id AS linked_ticket, l.ticket_id AS lease_ticket,
        (s.owner_node_id IS ?5 AND c.node_id IS ?5) AS owner_incarnation_valid,
        EXISTS(SELECT 1 FROM inventory_groups WHERE session_id=s.id) AS has_groups,
        t.kind, t.payload, (a.request_id IS s.request_id AND (s.request_id IS NULL
            OR (a.ticket_id IS p.ticket_id AND r.revision_id IS p.inventory_session_id
                AND r.scope IS 'verify' AND r.storage_root_id IS s.storage_root_id
                AND r.idle_timeout_seconds IS s.idle_timeout_seconds
                AND i.storage_root_id IS s.storage_root_id
                AND i.provider_relative_locator IS p.primary_locator))) AS assigned
     FROM scan_observations o
     CROSS JOIN scan_sessions s ON s.id=o.scan_session_id
     LEFT JOIN node_incarnations c ON c.incarnation_id=s.owner_incarnation_id
     LEFT JOIN verification_membership p ON p.session_id=s.id
     LEFT JOIN verification_groups g ON g.inventory_session_id=p.inventory_session_id
        AND g.primary_locator=p.primary_locator
     LEFT JOIN tickets t ON t.id=p.ticket_id
     LEFT JOIN leases l ON l.id=p.lease_id
     LEFT JOIN scan_request_attempts a ON a.session_id=s.id
     LEFT JOIN scan_requests r ON r.id=a.request_id
     LEFT JOIN inventory_entries i ON i.id=r.entry_id
     WHERE o.provider_relative_locator=?1 AND o.scan_session_id>?2
       AND o.scan_session_id<?3 AND s.storage_root_id=?4
     ORDER BY o.scan_session_id";

async fn check_prior_selections(
    tx: &mut StoreTx<'_>,
    session: &ScanSession,
    pin: &VerificationPin,
) -> Result<(), VoomError> {
    let invalid = || VoomError::database("invalid prior verification assignment");
    let ScanScope::Verify(path) = &session.scope else {
        return Err(invalid());
    };
    // The current pin's interval already covers every shorter prefix
    // for inventory, walk epoch and retirement. Never recurse per pin.
    let mut rows = sqlx::query(PRIOR_SELECTIONS_SQL)
        .bind(path.as_str())
        .bind(i64_from_u64(
            pin.inventory_session_id.0,
            "verification revision",
        )?)
        .bind(i64_from_u64(session.id.0, "verification session")?)
        .bind(i64_from_u64(
            session.storage_root_id.0,
            "verification root",
        )?)
        .bind(i64_from_u64(session.owner_node_id.0, "verification owner")?)
        .fetch(tx.raw_conn());
    while let Some(row) = std::future::poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
        let row = row.map_err(|e| VoomError::database_context("prior verification", e))?;
        let prior = super::row_to_mutation_session(&row).map_err(|_| invalid())?;
        let previous = decode_pin(&row, &prior).map_err(|_| invalid())?;
        super::inventory::validate_direct_scope(&row, &prior)?;
        let payload =
            serde_json::from_str(&string_column(&row, "payload")?).map_err(|_| invalid())?;
        super::requests::check_ticket_identity(&string_column(&row, "kind")?, &payload, &prior)?;
        if checked_u64(&row, "assigned")? != 1
            || prior.scope != session.scope
            || prior.root_epoch != session.root_epoch
            || prior.started_at.is_none()
            || prior.terminal_at.is_none()
            || prior.observation_count != 1
            || previous.inventory_session_id != pin.inventory_session_id
            || previous.digest != pin.digest
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn superseded() -> VoomError {
    VoomError::Conflict("verification requires a current completed inventory. Run scan --root <id> --inventory-only and inventory list --root <id>".to_owned())
}

/// The live verification and its recorded observation must agree with
/// the same identity and ordered membership facts.
#[must_use]
pub fn matches_inventory(observation: &super::ScanObservation, group: &InventoryGroup) -> bool {
    let Some(evidence) = &observation.evidence else {
        return false;
    };
    let primary = &group.primary;
    observation.provider_relative_locator == primary.provider_relative_locator
        && observation.provider_object_identity == primary.provider_object_identity
        && observation.size_bytes == primary.size_bytes
        && voom_core::format_iso8601(observation.modified_at) == primary.modified_at
        && evidence.size_bytes == primary.size_bytes
        && time::OffsetDateTime::parse(
            &evidence.modified_at,
            &time::format_description::well_known::Rfc3339,
        ) == Ok(observation.modified_at)
        && evidence.file_key.is_some_and(|key| {
            format!("dev={};ino={}", key.dev, key.ino) == primary.provider_object_identity
        })
        && evidence.sidecars.len() == group.sidecars.len()
        && evidence
            .sidecars
            .iter()
            .zip(&group.sidecars)
            .all(|(seen, saved)| {
                seen.provider_relative_locator == saved.provider_relative_locator.as_str()
                    && Some(seen.role.as_str()) == saved.kind.as_deref()
                    && seen.size_bytes == saved.size_bytes
            })
}

/// Sidecar observations carry digests but omit object identity and mtime.
/// Bind the ordered, typed facts delivered at start to the admitted revision.
pub fn group_digest(
    revision: ScanSessionId,
    group: &InventoryGroup,
) -> Result<[u8; 32], VoomError> {
    let encoded = serde_json::to_vec(&(revision, group))
        .map_err(|e| VoomError::database_context("encode verification membership", e))?;
    Ok(*blake3::hash(&encoded).as_bytes())
}

/// Original revision shared by linked request attempts and retained proof.
/// The lease may have finished. Its binding must still exist.
pub(super) struct HistoricalRevision {
    pub(super) source: ScanSession,
    pub(super) group: InventoryGroup,
    pub(super) digest: [u8; 32],
}

impl HistoricalRevision {
    pub(super) async fn read_in_tx(
        tx: &mut StoreTx<'_>,
        source: ScanSession,
        path: &ProviderRelativeLocator,
    ) -> Result<Option<Self>, VoomError> {
        if inventory_binding(tx, &source).await?.is_none() {
            return Ok(None);
        }
        super::requests::check_evidence_binding(tx, &source).await?;
        let group = historical_group_in_tx(tx, &source, path).await?;
        let digest = group_digest(source.id, &group)?;
        Ok(Some(Self {
            source,
            group,
            digest,
        }))
    }
}

// Historical reads check the selected sighting on its original revision.
// A newer inventory can change current eligibility without changing this group.
pub(super) async fn historical_group_in_tx(
    tx: &mut StoreTx<'_>,
    source: &ScanSession,
    path: &ProviderRelativeLocator,
) -> Result<InventoryGroup, VoomError> {
    let (observed, saved) = group_sighting(tx, source, path.as_str())
        .await?
        .ok_or_else(|| VoomError::database("missing completed inventory observation"))?;
    decode_group(
        &saved.ok_or_else(|| VoomError::database("missing completed inventory group"))?,
        &observed,
        false,
    )
}

/// Check the assignment even if an earlier attempt never published a batch.
/// Only admission can create a missing assignment.
pub(super) async fn already_assigned(
    tx: &mut StoreTx<'_>,
    revision: ScanSessionId,
    path: &ProviderRelativeLocator,
    digest: &[u8; 32],
) -> Result<bool, VoomError> {
    let revision = i64_from_u64(revision.0, "verification revision")?;
    let saved = sqlx::query(VERIFICATION_GROUP_SQL)
        .bind(revision)
        .bind(path.as_str())
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("read verification group", e))?;
    let recorded: Option<Vec<u8>> = saved
        .try_get("digest")
        .map_err(|e| VoomError::database_context("verification group digest", e))?;
    match (recorded, checked_u64(&saved, "attempted")?) {
        (Some(previous), 1) if previous.as_slice() == digest => Ok(true),
        (None, 0) => Ok(false),
        _ => Err(VoomError::database(
            "verification group contradicts prior attempts",
        )),
    }
}

impl SqliteScanSessionRepo {
    /// Return the selected group and the indexed sighting that supports it.
    pub async fn pinned_group_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
        revision: ScanSessionId,
    ) -> Result<(InventoryGroup, ScanSessionId), VoomError> {
        let ScanScope::Verify(path) = &session.scope else {
            return Err(VoomError::database(
                "group requested for a non-verification scan",
            ));
        };
        let source = self
            .mutation_session_in_tx(tx, revision)
            .await?
            .ok_or_else(|| VoomError::database("missing inventory revision"))?;
        let bound = self.inventory_lease_in_tx(tx, &source).await?;
        let group = historical_group_in_tx(tx, &source, path).await?;
        if source.scope != ScanScope::Inventory
            || source.status != ScanSessionStatus::Succeeded
            || source.storage_root_id != session.storage_root_id
            || bound.is_none()
            || revision >= session.id
        {
            return Err(VoomError::database("invalid verification revision"));
        }
        let row = sqlx::query(
            "SELECT id FROM inventory_entries
             WHERE storage_root_id=? AND provider_relative_locator=?",
        )
        .bind(i64_from_u64(
            session.storage_root_id.0,
            "verification root",
        )?)
        .bind(path.as_str())
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("verification entry", e))?;
        let item =
            Self::inventory_target_in_tx(tx, InventoryEntryId(checked_u64(&row, "id")?)).await?;
        if source.owner_node_id != session.owner_node_id
            || source.root_epoch != session.root_epoch
            || item.membership_session_id != Some(revision)
        {
            return Err(superseded());
        }
        Ok((group, item.last_session_id))
    }

    pub async fn pin_membership_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
        revision: ScanSessionId,
        last_sighting: ScanSessionId,
        ticket: TicketId,
        digest: &[u8; 32],
    ) -> Result<(), VoomError> {
        // An eligible sighting after the inventory is a verification of
        // that revision. Its pin must agree even for a valid empty group.
        if last_sighting != revision {
            let invalid =
                || VoomError::database("indexed verification contradicts inventory group");
            let prior = self
                .mutation_session_in_tx(tx, last_sighting)
                .await?
                .ok_or_else(invalid)?;
            let pin = Self::verification_pin_in_tx(tx, &prior)
                .await?
                .ok_or_else(invalid)?;
            if prior.scope != session.scope
                || prior.storage_root_id != session.storage_root_id
                || prior.owner_node_id != session.owner_node_id
                || prior.root_epoch != session.root_epoch
                || pin.inventory_session_id != revision
                || &pin.digest != digest
            {
                return Err(invalid());
            }
        }
        let ScanScope::Verify(path) = &session.scope else {
            return Err(VoomError::database("cannot pin a non-verification scan"));
        };
        let assigned = already_assigned(tx, revision, path, digest).await?;
        let revision = i64_from_u64(revision.0, "verification revision")?;
        if !assigned {
            sqlx::query(
                "INSERT INTO verification_groups(inventory_session_id,primary_locator,digest)
                    VALUES(?,?,?)",
            )
            .bind(revision)
            .bind(path.as_str())
            .bind(digest.as_slice())
            .execute(tx.raw_conn())
            .await
            .map_err(|e| VoomError::database_context("save verification group", e))?;
        }
        sqlx::query(
            "INSERT INTO verification_membership(session_id,inventory_session_id,primary_locator,ticket_id)
             VALUES(?,?,?,?)",
        )
        .bind(i64_from_u64(session.id.0, "verification session")?)
        .bind(revision)
        .bind(path.as_str())
        .bind(i64_from_u64(ticket.0, "verification ticket")?)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("pin verification membership", e))?;
        Ok(())
    }

    /// Check eligibility at admission, independent of later walks or lease liveness.
    /// Even a failed inventory displaces the prior revision. A full walk
    /// only disqualifies this path on a sighting or attributed retirement.
    /// Repeated verification can reuse the same pinned group.
    pub async fn verification_pin_in_tx(
        tx: &mut StoreTx<'_>,
        session: &ScanSession,
    ) -> Result<Option<VerificationPin>, VoomError> {
        let row = sqlx::query(
            "SELECT p.*, g.digest, t.id AS linked_ticket, l.ticket_id AS lease_ticket,
                (SELECT max(id) FROM scan_sessions
                 WHERE storage_root_id=?2 AND scope='inventory' AND id<p.session_id) AS latest_inventory,
                EXISTS(SELECT 1 FROM scan_sessions walk
                    WHERE walk.storage_root_id=?2 AND walk.scope IN ('inventory','full')
                      AND walk.id>=p.inventory_session_id AND walk.id<p.session_id
                      AND walk.root_epoch IS NOT ?3) AS changed_epoch,
                EXISTS(SELECT 1 FROM file_locations f
                    WHERE f.storage_root_id=?2 AND f.provider_relative_locator=p.primary_locator
                      AND f.retired_by_scan_session_id>p.inventory_session_id
                      AND f.retired_by_scan_session_id<p.session_id) AS retired
            FROM verification_membership p LEFT JOIN verification_groups g
              ON g.inventory_session_id=p.inventory_session_id AND g.primary_locator=p.primary_locator
            LEFT JOIN tickets t ON t.id=p.ticket_id
            LEFT JOIN leases l ON l.id=p.lease_id WHERE p.session_id=?1",
        )
        .bind(i64_from_u64(session.id.0, "verification session")?)
        .bind(i64_from_u64(session.storage_root_id.0, "verification root")?)
        .bind(i64_from_u64(session.root_epoch, "verification root epoch")?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("read verification pin", e))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let pin = decode_pin(&row, session)?;
        // Admission and revision require the same epoch. Monotonicity
        // forces even unrelated intervening walks to share it.
        if optional_scan_session_id(&row, "latest_inventory")? != Some(pin.inventory_session_id)
            || checked_u64(&row, "changed_epoch")? != 0
            || checked_u64(&row, "retired")? != 0
        {
            return Err(VoomError::database(
                "superseded verification revision at admission",
            ));
        }
        check_prior_selections(tx, session, &pin).await?;
        Ok(Some(pin))
    }

    pub async fn bind_verification_lease_in_tx(
        tx: &mut StoreTx<'_>,
        session: ScanSessionId,
        lease: LeaseId,
    ) -> Result<(), VoomError> {
        let result = sqlx::query(
            "UPDATE verification_membership SET lease_id=? WHERE session_id=? AND lease_id IS NULL",
        )
        .bind(i64_from_u64(lease.0, "verification lease")?)
        .bind(i64_from_u64(session.0, "verification session")?)
        .execute(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("bind verification lease", e))?;
        if result.rows_affected() != 1 {
            return Err(superseded());
        }
        Ok(())
    }
}
