use super::*;
use crate::StorePool;
use crate::test_support::{IdentityRepoTestExt as _, T0, fresh_initialized_pool_at};
use voom_core::FileAssetId;
use voom_core::FileVersionId;

pub(super) async fn fresh() -> (SqliteIdentityRepo, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let pool = fresh_initialized_pool_at(tmp.path()).await.unwrap();
    (SqliteIdentityRepo::new(pool.into()), tmp)
}

pub(super) async fn create_location(
    repo: &SqliteIdentityRepo,
    version_id: FileVersionId,
    _kind: (),
    value: &str,
) -> FileLocation {
    let mut tx = crate::tx::begin_write_first(&StorePool::wrap(&repo.pool), "identity test helper")
        .await
        .unwrap();
    let location = repo
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: version_id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(value),
                proof: None,
                observed_at: T0,
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    location
}

pub(super) async fn create_version(
    repo: &SqliteIdentityRepo,
    asset_id: FileAssetId,
    hash: &str,
    parent: Option<FileVersionId>,
) -> FileVersion {
    repo.create_file_version(NewFileVersion {
        file_asset_id: asset_id,
        content_hash: hash.to_owned(),
        size_bytes: 1,
        produced_by: if parent.is_some() {
            ProducedBy::Transcode
        } else {
            ProducedBy::Ingest
        },
        produced_from_version_id: parent,
        created_at: T0,
    })
    .await
    .unwrap()
}
