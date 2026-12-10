use std::future::Future;

use time::OffsetDateTime;
use voom_core::{EvidenceId, VoomError};

use crate::StorePool;
use crate::repo::common::i64_from_u64;
use crate::repo::media::identity::{
    FileAsset, FileVersion, IdentityEvidence, IdentityEvidenceTarget, MediaVariant, MediaWork,
    NewFileVersion, NewMediaVariant, NewMediaWork, ObservedBytes, RenameProof,
    RenameReconciledOutcome, SELECT_IDENTITY_EVIDENCE_COLS, SqliteIdentityRepo,
    row_to_identity_evidence,
};
use crate::tx::{begin_read_then_write, begin_write_first};

/// Single-operation identity fixtures backed by the repository's pool.
pub trait IdentityRepoTestExt {
    fn create_file_asset(
        &self,
        created_at: OffsetDateTime,
    ) -> impl Future<Output = Result<FileAsset, VoomError>> + Send;

    fn create_file_version(
        &self,
        input: NewFileVersion,
    ) -> impl Future<Output = Result<FileVersion, VoomError>> + Send;

    fn create_media_work(
        &self,
        input: NewMediaWork,
    ) -> impl Future<Output = Result<MediaWork, VoomError>> + Send;

    fn create_media_variant(
        &self,
        input: NewMediaVariant,
    ) -> impl Future<Output = Result<MediaVariant, VoomError>> + Send;

    fn reconcile_rename(
        &self,
        proof: RenameProof,
        observed: ObservedBytes,
        observed_at: OffsetDateTime,
    ) -> impl Future<Output = Result<RenameReconciledOutcome, VoomError>> + Send;

    fn get_identity_evidence(
        &self,
        id: EvidenceId,
    ) -> impl Future<Output = Result<Option<IdentityEvidence>, VoomError>> + Send;

    fn list_identity_evidence_by_target(
        &self,
        target_type: IdentityEvidenceTarget,
        target_id: u64,
    ) -> impl Future<Output = Result<Vec<IdentityEvidence>, VoomError>> + Send;

    fn list_live_identity_evidence_by_target(
        &self,
        target_type: IdentityEvidenceTarget,
        target_id: u64,
    ) -> impl Future<Output = Result<Vec<IdentityEvidence>, VoomError>> + Send;
}

impl IdentityRepoTestExt for SqliteIdentityRepo {
    async fn create_file_asset(&self, created_at: OffsetDateTime) -> Result<FileAsset, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(self.pool_for_test()),
            "identity: create_file_asset",
        )
        .await?;
        let out = self.create_file_asset_in_tx(&mut tx, created_at).await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn create_file_version(&self, input: NewFileVersion) -> Result<FileVersion, VoomError> {
        let mut tx = begin_read_then_write(
            &StorePool::wrap(self.pool_for_test()),
            "identity: create_file_version",
        )
        .await?;
        let out = self.create_file_version_in_tx(&mut tx, input).await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn create_media_work(&self, input: NewMediaWork) -> Result<MediaWork, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(self.pool_for_test()),
            "identity: create_media_work",
        )
        .await?;
        let out = self.create_media_work_in_tx(&mut tx, input).await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn create_media_variant(
        &self,
        input: NewMediaVariant,
    ) -> Result<MediaVariant, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(self.pool_for_test()),
            "identity: create_media_variant",
        )
        .await?;
        let out = self.create_media_variant_in_tx(&mut tx, input).await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn reconcile_rename(
        &self,
        proof: RenameProof,
        observed: ObservedBytes,
        observed_at: OffsetDateTime,
    ) -> Result<RenameReconciledOutcome, VoomError> {
        let mut tx = begin_read_then_write(
            &StorePool::wrap(self.pool_for_test()),
            "identity: reconcile_rename",
        )
        .await?;
        let out = self
            .reconcile_rename_in_tx(&mut tx, proof, observed, observed_at)
            .await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn get_identity_evidence(
        &self,
        id: EvidenceId,
    ) -> Result<Option<IdentityEvidence>, VoomError> {
        let row = sqlx::query(SELECT_IDENTITY_EVIDENCE_COLS)
            .bind(i64_from_u64(
                id.0,
                "voom_store::repo::media::identity::evidence: id.0",
            )?)
            .fetch_optional(self.pool_for_test())
            .await
            .map_err(|e| VoomError::database_context("identity_evidence get", e))?;
        row.as_ref().map(row_to_identity_evidence).transpose()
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
            "voom_store::repo::media::identity::evidence: target_id",
        )?)
        .fetch_all(self.pool_for_test())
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
            "voom_store::repo::media::identity::evidence: target_id",
        )?)
        .fetch_all(self.pool_for_test())
        .await
        .map_err(|e| VoomError::database_context("identity_evidence list live", e))?;
        rows.iter().map(row_to_identity_evidence).collect()
    }
}
