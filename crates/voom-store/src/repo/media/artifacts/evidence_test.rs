use super::*;
use crate::repo::media::artifacts::NewArtifactVerification;

use crate::repo::media::artifacts::tests::{
    pool, sample_new_handle, source_asset_id, source_version_and_location, verification_worker,
};
use crate::repo::media::identity::{
    NewFileLocation, NewFileVersion, ProducedBy, SqliteIdentityRepo,
};
use crate::test_support::{
    ArtifactRepoTestExt as _, IdentityRepoTestExt as _, with_check_constraints_disabled,
};
use serde_json::json;
use time::OffsetDateTime;
use voom_core::{FileAssetId, FileLocationId, FileVersionId, TicketId};

const OWNER_RESOLVED_SOURCE_PATH: &str = "/owner-resolved/source.mkv";

async fn record_media_snapshot(pool: &sqlx::SqlitePool, version_id: FileVersionId) {
    sqlx::query(
        "INSERT INTO media_snapshots (file_version_id, probed_at, payload) \
         VALUES (?, '1970-01-01T00:00:00Z', '{}')",
    )
    .bind(i64::try_from(version_id.0).unwrap())
    .execute(pool)
    .await
    .unwrap();
}

async fn dependency_produced_version_and_location(
    pool: &sqlx::SqlitePool,
    identity: &SqliteIdentityRepo,
    source_version_id: FileVersionId,
) -> (FileVersionId, FileLocationId) {
    let asset_id = source_asset_id(identity, source_version_id).await;
    let version = identity
        .create_file_version(NewFileVersion {
            file_asset_id: asset_id,
            content_hash: "produced-hash".to_owned(),
            size_bytes: 2048,
            produced_by: ProducedBy::Transcode,
            produced_from_version_id: Some(source_version_id),
            created_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(pool).await.unwrap();
    let location = identity
        .create_file_location_in_tx(
            &mut tx,
            NewFileLocation {
                file_version_id: version.id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/produced.mkv",
                ),
                proof: None,
                observed_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (version.id, location.id)
}

#[tokio::test]
async fn policy_target_resolution_creates_then_reuses_active_artifact() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let (version_id, location_id) = source_version_and_location(&pool).await;
    record_media_snapshot(&pool, version_id).await;

    let mut first_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let first = repo
        .resolve_policy_artifact_target_in_tx(
            &mut first_tx,
            version_id,
            Some(location_id),
            OWNER_RESOLVED_SOURCE_PATH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    first_tx.commit().await.unwrap();

    let mut second_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let second = repo
        .resolve_policy_artifact_target_in_tx(
            &mut second_tx,
            version_id,
            Some(location_id),
            OWNER_RESOLVED_SOURCE_PATH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    second_tx.commit().await.unwrap();

    assert!(first.created_handle.is_some());
    assert!(first.created_location.is_some());
    assert_eq!(
        first.created_location.as_ref().unwrap().value,
        OWNER_RESOLVED_SOURCE_PATH
    );
    assert!(second.created_handle.is_none());
    assert!(second.created_location.is_none());
    assert_eq!(
        first.target.artifact_handle_id,
        second.target.artifact_handle_id
    );
    assert_eq!(
        first.target.artifact_location_id,
        second.target.artifact_location_id
    );
    assert_eq!(second.target.file_version_id, version_id);
    assert_eq!(second.target.file_location_id, location_id);
    assert_eq!(second.target.path, OWNER_RESOLVED_SOURCE_PATH);
    assert_eq!(second.target.size_bytes, 1024);
    assert_eq!(second.target.checksum, "source-hash");
}

#[tokio::test]
async fn policy_target_resolution_reuses_dependency_committed_handle() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let (source_version_id, _) = source_version_and_location(&pool).await;
    let (version_id, location_id) =
        dependency_produced_version_and_location(&pool, &identity, source_version_id).await;
    record_media_snapshot(&pool, version_id).await;
    let mut handle_input = sample_new_handle();
    handle_input.file_version_id = Some(source_version_id);
    handle_input.size_bytes = Some(2048);
    handle_input.checksum = Some("produced-hash".to_owned());
    let handle = repo.create_handle(handle_input).await.unwrap();
    let artifact_location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/tmp/source.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let worker_id = verification_worker(&pool).await;
    let mut verification_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let verification = repo
        .record_verification_in_tx(
            &mut verification_tx,
            NewArtifactVerification {
                artifact_handle_id: handle.id,
                artifact_location_id: artifact_location.id,
                path: artifact_location.value,
                worker_id,
                workflow_ticket_id: None,
                workflow_lease_id: None,
                status: ArtifactVerificationStatus::Succeeded,
                expected_size_bytes: 2048,
                expected_checksum: "produced-hash".to_owned(),
                observed_size_bytes: Some(2048),
                observed_checksum: Some("produced-hash".to_owned()),
                failure_class: None,
                error_code: None,
                message: None,
                report: json!({}),
                started_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    verification_tx.commit().await.unwrap();
    sqlx::query(
        "INSERT INTO artifact_commit_records \
         (artifact_handle_id, source_file_version_id, verification_id, target_path, \
          result_file_version_id, result_file_location_id, state, report, started_at, \
          promotion_started_at, finished_at, placement_intent, placement_state) \
         VALUES (?, ?, ?, '/media/source.mkv', ?, ?, 'committed', '{}', \
                 '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', \
                 'retained', 'retained')",
    )
    .bind(i64::try_from(handle.id.0).unwrap())
    .bind(i64::try_from(source_version_id.0).unwrap())
    .bind(i64::try_from(verification.id.0).unwrap())
    .bind(i64::try_from(version_id.0).unwrap())
    .bind(i64::try_from(location_id.0).unwrap())
    .execute(&pool)
    .await
    .unwrap();

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let resolved = repo
        .resolve_policy_artifact_target_in_tx(
            &mut tx,
            version_id,
            Some(location_id),
            OWNER_RESOLVED_SOURCE_PATH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(resolved.target.artifact_handle_id, handle.id);
    assert_eq!(resolved.target.file_version_id, version_id);
    assert_eq!(resolved.target.file_location_id, location_id);
    assert_eq!(resolved.target.size_bytes, 2048);
    assert_eq!(resolved.target.checksum, "produced-hash");
    assert!(resolved.created_handle.is_none());
    assert!(resolved.created_location.is_some());
}

#[tokio::test]
async fn policy_target_resolution_rejects_superseded_version() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let (version_id, location_id) = source_version_and_location(&pool).await;
    let asset_id = source_asset_id(&identity, version_id).await;
    identity
        .create_file_version(NewFileVersion {
            file_asset_id: asset_id,
            content_hash: "new-hash".to_owned(),
            size_bytes: 2048,
            produced_by: ProducedBy::Remux,
            produced_from_version_id: Some(version_id),
            created_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo
        .resolve_policy_artifact_target_in_tx(
            &mut tx,
            version_id,
            Some(location_id),
            OWNER_RESOLVED_SOURCE_PATH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Conflict(_)));
    assert!(error.to_string().contains("superseded"));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifact_handles")
        .fetch_one(&mut **tx)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn policy_target_resolution_rejects_retired_or_mismatched_location() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let (version_id, location_id) = source_version_and_location(&pool).await;
    let (_, other_location_id) = source_version_and_location(&pool).await;
    record_media_snapshot(&pool, version_id).await;

    let mut mismatched_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let mismatched = repo
        .resolve_policy_artifact_target_in_tx(
            &mut mismatched_tx,
            version_id,
            Some(other_location_id),
            OWNER_RESOLVED_SOURCE_PATH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap_err();
    mismatched_tx.rollback().await.unwrap();
    assert!(matches!(mismatched, VoomError::Conflict(_)));

    sqlx::query("UPDATE file_locations SET retired_at = '1970-01-01T00:00:01Z' WHERE id = ?")
        .bind(i64::try_from(location_id.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let mut retired_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let retired = repo
        .resolve_policy_artifact_target_in_tx(
            &mut retired_tx,
            version_id,
            Some(location_id),
            OWNER_RESOLVED_SOURCE_PATH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap_err();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM artifact_handles")
        .fetch_one(&mut **retired_tx)
        .await
        .unwrap();

    assert!(matches!(retired, VoomError::Config(_)));
    assert_eq!(count, 0);
}

#[tokio::test]
async fn policy_target_resolution_rejects_ambiguous_unpinned_local_path() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let identity = SqliteIdentityRepo::new(pool.clone().into());
    let (version_id, _) = source_version_and_location(&pool).await;
    record_media_snapshot(&pool, version_id).await;
    let mut location_tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    identity
        .create_file_location_in_tx(
            &mut location_tx,
            NewFileLocation {
                file_version_id: version_id,
                storage_root_id: crate::test_support::TEST_STORAGE_ROOT_ID,
                provider_relative_locator: crate::test_support::test_relative_locator(
                    "/media/duplicate-source.mkv",
                ),
                proof: None,
                observed_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .unwrap();
    location_tx.commit().await.unwrap();

    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    let error = repo
        .resolve_policy_artifact_target_in_tx(
            &mut tx,
            version_id,
            None,
            OWNER_RESOLVED_SOURCE_PATH,
            OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Config(_)));
    assert!(error.to_string().contains("found 2"));
}

#[tokio::test]
async fn committed_ticket_evidence_decodes_typed_joined_facts() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    let repo = SqliteArtifactRepo::new(pool.into());

    let rows = repo
        .committed_ticket_evidence(&[TicketId(1)])
        .await
        .unwrap();

    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.ticket_id, TicketId(1));
    assert_eq!(row.ticket_job_id, Some(voom_core::JobId(1)));
    assert_eq!(row.ticket_payload["branch_id"], "alpha");
    assert_eq!(row.result["commit_record_id"], 1);
    assert_eq!(
        row.commit.as_ref().unwrap().state,
        ArtifactCommitState::Committed
    );
    assert_eq!(
        row.verification.as_ref().unwrap().status,
        ArtifactVerificationStatus::Succeeded
    );
    assert_eq!(
        row.result_lease.as_ref().unwrap().state,
        crate::repo::execution::leases::LeaseState::Released
    );
    assert_eq!(row.source_file_asset_id, Some(FileAssetId(1)));
    assert_eq!(row.result_file_asset_id, Some(FileAssetId(1)));
    assert_eq!(row.location_file_version_id, Some(FileVersionId(2)));
    assert_eq!(row.snapshot_file_version_id, Some(FileVersionId(2)));
}

#[tokio::test]
async fn committed_ticket_evidence_preserves_absent_joins_and_rejects_corruption() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    sqlx::query(
        "UPDATE tickets SET result = json_set(result, '$.commit_record_id', 999) WHERE id = 1",
    )
    .execute(&pool)
    .await
    .unwrap();
    let row = repo
        .committed_ticket_evidence(&[TicketId(1)])
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(row.commit.is_none());

    with_check_constraints_disabled(&pool, |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE tickets SET result = '{' WHERE id = 1")
                .execute(&mut *connection)
                .await?;
            Ok(())
        })
    })
    .await
    .unwrap();
    let error = repo
        .committed_ticket_evidence(&[TicketId(1)])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("ticket result"));
}

#[tokio::test]
async fn verified_ticket_evidence_decodes_verification_and_optional_location() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    let repo = SqliteArtifactRepo::new(pool.into());

    let evidence = repo
        .verified_ticket_evidence(
            TicketId(1),
            voom_core::ids::ArtifactVerificationId(1),
            voom_core::ArtifactHandleId(1),
            FileLocationId(1),
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        evidence.verification.id,
        voom_core::ids::ArtifactVerificationId(1)
    );
    assert_eq!(evidence.file_version_id, Some(FileVersionId(2)));
    assert_eq!(
        evidence.storage_root_id,
        Some(crate::test_support::TEST_STORAGE_ROOT_ID)
    );
    assert_eq!(
        evidence.provider_relative_locator,
        Some(crate::test_support::test_relative_locator("/output.mkv"))
    );

    let without_location = repo
        .verified_ticket_evidence(
            TicketId(1),
            voom_core::ids::ArtifactVerificationId(1),
            voom_core::ArtifactHandleId(1),
            FileLocationId(999),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(without_location.file_version_id, None);
    assert_eq!(without_location.storage_root_id, None);
    assert_eq!(without_location.provider_relative_locator, None);
}

#[tokio::test]
async fn verified_ticket_evidence_exposes_mismatched_ticket_for_caller_validation() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    let repo = SqliteArtifactRepo::new(pool.into());

    let evidence = repo
        .verified_ticket_evidence(
            TicketId(999),
            voom_core::ids::ArtifactVerificationId(1),
            voom_core::ArtifactHandleId(1),
            FileLocationId(1),
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!(evidence.verification.workflow_ticket_id, Some(TicketId(1)));
}

#[tokio::test]
async fn verified_ticket_evidence_exposes_mismatched_handle_for_caller_validation() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    let repo = SqliteArtifactRepo::new(pool.into());

    let evidence = repo
        .verified_ticket_evidence(
            TicketId(1),
            voom_core::ids::ArtifactVerificationId(1),
            voom_core::ArtifactHandleId(2),
            FileLocationId(1),
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        evidence.verification.artifact_handle_id,
        voom_core::ArtifactHandleId(1)
    );
}

#[tokio::test]
async fn verified_ticket_evidence_rejects_negative_persisted_ticket_id() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    let mut connection = pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("UPDATE artifact_verifications SET workflow_ticket_id = -1 WHERE id = 1")
        .execute(&mut *connection)
        .await
        .unwrap();
    drop(connection);
    let repo = SqliteArtifactRepo::new(pool.into());

    let error = repo
        .verified_ticket_evidence(
            TicketId(1),
            voom_core::ids::ArtifactVerificationId(1),
            voom_core::ArtifactHandleId(1),
            FileLocationId(1),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("workflow_ticket_id"));
}

#[tokio::test]
async fn verified_ticket_evidence_rejects_negative_persisted_handle_id() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    let mut connection = pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("UPDATE artifact_verifications SET artifact_handle_id = -1 WHERE id = 1")
        .execute(&mut *connection)
        .await
        .unwrap();
    drop(connection);
    let repo = SqliteArtifactRepo::new(pool.into());

    let error = repo
        .verified_ticket_evidence(
            TicketId(1),
            voom_core::ids::ArtifactVerificationId(1),
            voom_core::ArtifactHandleId(1),
            FileLocationId(1),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("artifact_handle_id"));
}

#[tokio::test]
async fn verified_ticket_evidence_rejects_lease_owned_by_different_ticket() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    sqlx::query(
        "INSERT INTO tickets \
         (id, job_id, kind, state, priority, payload, result, max_attempts, next_eligible_at, \
          created_at, state_changed_at) \
         SELECT 2, job_id, kind, state, priority, payload, result, max_attempts, next_eligible_at, \
                created_at, state_changed_at FROM tickets WHERE id = 1",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE leases SET ticket_id = 2 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    let repo = SqliteArtifactRepo::new(pool.into());

    let error = repo
        .verified_ticket_evidence(
            TicketId(1),
            voom_core::ids::ArtifactVerificationId(1),
            voom_core::ArtifactHandleId(1),
            FileLocationId(1),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("workflow lease ticket mismatch"));
}

#[tokio::test]
async fn verified_ticket_evidence_rejects_missing_workflow_lease() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    let mut connection = pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("UPDATE artifact_verifications SET workflow_lease_id = 999 WHERE id = 1")
        .execute(&mut *connection)
        .await
        .unwrap();
    drop(connection);
    let repo = SqliteArtifactRepo::new(pool.into());

    let error = repo
        .verified_ticket_evidence(
            TicketId(1),
            voom_core::ids::ArtifactVerificationId(1),
            voom_core::ArtifactHandleId(1),
            FileLocationId(1),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("workflow lease ticket mismatch"));
}

#[tokio::test]
async fn committed_ticket_evidence_expands_outputs_and_preserves_sidecar_assets() {
    let (pool, _tmp) = pool().await;
    seed_workflow_evidence(&pool).await;
    sqlx::query("UPDATE tickets SET result = ? WHERE id = 1")
        .bind(
            json!({
                "job_id": 1,
                "ticket_id": 1,
                "lease_id": 1,
                "outputs": [
                    {
                        "source_file_version_id": 1,
                        "staged_artifact_handle_id": 1,
                        "verification_id": 1,
                        "commit_record_id": 1,
                        "result_file_version_id": 2,
                        "result_file_location_id": 1,
                        "result_media_snapshot_id": 1
                    },
                    {
                        "source_file_version_id": 1,
                        "staged_artifact_handle_id": 2,
                        "verification_id": 2,
                        "commit_record_id": 2,
                        "result_file_version_id": 3,
                        "result_file_location_id": 2,
                        "result_media_snapshot_id": 2
                    }
                ]
            })
            .to_string(),
        )
        .execute(&pool)
        .await
        .unwrap();
    let repo = SqliteArtifactRepo::new(pool.into());

    let rows = repo
        .committed_ticket_evidence(&[TicketId(1)])
        .await
        .unwrap();

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].result_file_asset_id, Some(FileAssetId(1)));
    assert_eq!(rows[1].result_file_asset_id, Some(FileAssetId(2)));
    assert_eq!(rows[0].commit.as_ref().unwrap().id.0, 1);
    assert_eq!(rows[1].commit.as_ref().unwrap().id.0, 2);
}

#[tokio::test]
async fn committed_ticket_evidence_rejects_each_corrupt_durable_kind() {
    for (statement, expected) in [
        (
            "UPDATE tickets SET payload = '{' WHERE id = 1",
            "ticket_payload",
        ),
        (
            "UPDATE artifact_commit_records SET state = 'unknown', placement_state = NULL \
             WHERE id = 1",
            "artifact_commit_records.state",
        ),
        (
            "UPDATE artifact_verifications SET status = 'unknown' WHERE id = 1",
            "artifact_verifications.status",
        ),
        (
            "UPDATE leases SET state = 'unknown' WHERE id = 1",
            "leases.state",
        ),
        (
            "UPDATE artifact_commit_records SET started_at = 'bad' WHERE id = 1",
            "parse iso8601",
        ),
    ] {
        let (pool, _tmp) = pool().await;
        seed_workflow_evidence(&pool).await;
        with_check_constraints_disabled(&pool, |connection| {
            Box::pin(async move {
                sqlx::query(statement).execute(&mut *connection).await?;
                Ok(())
            })
        })
        .await
        .unwrap();
        let error = SqliteArtifactRepo::new(pool.into())
            .committed_ticket_evidence(&[TicketId(1)])
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "got: {error}");
    }
}

async fn seed_workflow_evidence(pool: &sqlx::SqlitePool) {
    for statement in [
        "INSERT INTO jobs (id, kind, state, priority, created_at, updated_at) VALUES \
         (1, 'workflow', 'open', 0, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
        "INSERT INTO tickets (id, job_id, kind, state, priority, payload, result, max_attempts, \
         next_eligible_at, created_at, state_changed_at) VALUES \
         (1, 1, 'synthetic.workflow.operation.test', 'succeeded', 0, \
          '{\"workflow_id\":\"workflow-1-phase-0\",\"branch_id\":\"alpha\"}', \
          '{\"job_id\":1,\"ticket_id\":1,\"lease_id\":1,\"source_file_version_id\":1,\
           \"staged_artifact_handle_id\":1,\"verification_id\":1,\"commit_record_id\":1,\
           \"result_file_version_id\":2,\"result_file_location_id\":1,\
           \"result_media_snapshot_id\":1}', 1, '1970-01-01T00:00:00Z', \
          '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
        "INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at) VALUES \
         (1, 'worker', 'synthetic', 'active', '1970-01-01T00:00:00Z', \
          '1970-01-01T00:00:00Z')",
        "INSERT INTO leases (id, ticket_id, worker_id, state, acquired_at, expires_at, \
         last_heartbeat_at, ttl_seconds, release_reason, released_at) VALUES \
         (1, 1, 1, 'released', '1970-01-01T00:00:00Z', '1970-01-01T00:01:00Z', \
          '1970-01-01T00:00:00Z', 60, 'released', '1970-01-01T00:00:00Z')",
        "INSERT INTO file_assets (id, created_at) VALUES (1, '1970-01-01T00:00:00Z')",
        "INSERT INTO file_assets (id, created_at) VALUES (2, '1970-01-01T00:00:00Z')",
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
         created_at) VALUES (1, 1, 'source', 10, 'ingest', '1970-01-01T00:00:00Z')",
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
         produced_from_version_id, created_at) VALUES \
         (2, 1, 'result', 10, 'staged_commit', 1, '1970-01-01T00:00:00Z')",
        "INSERT INTO file_locations \
         (id, file_version_id, address_state, storage_root_id, provider_relative_locator, \
          observed_at) VALUES \
         (1, 2, 'rooted', 9000001, 'output.mkv', '1970-01-01T00:00:00Z')",
        "INSERT INTO file_versions (id, file_asset_id, content_hash, size_bytes, produced_by, \
         produced_from_version_id, created_at) VALUES \
         (3, 2, 'sidecar', 2, 'staged_commit', 1, '1970-01-01T00:00:00Z')",
        "INSERT INTO file_locations \
         (id, file_version_id, address_state, storage_root_id, provider_relative_locator, \
          observed_at) VALUES \
         (2, 3, 'rooted', 9000001, 'sidecar.srt', '1970-01-01T00:00:00Z')",
        "INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) VALUES \
         (1, 2, '1970-01-01T00:00:00Z', '{}')",
        "INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) VALUES \
         (2, 3, '1970-01-01T00:00:00Z', '{}')",
        "INSERT INTO artifact_handles (id, privacy_class, durability_class, allowed_access_modes, \
         mutability, file_version_id, created_at) VALUES \
         (1, 'internal', 'staging', '[]', 'immutable', 1, '1970-01-01T00:00:00Z')",
        "INSERT INTO artifact_handles (id, privacy_class, durability_class, allowed_access_modes, \
         mutability, file_version_id, created_at) VALUES \
         (2, 'internal', 'staging', '[]', 'immutable', 1, '1970-01-01T00:00:00Z')",
        "INSERT INTO artifact_locations (id, artifact_handle_id, kind, value, observed_at) VALUES \
         (1, 1, 'staging', '/staging.mkv', '1970-01-01T00:00:00Z')",
        "INSERT INTO artifact_locations (id, artifact_handle_id, kind, value, observed_at) VALUES \
         (2, 2, 'staging', '/staging.srt', '1970-01-01T00:00:00Z')",
        "INSERT INTO artifact_verifications (id, artifact_handle_id, artifact_location_id, path, \
         worker_id, workflow_ticket_id, workflow_lease_id, status, expected_size_bytes, \
         expected_checksum, observed_size_bytes, observed_checksum, report, started_at, \
         finished_at) VALUES (1, 1, 1, '/staging.mkv', 1, 1, 1, 'succeeded', 10, 'sum', \
         10, 'sum', '{}', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
        "INSERT INTO artifact_verifications (id, artifact_handle_id, artifact_location_id, path, \
         worker_id, status, expected_size_bytes, expected_checksum, observed_size_bytes, \
         observed_checksum, report, started_at, finished_at) VALUES \
         (2, 2, 2, '/staging.srt', 1, 'succeeded', 2, 'sidecar', 2, 'sidecar', '{}', \
          '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z')",
        "INSERT INTO artifact_commit_records (id, artifact_handle_id, source_file_version_id, \
         verification_id, target_path, result_file_version_id, result_file_location_id, state, \
         report, started_at, promotion_started_at, finished_at, placement_intent, \
         placement_state) VALUES \
         (1, 1, 1, 1, '/output.mkv', 2, 1, 'committed', '{}', '1970-01-01T00:00:00Z', \
          '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', 'retained', 'retained')",
        "INSERT INTO artifact_commit_records (id, artifact_handle_id, source_file_version_id, \
         verification_id, target_path, result_file_version_id, result_file_location_id, state, \
         report, started_at, promotion_started_at, finished_at, placement_intent, \
         placement_state) VALUES \
         (2, 2, 1, 2, '/sidecar.srt', 3, 2, 'committed', '{}', '1970-01-01T00:00:00Z', \
          '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', 'retained', 'retained')",
    ] {
        sqlx::query(statement).execute(pool).await.unwrap();
    }
}
