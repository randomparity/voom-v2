use super::*;

use crate::repo::execution::workers::{NewWorker, SqliteWorkerRepo, WorkerKind};
use crate::repo::media::identity::{
    NewFileLocation, NewFileVersion, ProducedBy, SqliteIdentityRepo,
};
use crate::test_support::{
    ArtifactRepoTestExt as _, IdentityRepoTestExt as _, fresh_initialized_pool_at,
};
use serde_json::json;
use time::OffsetDateTime;
use voom_core::{ErrorCode, FailureClass, FileAssetId, FileLocationId, FileVersionId};

pub(super) async fn pool() -> (sqlx::SqlitePool, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let p = fresh_initialized_pool_at(tmp.path()).await.unwrap();
    (p, tmp)
}

pub(super) fn sample_new_handle() -> NewArtifactHandle {
    NewArtifactHandle {
        size_bytes: Some(1024),
        checksum: Some("abc".to_owned()),
        privacy_class: "internal".to_owned(),
        durability_class: "durable".to_owned(),
        allowed_access_modes: vec![
            ArtifactHandleAccessMode::Read,
            ArtifactHandleAccessMode::Write,
        ],
        mutability: "immutable".to_owned(),
        source_lineage: Some(json!({"src": "test"})),
        file_version_id: None,
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

pub(super) async fn source_version_and_location(
    pool: &sqlx::SqlitePool,
) -> (FileVersionId, FileLocationId) {
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let asset = identity
        .create_file_asset(OffsetDateTime::UNIX_EPOCH)
        .await
        .unwrap();
    let source = identity
        .create_file_version(NewFileVersion {
            file_asset_id: asset.id,
            content_hash: "source-hash".to_owned(),
            size_bytes: 1024,
            produced_by: ProducedBy::Ingest,
            produced_from_version_id: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    let source_location = identity
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: source.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(&format!(
                    "/media/source-{}.mkv",
                    source.id.0
                )),
                proof: None,
                observed_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (source.id, source_location.id)
}

pub(super) async fn verification_worker(pool: &sqlx::SqlitePool) -> voom_core::WorkerId {
    let workers = SqliteWorkerRepo::new(pool.clone().into());
    workers
        .register(NewWorker {
            name: "verifier".to_owned(),
            kind: WorkerKind::Synthetic,
            registered_at: OffsetDateTime::UNIX_EPOCH,
            node_id: None,
        })
        .await
        .unwrap()
        .id
}

pub(super) async fn create_staged_handle(
    repo: &SqliteArtifactRepo,
    source_version_id: FileVersionId,
) -> ArtifactHandle {
    let mut input = sample_new_handle();
    input.file_version_id = Some(source_version_id);
    repo.create_handle(input).await.unwrap()
}

pub(super) async fn source_asset_id(
    identity: &SqliteIdentityRepo,
    source_version_id: FileVersionId,
) -> FileAssetId {
    identity
        .get_file_version(source_version_id)
        .await
        .unwrap()
        .unwrap()
        .file_asset_id
}

#[tokio::test]
async fn artifact_handles_carries_identity_link_columns() {
    let (pool, _tmp) = pool().await;
    let cols: Vec<(String,)> =
        sqlx::query_as("SELECT name FROM pragma_table_info('artifact_handles') ORDER BY cid")
            .fetch_all(&pool)
            .await
            .unwrap();
    let names: Vec<&str> = cols.iter().map(|c| c.0.as_str()).collect();
    for required in [
        "media_work_id",
        "media_variant_id",
        "asset_bundle_id",
        "file_asset_id",
        "file_version_id",
    ] {
        assert!(
            names.contains(&required),
            "M2 artifact_handles must carry the {required} identity-link column with an FK"
        );
    }
}

#[tokio::test]
async fn artifact_projections_reject_ids_above_sqlite_integer_range() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let invalid_handle_id = ArtifactHandleId(u64::MAX);
    let invalid_location_id = ArtifactLocationId(u64::MAX);

    assert!(matches!(
        repo.handle_facts(invalid_handle_id).await.unwrap_err(),
        VoomError::Internal(_)
    ));
    assert!(matches!(
        repo.require_expected_facts(invalid_handle_id)
            .await
            .unwrap_err(),
        VoomError::Internal(_)
    ));
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    assert!(matches!(
        repo.live_location_of_kind_in_tx(
            &mut tx,
            invalid_handle_id,
            ArtifactLocationKind::Staging,
        )
            .await
            .unwrap_err(),
        VoomError::Internal(_)
    ));
    assert!(matches!(
        repo.require_live_location_in_tx(
            &mut tx,
            ArtifactHandleId(1),
            invalid_location_id,
            ArtifactLocationKind::Staging,
            "/staging/invalid.mkv",
        )
        .await
        .unwrap_err(),
        VoomError::Internal(_)
    ));
    tx.rollback().await.unwrap();
}

pub(super) fn successful_verification(
    artifact_handle_id: voom_core::ArtifactHandleId,
    artifact_location_id: voom_core::ArtifactLocationId,
    worker_id: voom_core::WorkerId,
    path: &str,
    label: &str,
    second: i64,
) -> NewArtifactVerification {
    NewArtifactVerification {
        artifact_handle_id,
        artifact_location_id,
        path: path.to_owned(),
        worker_id,
        workflow_ticket_id: None,
        workflow_lease_id: None,
        status: ArtifactVerificationStatus::Succeeded,
        expected_size_bytes: 1024,
        expected_checksum: "abc".to_owned(),
        observed_size_bytes: Some(1024),
        observed_checksum: Some("abc".to_owned()),
        failure_class: None,
        error_code: None,
        message: None,
        report: json!({"label": label}),
        started_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(second),
        finished_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(second + 1),
    }
}

pub(super) fn failed_verification(
    artifact_handle_id: voom_core::ArtifactHandleId,
    artifact_location_id: voom_core::ArtifactLocationId,
    worker_id: voom_core::WorkerId,
    path: &str,
    error_code: ErrorCode,
    second: i64,
) -> NewArtifactVerification {
    NewArtifactVerification {
        artifact_handle_id,
        artifact_location_id,
        path: path.to_owned(),
        worker_id,
        workflow_ticket_id: None,
        workflow_lease_id: None,
        status: ArtifactVerificationStatus::Failed,
        expected_size_bytes: 1024,
        expected_checksum: "abc".to_owned(),
        observed_size_bytes: None,
        observed_checksum: None,
        failure_class: Some(FailureClass::VerificationFailure),
        error_code: Some(error_code),
        message: Some("verification failed".to_owned()),
        report: json!({"error": error_code.as_str()}),
        started_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(second),
        finished_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(second + 1),
    }
}
