use super::super::Repository;
use super::super::common::{
    i64_from_u64, iso8601, map_row_err, parse_iso8601, serialize_json, u64_from_i64,
};
use super::{IdentityEvidenceTarget, SqliteIdentityRepo};
use async_trait::async_trait;
use serde_json::Value as JsonValue;
use sqlx::Row;
use time::OffsetDateTime;
use voom_core::{EvidenceId, PolicyVersionId, VoomError};
use voom_events::AssertionKind;

#[derive(Debug, Clone)]
pub struct NewIdentityEvidence {
    pub target_type: IdentityEvidenceTarget,
    pub target_id: u64,
    pub assertion_type: AssertionKind,
    pub candidate_id: Option<u64>,
    pub candidate_value: Option<String>,
    pub provider: String,
    pub provider_version: String,
    pub confidence: f64,
    pub provenance: JsonValue,
    pub observed_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct IdentityEvidence {
    pub id: EvidenceId,
    pub target_type: IdentityEvidenceTarget,
    pub target_id: u64,
    pub assertion_type: AssertionKind,
    pub candidate_id: Option<u64>,
    pub candidate_value: Option<String>,
    pub provider: String,
    pub provider_version: String,
    pub confidence: f64,
    pub provenance: JsonValue,
    pub observed_at: OffsetDateTime,
    pub superseded_at: Option<OffsetDateTime>,
    pub superseded_by_id: Option<EvidenceId>,
    pub accepted_at: Option<OffsetDateTime>,
    pub accepted_user_id: Option<String>,
    pub accepted_policy_id: Option<u64>,
    pub pinned_file_version_ids: Option<JsonValue>,
    pub pinned_hashes: Option<JsonValue>,
    pub pinned_locations: Option<JsonValue>,
}

/// Pinned snapshot stamped onto an `identity_evidence` row at accept-time.
/// Each field is `Option<JsonValue>` so callers may omit one without
/// affecting the others.
#[derive(Debug, Clone, Default)]
pub struct AcceptedPin {
    pub file_version_ids: Option<JsonValue>,
    pub hashes: Option<JsonValue>,
    pub locations: Option<JsonValue>,
    pub policy_version_id: Option<PolicyVersionId>,
}

#[async_trait]
pub trait IdentityEvidenceRepo: Repository {
    async fn record_identity_evidence_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewIdentityEvidence,
    ) -> Result<IdentityEvidence, VoomError>;
    async fn get_identity_evidence(
        &self,
        id: EvidenceId,
    ) -> Result<Option<IdentityEvidence>, VoomError>;
    /// In-tx getter — see `get_file_version_in_tx` for rationale.
    async fn get_identity_evidence_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: EvidenceId,
    ) -> Result<Option<IdentityEvidence>, VoomError>;
    /// In-tx list — required by case handlers that need to enumerate
    /// rows the same transaction just wrote (e.g.
    /// `record_discovered_file` or `reconcile_rename` emitting
    /// evidence events).
    async fn list_identity_evidence_by_target_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        target_type: IdentityEvidenceTarget,
        target_id: u64,
    ) -> Result<Vec<IdentityEvidence>, VoomError>;
    async fn list_identity_evidence_by_target(
        &self,
        target_type: IdentityEvidenceTarget,
        target_id: u64,
    ) -> Result<Vec<IdentityEvidence>, VoomError>;
    async fn list_live_identity_evidence_by_target(
        &self,
        target_type: IdentityEvidenceTarget,
        target_id: u64,
    ) -> Result<Vec<IdentityEvidence>, VoomError>;
    async fn accept_identity_evidence_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: EvidenceId,
        actor: Option<String>,
        accepted_at: OffsetDateTime,
        pinned: AcceptedPin,
    ) -> Result<IdentityEvidence, VoomError>;
    async fn supersede_identity_evidence_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        old_id: EvidenceId,
        new_input: NewIdentityEvidence,
        superseded_at: OffsetDateTime,
    ) -> Result<IdentityEvidence, VoomError>;
}

#[async_trait]
impl IdentityEvidenceRepo for SqliteIdentityRepo {
    async fn record_identity_evidence_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        input: NewIdentityEvidence,
    ) -> Result<IdentityEvidence, VoomError> {
        let id = insert_identity_evidence(tx, &input).await?;
        get_identity_evidence_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("identity_evidence post-insert get vanished: {id}"))
        })
    }

    async fn get_identity_evidence(
        &self,
        id: EvidenceId,
    ) -> Result<Option<IdentityEvidence>, VoomError> {
        let row = sqlx::query(SELECT_IDENTITY_EVIDENCE_COLS)
            .bind(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| VoomError::database_context("identity_evidence get", e))?;
        row.as_ref().map(row_to_identity_evidence).transpose()
    }

    async fn get_identity_evidence_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: EvidenceId,
    ) -> Result<Option<IdentityEvidence>, VoomError> {
        get_identity_evidence_in_tx(tx, id).await
    }

    async fn list_identity_evidence_by_target_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        target_type: IdentityEvidenceTarget,
        target_id: u64,
    ) -> Result<Vec<IdentityEvidence>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, target_type, target_id, assertion_type, candidate_id, candidate_value, \
                    provider, provider_version, confidence, provenance, observed_at, \
                    superseded_at, superseded_by_id, accepted_at, accepted_user_id, \
                    accepted_policy_id, pinned_file_version_ids, pinned_hashes, pinned_locations \
             FROM identity_evidence WHERE target_type = ? AND target_id = ? ORDER BY id ASC",
        )
        .bind(target_type.as_str())
        .bind(i64_from_u64(
            target_id,
            concat!(module_path!(), ": ", stringify!(target_id)),
        )?)
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("identity_evidence list_in_tx", e))?;
        rows.iter().map(row_to_identity_evidence).collect()
    }

    async fn list_identity_evidence_by_target(
        &self,
        target_type: IdentityEvidenceTarget,
        target_id: u64,
    ) -> Result<Vec<IdentityEvidence>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, target_type, target_id, assertion_type, candidate_id, candidate_value, \
                    provider, provider_version, confidence, provenance, observed_at, \
                    superseded_at, superseded_by_id, accepted_at, accepted_user_id, \
                    accepted_policy_id, pinned_file_version_ids, pinned_hashes, pinned_locations \
             FROM identity_evidence WHERE target_type = ? AND target_id = ? ORDER BY id ASC",
        )
        .bind(target_type.as_str())
        .bind(i64_from_u64(
            target_id,
            concat!(module_path!(), ": ", stringify!(target_id)),
        )?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("identity_evidence list", e))?;
        rows.iter().map(row_to_identity_evidence).collect()
    }

    async fn list_live_identity_evidence_by_target(
        &self,
        target_type: IdentityEvidenceTarget,
        target_id: u64,
    ) -> Result<Vec<IdentityEvidence>, VoomError> {
        let rows = sqlx::query(
            "SELECT id, target_type, target_id, assertion_type, candidate_id, candidate_value, \
                    provider, provider_version, confidence, provenance, observed_at, \
                    superseded_at, superseded_by_id, accepted_at, accepted_user_id, \
                    accepted_policy_id, pinned_file_version_ids, pinned_hashes, pinned_locations \
             FROM identity_evidence WHERE target_type = ? AND target_id = ? \
                                       AND superseded_at IS NULL ORDER BY id ASC",
        )
        .bind(target_type.as_str())
        .bind(i64_from_u64(
            target_id,
            concat!(module_path!(), ": ", stringify!(target_id)),
        )?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| VoomError::database_context("identity_evidence list live", e))?;
        rows.iter().map(row_to_identity_evidence).collect()
    }

    async fn accept_identity_evidence_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        id: EvidenceId,
        actor: Option<String>,
        accepted_at: OffsetDateTime,
        pinned: AcceptedPin,
    ) -> Result<IdentityEvidence, VoomError> {
        let ts = iso8601(accepted_at)?;
        // Pre-validate pinned JSON shape so we surface a typed error
        // rather than letting the SQL CHECK trip.
        let pinned_fv = pinned
            .file_version_ids
            .as_ref()
            .map(|v| serialize_json(v, "pinned_file_version_ids"))
            .transpose()?;
        let pinned_hashes = pinned
            .hashes
            .as_ref()
            .map(|v| serialize_json(v, "pinned_hashes"))
            .transpose()?;
        let pinned_locations = pinned
            .locations
            .as_ref()
            .map(|v| serialize_json(v, "pinned_locations"))
            .transpose()?;
        let accepted_policy_id = if let Some(id) = pinned.policy_version_id {
            ensure_policy_version_exists(tx, id).await?;
            Some(i64_from_u64(
                id.0,
                concat!(module_path!(), ": ", stringify!(id.0)),
            )?)
        } else {
            None
        };
        let res = sqlx::query(
            "UPDATE identity_evidence SET accepted_at = ?, accepted_user_id = ?, \
                 accepted_policy_id = ?, pinned_file_version_ids = ?, pinned_hashes = ?, \
                 pinned_locations = ? \
             WHERE id = ? AND accepted_at IS NULL AND superseded_at IS NULL",
        )
        .bind(&ts)
        .bind(&actor)
        .bind(accepted_policy_id)
        .bind(pinned_fv)
        .bind(pinned_hashes)
        .bind(pinned_locations)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .execute(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("identity_evidence accept", e))?;
        if res.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "identity_evidence accept: id={id} already accepted, superseded, or missing"
            )));
        }
        get_identity_evidence_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("identity_evidence post-accept get vanished: {id}"))
        })
    }

    async fn supersede_identity_evidence_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        old_id: EvidenceId,
        new_input: NewIdentityEvidence,
        superseded_at: OffsetDateTime,
    ) -> Result<IdentityEvidence, VoomError> {
        // 1. Insert the new evidence row (it carries observed_at and the
        //    full assertion payload).
        let new_id = insert_identity_evidence(tx, &new_input).await?;
        // 2. Mark the old row superseded, pointing at the new id.
        let ts = iso8601(superseded_at)?;
        let res = sqlx::query(
            "UPDATE identity_evidence SET superseded_at = ?, superseded_by_id = ? \
             WHERE id = ? AND superseded_at IS NULL",
        )
        .bind(&ts)
        .bind(i64_from_u64(
            new_id.0,
            concat!(module_path!(), ": ", stringify!(new_id.0)),
        )?)
        .bind(i64_from_u64(
            old_id.0,
            concat!(module_path!(), ": ", stringify!(old_id.0)),
        )?)
        .execute(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("identity_evidence supersede", e))?;
        if res.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "identity_evidence supersede: id={old_id} already superseded or missing"
            )));
        }
        get_identity_evidence_in_tx(tx, new_id)
            .await?
            .ok_or_else(|| {
                VoomError::Internal(format!(
                    "identity_evidence post-supersede get vanished: {new_id}"
                ))
            })
    }
}

pub(super) async fn insert_identity_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    input: &NewIdentityEvidence,
) -> Result<EvidenceId, VoomError> {
    let provenance_str = serialize_json(&input.provenance, "identity_evidence.provenance")?;
    let ts = iso8601(input.observed_at)?;
    let res = sqlx::query(
        "INSERT INTO identity_evidence \
         (target_type, target_id, assertion_type, candidate_id, candidate_value, \
          provider, provider_version, confidence, provenance, observed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(input.target_type.as_str())
    .bind(i64_from_u64(
        input.target_id,
        concat!(module_path!(), ": ", stringify!(input.target_id)),
    )?)
    .bind(input.assertion_type.as_str())
    .bind(
        input
            .candidate_id
            .map(|value| {
                i64_from_u64(
                    value,
                    concat!(module_path!(), ": ", stringify!(input.candidate_id)),
                )
            })
            .transpose()?,
    )
    .bind(&input.candidate_value)
    .bind(&input.provider)
    .bind(&input.provider_version)
    .bind(input.confidence)
    .bind(provenance_str)
    .bind(&ts)
    .execute(&mut **tx)
    .await
    .map_err(|e| VoomError::database_context("identity_evidence insert", e))?;
    Ok(EvidenceId(u64_from_i64(
        res.last_insert_rowid(),
        concat!(module_path!(), ": ", stringify!(res.last_insert_rowid())),
    )?))
}

pub(super) const SELECT_IDENTITY_EVIDENCE_COLS: &str = "SELECT id, target_type, target_id, assertion_type, candidate_id, candidate_value, \
            provider, provider_version, confidence, provenance, observed_at, \
            superseded_at, superseded_by_id, accepted_at, accepted_user_id, \
            accepted_policy_id, pinned_file_version_ids, pinned_hashes, pinned_locations \
     FROM identity_evidence WHERE id = ?";

pub(super) async fn get_identity_evidence_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: EvidenceId,
) -> Result<Option<IdentityEvidence>, VoomError> {
    let row = sqlx::query(SELECT_IDENTITY_EVIDENCE_COLS)
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("identity_evidence get_in_tx", e))?;
    row.as_ref().map(row_to_identity_evidence).transpose()
}

pub(super) async fn ensure_policy_version_exists(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: PolicyVersionId,
) -> Result<(), VoomError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM policy_versions WHERE id = ?")
        .bind(i64_from_u64(
            id.0,
            concat!(module_path!(), ": ", stringify!(id.0)),
        )?)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("policy_versions existence check", e))?;
    if exists.is_none() {
        return Err(VoomError::PolicyValidationError(format!(
            "accepted_policy_id {id} is not a policy version"
        )));
    }
    Ok(())
}

pub(super) fn row_to_identity_evidence(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<IdentityEvidence, VoomError> {
    let id: i64 = row
        .try_get("id")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let target_type: String = row
        .try_get("target_type")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let target_id: i64 = row
        .try_get("target_id")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let assertion_type: String = row
        .try_get("assertion_type")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let candidate_id: Option<i64> = row
        .try_get("candidate_id")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let candidate_value: Option<String> = row
        .try_get("candidate_value")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let provider: String = row
        .try_get("provider")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let provider_version: String = row
        .try_get("provider_version")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let confidence: f64 = row
        .try_get("confidence")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let provenance: String = row
        .try_get("provenance")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let observed_at: String = row
        .try_get("observed_at")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let superseded_at: Option<String> = row
        .try_get("superseded_at")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let superseded_by_id: Option<i64> = row
        .try_get("superseded_by_id")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let accepted_at: Option<String> = row
        .try_get("accepted_at")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let accepted_user_id: Option<String> = row
        .try_get("accepted_user_id")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let accepted_policy_id: Option<i64> = row
        .try_get("accepted_policy_id")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let pinned_fv: Option<String> = row
        .try_get("pinned_file_version_ids")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let pinned_hashes: Option<String> = row
        .try_get("pinned_hashes")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let pinned_locations: Option<String> = row
        .try_get("pinned_locations")
        .map_err(|e| map_row_err("identity_evidence", e))?;
    let provenance_v: JsonValue = serde_json::from_str(&provenance)
        .map_err(|e| VoomError::database_context("parse provenance", e))?;
    let parse_opt =
        |s: Option<String>, col: &'static str| -> Result<Option<JsonValue>, VoomError> {
            s.map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| VoomError::database_context(format!("parse {col}"), e))
        };
    Ok(IdentityEvidence {
        id: EvidenceId(u64_from_i64(id, "identity_evidence.id")?),
        target_type: IdentityEvidenceTarget::parse(&target_type)?,
        target_id: u64_from_i64(target_id, "identity_evidence.target_id")?,
        assertion_type: AssertionKind::from_str(&assertion_type)?,
        candidate_id: candidate_id
            .map(|value| u64_from_i64(value, "identity_evidence.candidate_id"))
            .transpose()?,
        candidate_value,
        provider,
        provider_version,
        confidence,
        provenance: provenance_v,
        observed_at: parse_iso8601(&observed_at)?,
        superseded_at: superseded_at.map(|s| parse_iso8601(&s)).transpose()?,
        superseded_by_id: superseded_by_id
            .map(|value| u64_from_i64(value, "identity_evidence.superseded_by_id").map(EvidenceId))
            .transpose()?,
        accepted_at: accepted_at.map(|s| parse_iso8601(&s)).transpose()?,
        accepted_user_id,
        accepted_policy_id: accepted_policy_id
            .map(|value| u64_from_i64(value, "identity_evidence.accepted_policy_id"))
            .transpose()?,
        pinned_file_version_ids: parse_opt(pinned_fv, "pinned_file_version_ids")?,
        pinned_hashes: parse_opt(pinned_hashes, "pinned_hashes")?,
        pinned_locations: parse_opt(pinned_locations, "pinned_locations")?,
    })
}

#[cfg(test)]
#[path = "evidence_test.rs"]
mod tests;
