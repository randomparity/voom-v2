use super::super::Repository;
use super::super::common::{i64_from_u64, iso8601, u64_from_i64};
use super::{
    AliasProof, FileLocation, FileVersion, IdentityEvidenceTarget, LocationProof,
    NewIdentityEvidence, RenameProof, SqliteIdentityRepo, get_file_location_in_tx,
    get_file_version_in_tx, insert_file_location, insert_file_location_with_raw_proof,
    insert_identity_evidence,
};
use crate::StorePool;
use crate::tx::begin_read_then_write;
use async_trait::async_trait;
use time::OffsetDateTime;
use voom_core::{
    EvidenceId, FileAssetId, FileLocationId, FileVersionId, ProviderRelativeLocator, StorageRootId,
    VoomError,
};
use voom_events::AssertionKind;

#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    pub storage_root_id: StorageRootId,
    pub provider_relative_locator: ProviderRelativeLocator,
    pub content_hash: String,
    pub size_bytes: u64,
    pub observed_at: OffsetDateTime,
    pub proof: Option<LocationProof>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedBytes {
    pub content_hash: String,
    pub size_bytes: u64,
}

/// The three possible outcomes `record_discovered_file_in_tx` surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    NewFileAsset {
        file_asset_id: FileAssetId,
        file_version_id: FileVersionId,
        file_location_id: FileLocationId,
        /// `Some(evidence_id)` when the new bytes' hash matched some
        /// existing `FileVersion`. The repo wrote an
        /// `identity_evidence(hash_match)` row whose `target` is the
        /// *existing* `FileAsset` (not the new one) and whose
        /// `candidate_id` is the new `FileVersion` — per spec §8.7,
        /// hash matches surface the new bytes as a candidate against
        /// the existing logical asset without collapsing identity.
        hash_match_evidence: Option<EvidenceId>,
        /// `Some(evidence_id)` when the caller supplied an
        /// `AliasProof` that failed validation: the repo recorded a
        /// `path_rule_match` evidence row against the new
        /// `FileVersion` alongside the new asset.
        path_rule_evidence: Option<EvidenceId>,
    },
    AliasAttached {
        file_version_id: FileVersionId,
        new_file_location_id: FileLocationId,
    },
}

/// Outcome of `reconcile_rename_in_tx`. Mirrors the
/// `IngestOutcome::RenameReconciled` shape from earlier spec drafts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameReconciledOutcome {
    pub file_version_id: FileVersionId,
    pub retired_location_id: FileLocationId,
    pub new_file_location_id: FileLocationId,
}

#[async_trait]
pub trait IngestRepo: Repository {
    // Ingest / rename.
    async fn record_discovered_file_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        discovered: DiscoveredFile,
        alias_proof: Option<AliasProof>,
    ) -> Result<IngestOutcome, VoomError>;
    async fn record_discovered_file(
        &self,
        discovered: DiscoveredFile,
        alias_proof: Option<AliasProof>,
    ) -> Result<IngestOutcome, VoomError>;

    /// Attach a discovered hardlink path as an additional live local
    /// `file_location` on an existing `file_version`, minting no new asset or
    /// version. The caller has already proven same-physical-object identity via
    /// `scan_file_facts` `(dev, ino)` and confirmed the version's content
    /// matches. #249.
    async fn attach_local_hardlink_location_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        file_version_id: FileVersionId,
        storage_root_id: StorageRootId,
        provider_relative_locator: &ProviderRelativeLocator,
        observed_at: OffsetDateTime,
    ) -> Result<FileLocationId, VoomError>;

    async fn reconcile_rename_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        proof: RenameProof,
        observed: ObservedBytes,
        observed_at: OffsetDateTime,
    ) -> Result<RenameReconciledOutcome, VoomError>;
    async fn reconcile_rename(
        &self,
        proof: RenameProof,
        observed: ObservedBytes,
        observed_at: OffsetDateTime,
    ) -> Result<RenameReconciledOutcome, VoomError>;
}

#[async_trait]
impl IngestRepo for SqliteIdentityRepo {
    async fn record_discovered_file_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        discovered: DiscoveredFile,
        alias_proof: Option<AliasProof>,
    ) -> Result<IngestOutcome, VoomError> {
        match alias_proof {
            None => ingest_new_file_asset(tx, &discovered, None).await,
            Some(proof) => {
                // Validate alias proof against prior live location + version.
                let validation = validate_alias_proof(tx, &discovered, &proof).await?;
                match validation {
                    AliasValidation::Match {
                        file_version_id,
                        prior_location,
                    } => {
                        // Persist the new alias location, requiring its
                        // proof bytes to match the alias_proof bytes
                        // (spec §8.7: "proof drift on alias attach").
                        verify_discovered_proof_matches_alias_proof(&discovered, &proof)?;
                        let new_location_id = insert_file_location(
                            tx,
                            file_version_id,
                            discovered.storage_root_id,
                            &discovered.provider_relative_locator,
                            discovered.proof.as_ref(),
                            discovered.observed_at,
                        )
                        .await?;
                        // Touch the prior location's epoch only on
                        // explicit operations; alias-attach leaves the
                        // prior live location intact.
                        let _ = prior_location;
                        Ok(IngestOutcome::AliasAttached {
                            file_version_id,
                            new_file_location_id: new_location_id,
                        })
                    }
                    AliasValidation::Mismatch => {
                        // Caller-supplied alias proof did not match the
                        // prior location / version. Fall through to a
                        // new FileAsset and stamp a path_rule_match
                        // evidence row referencing the new bytes.
                        ingest_new_file_asset(tx, &discovered, Some(())).await
                    }
                }
            }
        }
    }

    async fn record_discovered_file(
        &self,
        discovered: DiscoveredFile,
        alias_proof: Option<AliasProof>,
    ) -> Result<IngestOutcome, VoomError> {
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "identity: record_discovered_file",
        )
        .await?;
        let out = self
            .record_discovered_file_in_tx(&mut tx, discovered, alias_proof)
            .await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }

    async fn attach_local_hardlink_location_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        file_version_id: FileVersionId,
        storage_root_id: StorageRootId,
        provider_relative_locator: &ProviderRelativeLocator,
        observed_at: OffsetDateTime,
    ) -> Result<FileLocationId, VoomError> {
        insert_file_location(
            tx,
            file_version_id,
            storage_root_id,
            provider_relative_locator,
            None,
            observed_at,
        )
        .await
    }

    async fn reconcile_rename_in_tx<'tx>(
        &self,
        tx: &mut sqlx::Transaction<'tx, sqlx::Sqlite>,
        proof: RenameProof,
        observed: ObservedBytes,
        observed_at: OffsetDateTime,
    ) -> Result<RenameReconciledOutcome, VoomError> {
        reconcile_rename_impl(tx, &proof, &observed, observed_at).await
    }

    async fn reconcile_rename(
        &self,
        proof: RenameProof,
        observed: ObservedBytes,
        observed_at: OffsetDateTime,
    ) -> Result<RenameReconciledOutcome, VoomError> {
        let mut tx =
            begin_read_then_write(&StorePool::wrap(&self.pool), "identity: reconcile_rename")
                .await?;
        let out = self
            .reconcile_rename_in_tx(&mut tx, proof, observed, observed_at)
            .await?;
        tx.commit()
            .await
            .map_err(|e| VoomError::database_context("commit", e))?;
        Ok(out)
    }
}

/// Outcome of validating an alias proof against the prior live
/// location / version. Either everything lines up (caller proceeds to
/// `AliasAttached`) or any field disagrees (caller falls back to
/// `NewFileAsset` + `path_rule_match` evidence).
pub(super) enum AliasValidation {
    Match {
        file_version_id: FileVersionId,
        prior_location: FileLocation,
    },
    Mismatch,
}

pub(super) async fn validate_alias_proof(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    discovered: &DiscoveredFile,
    proof: &AliasProof,
) -> Result<AliasValidation, VoomError> {
    let (prior_location_id, expected_kind, expected_value) = match proof {
        AliasProof::LocalFileIdGeneration {
            file_id,
            generation,
            prior_location_id,
        } => (
            *prior_location_id,
            "file_id_generation",
            serde_json::json!({ "file_id": file_id.to_string(), "generation": generation })
                .to_string(),
        ),
        AliasProof::ObjectStoreVersion {
            bucket,
            key,
            version_id,
            prior_location_id,
        } => (
            *prior_location_id,
            "object_version_id",
            serde_json::json!({
                "bucket": bucket,
                "key": key,
                "version_id": version_id,
            })
            .to_string(),
        ),
    };
    let Some(prior) = get_file_location_in_tx(tx, prior_location_id).await? else {
        return Ok(AliasValidation::Mismatch);
    };
    if prior.retired_at.is_some() {
        return Ok(AliasValidation::Mismatch);
    }
    if prior.proof_kind.as_deref() != Some(expected_kind) {
        return Ok(AliasValidation::Mismatch);
    }
    if prior.proof_value.as_deref() != Some(expected_value.as_str()) {
        return Ok(AliasValidation::Mismatch);
    }
    let Some(version) = get_file_version_in_tx(tx, prior.file_version_id).await? else {
        return Ok(AliasValidation::Mismatch);
    };
    if version.content_hash != discovered.content_hash
        || version.size_bytes != discovered.size_bytes
    {
        return Ok(AliasValidation::Mismatch);
    }
    Ok(AliasValidation::Match {
        file_version_id: version.id,
        prior_location: prior,
    })
}

pub(super) fn verify_discovered_proof_matches_alias_proof(
    discovered: &DiscoveredFile,
    alias_proof: &AliasProof,
) -> Result<(), VoomError> {
    let Some(found) = discovered.proof.as_ref() else {
        return Err(VoomError::Conflict(
            "proof drift on alias attach: discovered.proof is None but alias_proof set".to_owned(),
        ));
    };
    let drift = match (found, alias_proof) {
        (
            LocationProof::LocalFileIdGeneration {
                file_id: fid_a,
                generation: gen_a,
            },
            AliasProof::LocalFileIdGeneration {
                file_id: fid_b,
                generation: gen_b,
                ..
            },
        ) => fid_a != fid_b || gen_a != gen_b,
        (
            LocationProof::ObjectStoreVersion {
                bucket: b_a,
                key: k_a,
                version_id: v_a,
            },
            AliasProof::ObjectStoreVersion {
                bucket: b_b,
                key: k_b,
                version_id: v_b,
                ..
            },
        ) => b_a != b_b || k_a != k_b || v_a != v_b,
        _ => true, // variant disagreement
    };
    if drift {
        return Err(VoomError::Conflict(
            "proof drift on alias attach".to_owned(),
        ));
    }
    Ok(())
}

pub(super) async fn ingest_new_file_asset(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    discovered: &DiscoveredFile,
    fallback_from_alias_mismatch: Option<()>,
) -> Result<IngestOutcome, VoomError> {
    let ts = iso8601(discovered.observed_at)?;
    let (asset_id, version_id) = insert_ingested_asset_and_version(tx, discovered, &ts).await?;
    let location_id = insert_file_location(
        tx,
        version_id,
        discovered.storage_root_id,
        &discovered.provider_relative_locator,
        discovered.proof.as_ref(),
        discovered.observed_at,
    )
    .await?;
    let hash_match_evidence = record_hash_match_evidence(tx, discovered, version_id).await?;
    let path_rule_evidence = record_path_rule_evidence(
        tx,
        discovered,
        version_id,
        fallback_from_alias_mismatch.is_some(),
    )
    .await?;
    Ok(IngestOutcome::NewFileAsset {
        file_asset_id: asset_id,
        file_version_id: version_id,
        file_location_id: location_id,
        hash_match_evidence,
        path_rule_evidence,
    })
}

pub(super) async fn insert_ingested_asset_and_version(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    discovered: &DiscoveredFile,
    observed_at: &str,
) -> Result<(FileAssetId, FileVersionId), VoomError> {
    let asset_res = sqlx::query("INSERT INTO file_assets (created_at) VALUES (?)")
        .bind(observed_at)
        .execute(&mut **tx)
        .await
        .map_err(|e| VoomError::database_context("file_assets insert", e))?;
    let asset_id = FileAssetId(u64_from_i64(
        asset_res.last_insert_rowid(),
        "file_assets.id",
    )?);
    let size_i64 = i64::try_from(discovered.size_bytes).map_err(|_| {
        VoomError::Config(format!(
            "file_versions: size_bytes {} overflows i64",
            discovered.size_bytes
        ))
    })?;
    let version_res = sqlx::query(
        "INSERT INTO file_versions \
         (file_asset_id, content_hash, size_bytes, produced_by, \
          produced_from_version_id, created_at) \
         VALUES (?, ?, ?, 'ingest', NULL, ?)",
    )
    .bind(i64_from_u64(asset_id.0, "file_versions.file_asset_id")?)
    .bind(&discovered.content_hash)
    .bind(size_i64)
    .bind(observed_at)
    .execute(&mut **tx)
    .await
    .map_err(|e| VoomError::database_context("file_versions insert", e))?;
    let version_id = FileVersionId(u64_from_i64(
        version_res.last_insert_rowid(),
        "file_versions.id",
    )?);
    Ok((asset_id, version_id))
}

pub(super) async fn record_hash_match_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    discovered: &DiscoveredFile,
    version_id: FileVersionId,
) -> Result<Option<EvidenceId>, VoomError> {
    let prior: Option<(i64, i64)> = sqlx::query_as(
        "SELECT id, file_asset_id FROM file_versions \
         WHERE content_hash = ? AND id <> ? LIMIT 1",
    )
    .bind(&discovered.content_hash)
    .bind(i64_from_u64(version_id.0, "file_versions.id")?)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| VoomError::database_context("file_versions hash-match probe", e))?;
    let Some((prior_version_raw, prior_asset_raw)) = prior else {
        return Ok(None);
    };
    let prior_version_id = FileVersionId(u64_from_i64(prior_version_raw, "file_versions.id")?);
    let prior_asset_id = FileAssetId(u64_from_i64(
        prior_asset_raw,
        "file_versions.file_asset_id",
    )?);
    insert_identity_evidence(
        tx,
        &NewIdentityEvidence {
            target_type: IdentityEvidenceTarget::FileAsset,
            target_id: prior_asset_id.0,
            assertion_type: AssertionKind::HashMatch,
            candidate_id: Some(version_id.0),
            candidate_value: None,
            provider: "voom.ingest".to_owned(),
            provider_version: "1".to_owned(),
            confidence: 1.0,
            provenance: serde_json::json!({
                "storage_root_id": discovered.storage_root_id,
                "provider_relative_locator": discovered.provider_relative_locator,
                "new_file_version_id": version_id.0,
                "matched_prior_file_version_id": prior_version_id.0,
            }),
            observed_at: discovered.observed_at,
        },
    )
    .await
    .map(Some)
}

pub(super) async fn record_path_rule_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    discovered: &DiscoveredFile,
    version_id: FileVersionId,
    alias_mismatch: bool,
) -> Result<Option<EvidenceId>, VoomError> {
    if !alias_mismatch {
        return Ok(None);
    }
    insert_identity_evidence(
        tx,
        &NewIdentityEvidence {
            target_type: IdentityEvidenceTarget::FileVersion,
            target_id: version_id.0,
            assertion_type: AssertionKind::PathRuleMatch,
            candidate_id: None,
            candidate_value: Some(discovered.provider_relative_locator.as_str().to_owned()),
            provider: "voom.ingest".to_owned(),
            provider_version: "1".to_owned(),
            confidence: 0.5,
            provenance: serde_json::json!({
                "storage_root_id": discovered.storage_root_id,
                "provider_relative_locator": discovered.provider_relative_locator,
                "alias_proof_validation": "mismatch",
            }),
            observed_at: discovered.observed_at,
        },
    )
    .await
    .map(Some)
}

pub(super) struct ResolvedRenameProof {
    prior_location_id: FileLocationId,
    storage_root_id: StorageRootId,
    provider_relative_locator: ProviderRelativeLocator,
    expected_proof_kind: &'static str,
    expected_proof_value: String,
    prior_observed_missing: bool,
}

pub(super) async fn reconcile_rename_impl(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    proof: &RenameProof,
    observed: &ObservedBytes,
    observed_at: OffsetDateTime,
) -> Result<RenameReconciledOutcome, VoomError> {
    let proof = resolve_rename_proof(proof);
    let version = validate_rename_source(tx, &proof, observed).await?;
    retire_rename_source_location(tx, proof.prior_location_id, observed_at).await?;
    let new_location_id = insert_file_location_with_raw_proof(
        tx,
        version.id,
        proof.storage_root_id,
        &proof.provider_relative_locator,
        Some(proof.expected_proof_kind),
        Some(&proof.expected_proof_value),
        observed_at,
    )
    .await?;
    record_rename_evidence(tx, &proof, new_location_id, observed_at).await?;
    Ok(RenameReconciledOutcome {
        file_version_id: version.id,
        retired_location_id: proof.prior_location_id,
        new_file_location_id: new_location_id,
    })
}

pub(super) fn resolve_rename_proof(proof: &RenameProof) -> ResolvedRenameProof {
    match proof {
        RenameProof::LocalFileIdGeneration {
            prior_location_id,
            storage_root_id,
            provider_relative_locator,
            file_id,
            generation,
            prior_path_missing,
        } => ResolvedRenameProof {
            prior_location_id: *prior_location_id,
            storage_root_id: *storage_root_id,
            provider_relative_locator: provider_relative_locator.clone(),
            expected_proof_kind: "file_id_generation",
            expected_proof_value: serde_json::json!({
                "file_id": file_id.to_string(),
                "generation": generation,
            })
            .to_string(),
            prior_observed_missing: *prior_path_missing,
        },
        RenameProof::ObjectStoreVersion {
            prior_location_id,
            storage_root_id,
            provider_relative_locator,
            bucket,
            key,
            version_id,
            prior_key_missing,
        } => ResolvedRenameProof {
            prior_location_id: *prior_location_id,
            storage_root_id: *storage_root_id,
            provider_relative_locator: provider_relative_locator.clone(),
            expected_proof_kind: "object_version_id",
            expected_proof_value: serde_json::json!({
                "bucket": bucket,
                "key": key,
                "version_id": version_id,
            })
            .to_string(),
            prior_observed_missing: *prior_key_missing,
        },
    }
}

pub(super) async fn validate_rename_source(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    proof: &ResolvedRenameProof,
    observed: &ObservedBytes,
) -> Result<FileVersion, VoomError> {
    let prior = get_file_location_in_tx(tx, proof.prior_location_id)
        .await?
        .ok_or_else(|| {
            VoomError::NotFound(format!("file_locations {}", proof.prior_location_id))
        })?;
    if prior.retired_at.is_some() {
        return Err(VoomError::Conflict(format!(
            "reconcile_rename: prior location {} already retired",
            proof.prior_location_id
        )));
    }
    if prior.proof_kind.as_deref() != Some(proof.expected_proof_kind) {
        return Err(VoomError::Conflict(format!(
            "reconcile_rename: proof_kind mismatch on {}",
            proof.prior_location_id
        )));
    }
    if prior.proof_value.as_deref() != Some(proof.expected_proof_value.as_str()) {
        return Err(VoomError::Conflict(format!(
            "reconcile_rename: proof_value mismatch on {}",
            proof.prior_location_id
        )));
    }
    if !proof.prior_observed_missing {
        return Err(VoomError::Conflict(
            "reconcile_rename: rename requires prior path missing".to_owned(),
        ));
    }
    let version = get_file_version_in_tx(tx, prior.file_version_id)
        .await?
        .ok_or_else(|| {
            VoomError::Internal(format!(
                "reconcile_rename: file_version {} vanished",
                prior.file_version_id
            ))
        })?;
    if version.content_hash != observed.content_hash {
        return Err(VoomError::Conflict(
            "reconcile_rename: hash drift during rename".to_owned(),
        ));
    }
    if version.size_bytes != observed.size_bytes {
        return Err(VoomError::Conflict(
            "reconcile_rename: size drift during rename".to_owned(),
        ));
    }
    Ok(version)
}

pub(super) async fn retire_rename_source_location(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    prior_location_id: FileLocationId,
    observed_at: OffsetDateTime,
) -> Result<(), VoomError> {
    let ts = iso8601(observed_at)?;
    let retire_res = sqlx::query(
        "UPDATE file_locations SET retired_at = ?, epoch = epoch + 1 \
         WHERE id = ? AND retired_at IS NULL",
    )
    .bind(&ts)
    .bind(i64_from_u64(
        prior_location_id.0,
        concat!(module_path!(), ": ", stringify!(prior_location_id.0)),
    )?)
    .execute(&mut **tx)
    .await
    .map_err(|e| VoomError::database_context("reconcile_rename retire", e))?;
    if retire_res.rows_affected() != 1 {
        return Err(VoomError::Conflict(format!(
            "reconcile_rename: race on retire of {prior_location_id}"
        )));
    }
    Ok(())
}

pub(super) async fn record_rename_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    proof: &ResolvedRenameProof,
    new_location_id: FileLocationId,
    observed_at: OffsetDateTime,
) -> Result<(), VoomError> {
    insert_identity_evidence(
        tx,
        &NewIdentityEvidence {
            target_type: IdentityEvidenceTarget::FileLocation,
            target_id: new_location_id.0,
            assertion_type: AssertionKind::PathRuleMatch,
            candidate_id: Some(proof.prior_location_id.0),
            candidate_value: Some(proof.provider_relative_locator.as_str().to_owned()),
            provider: "voom.rename_reconcile".to_owned(),
            provider_version: "1".to_owned(),
            confidence: 1.0,
            provenance: serde_json::json!({
                "prior_location_id": proof.prior_location_id.0,
                "new_location_id": new_location_id.0,
                "storage_root_id": proof.storage_root_id,
            }),
            observed_at,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "ingest_test.rs"]
mod tests;
