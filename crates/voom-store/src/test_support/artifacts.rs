use std::future::Future;

use time::OffsetDateTime;
use voom_core::{ArtifactHandleId, ArtifactLocationId, VoomError};

use crate::StorePool;
use crate::repo::common::i64_from_u64;
use crate::repo::media::artifacts::{
    ArtifactHandle, ArtifactLineage, ArtifactLocation, NewArtifactHandle, NewArtifactLineage,
    NewArtifactLocation, SqliteArtifactRepo, row_to_handle,
};
use crate::tx::begin_write_first;

/// Single-operation artifact fixtures backed by the repository's pool.
pub trait ArtifactRepoTestExt {
    fn create_handle(
        &self,
        input: NewArtifactHandle,
    ) -> impl Future<Output = Result<ArtifactHandle, VoomError>> + Send;

    fn record_location(
        &self,
        input: NewArtifactLocation,
    ) -> impl Future<Output = Result<ArtifactLocation, VoomError>> + Send;

    fn retire_location(
        &self,
        location_id: ArtifactLocationId,
        now: OffsetDateTime,
    ) -> impl Future<Output = Result<ArtifactHandleId, VoomError>> + Send;

    fn record_lineage(
        &self,
        input: NewArtifactLineage,
    ) -> impl Future<Output = Result<ArtifactLineage, VoomError>> + Send;

    fn get_handle(
        &self,
        id: ArtifactHandleId,
    ) -> impl Future<Output = Result<Option<ArtifactHandle>, VoomError>> + Send;
}

impl ArtifactRepoTestExt for SqliteArtifactRepo {
    async fn create_handle(&self, input: NewArtifactHandle) -> Result<ArtifactHandle, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(self.pool_for_test()),
            "artifacts_handles: create_handle",
        )
        .await?;
        let out = self.create_handle_in_tx(&mut tx, input).await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn record_location(
        &self,
        input: NewArtifactLocation,
    ) -> Result<ArtifactLocation, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(self.pool_for_test()),
            "artifacts_handles: record_location",
        )
        .await?;
        let out = self.record_location_in_tx(&mut tx, input).await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn retire_location(
        &self,
        location_id: ArtifactLocationId,
        now: OffsetDateTime,
    ) -> Result<ArtifactHandleId, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(self.pool_for_test()),
            "artifacts_handles: retire_location",
        )
        .await?;
        let out = self
            .retire_location_in_tx(&mut tx, location_id, now)
            .await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn record_lineage(
        &self,
        input: NewArtifactLineage,
    ) -> Result<ArtifactLineage, VoomError> {
        let mut tx = begin_write_first(
            &StorePool::wrap(self.pool_for_test()),
            "artifacts_handles: record_lineage",
        )
        .await?;
        let out = self.record_lineage_in_tx(&mut tx, input).await?;
        super::commit_fixture_write(tx, out).await
    }

    async fn get_handle(&self, id: ArtifactHandleId) -> Result<Option<ArtifactHandle>, VoomError> {
        let row = sqlx::query(
            "SELECT id, file_version_id, privacy_class, durability_class, allowed_access_modes, \
                    mutability, created_at FROM artifact_handles WHERE id = ?",
        )
        .bind(i64_from_u64(
            id.0,
            "voom_store::repo::media::artifacts::handles: id.0",
        )?)
        .fetch_optional(self.pool_for_test())
        .await
        .map_err(|e| VoomError::database_context("artifact_handles get", e))?;
        row.as_ref().map(row_to_handle).transpose()
    }
}
