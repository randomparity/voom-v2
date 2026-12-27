//! Staged groups belong to the walking session. They confer no membership (ADR 0188).
use super::{
    ScanSession, SqliteScanSessionRepo, checked_u64, i64_from_u64, iso8601,
    optional_scan_session_id, optional_u64_column, parse_iso8601, serialize_json, string_column,
};
use crate::StoreTx;
use voom_core::{
    InventoryGroup, InventoryMember, ScanScope, ScanSessionId, ScanSessionStatus, VoomError,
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
        let binding = sqlx::query(
            "SELECT s.scoped_lease_id, l.id AS lease_id FROM scan_sessions s
             LEFT JOIN leases l ON l.id=s.scoped_lease_id WHERE s.id=?",
        )
        .bind(i64_from_u64(id.0, "inventory session")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(|e| VoomError::database_context("inventory binding", e))?;
        let lease = optional_u64_column(&binding, "scoped_lease_id")?;
        if lease != optional_u64_column(&binding, "lease_id")?
            || (lease.is_some() && session.scope != ScanScope::Inventory)
        {
            return Err(VoomError::database("invalid inventory lease binding"));
        }
        if lease.is_none()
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
        validate_staged(&string_column(&row, "sidecars_json")?, observed)?;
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

fn validate_staged(json: &str, observed: super::ScanObservation) -> Result<(), VoomError> {
    let group = InventoryGroup {
        primary: InventoryMember {
            provider_relative_locator: observed.provider_relative_locator,
            provider_object_identity: observed.provider_object_identity,
            size_bytes: observed.size_bytes,
            modified_at: iso8601(observed.modified_at)?,
            kind: None,
        },
        sidecars: serde_json::from_str(json)
            .map_err(|e| VoomError::database_context("inventory sidecars", e))?,
    };
    if group.sidecars.is_empty() {
        return Err(VoomError::database("empty staged inventory association"));
    }
    group
        .validate()
        .map_err(|e| VoomError::database_context("inventory group", e))?;
    // Serde accepts positional arrays for structs. The stored format
    // requires named fields so SQLite can read the member locators.
    let _: Vec<serde_json::Map<String, serde_json::Value>> = serde_json::from_str(json)
        .map_err(|e| VoomError::database_context("inventory sidecar object", e))?;
    Ok(())
}
