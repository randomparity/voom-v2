use super::*;

use crate::repo::media::artifacts::tests::{
    create_staged_handle, pool, sample_new_handle, source_version_and_location,
};
use crate::test_support::{ArtifactRepoTestExt as _, with_check_constraints_disabled};
use serde_json::json;
use time::OffsetDateTime;

#[tokio::test]
async fn create_handle_returns_id() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let h = repo.create_handle(sample_new_handle()).await.unwrap();
    assert!(h.id.0 > 0);
}

#[tokio::test]
async fn list_handle_ids_pages_newest_first_by_exclusive_id() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.into());
    let first = repo.create_handle(sample_new_handle()).await.unwrap();
    let second = repo.create_handle(sample_new_handle()).await.unwrap();
    let third = repo.create_handle(sample_new_handle()).await.unwrap();

    assert_eq!(
        repo.list_handle_ids(None, Some(2)).await.unwrap(),
        vec![third.id, second.id]
    );
    assert_eq!(
        repo.list_handle_ids(Some(second.id.0), None).await.unwrap(),
        vec![first.id]
    );
}

#[tokio::test]
async fn handle_facts_preserves_optional_inspection_values() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.into());
    let mut input = sample_new_handle();
    input.size_bytes = None;
    input.checksum = None;
    let handle = repo.create_handle(input).await.unwrap();

    let facts = repo.handle_facts(handle.id).await.unwrap();

    assert_eq!(
        facts,
        ArtifactHandleFacts {
            handle,
            size_bytes: None,
            checksum: None,
        }
    );
}

#[tokio::test]
async fn handle_facts_rejects_negative_persisted_source_version_id() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let mut connection = pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("UPDATE artifact_handles SET file_version_id = -1 WHERE id = ?")
        .bind(i64::try_from(handle.id.0).unwrap())
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *connection)
        .await
        .unwrap();
    drop(connection);

    let error = repo.handle_facts(handle.id).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("file_version_id"));
}

#[tokio::test]
async fn require_expected_facts_returns_typed_values_inside_and_outside_transaction() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let (source_version_id, _) = source_version_and_location(&pool).await;
    let handle = create_staged_handle(&repo, source_version_id).await;
    let expected = ArtifactExpectedFacts {
        source_file_version_id: Some(source_version_id),
        source_file_location_id: None,
        size_bytes: 1024,
        checksum: "abc".to_owned(),
    };

    assert_eq!(
        repo.require_expected_facts(handle.id).await.unwrap(),
        expected
    );
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();
    assert_eq!(
        repo.require_expected_facts_in_tx(&mut tx, handle.id)
            .await
            .unwrap(),
        expected
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn require_expected_facts_rejects_missing_size_and_checksum_with_context() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.into());
    for (size_bytes, checksum, missing_field) in [
        (None, Some("abc".to_owned()), "size_bytes"),
        (Some(1024), None, "checksum"),
        (None, None, "size_bytes"),
    ] {
        let mut input = sample_new_handle();
        input.size_bytes = size_bytes;
        input.checksum = checksum;
        let handle = repo.create_handle(input).await.unwrap();

        let error = repo.require_expected_facts(handle.id).await.unwrap_err();

        assert!(matches!(error, VoomError::Config(_)));
        assert!(error.to_string().contains(&handle.id.to_string()));
        assert!(error.to_string().contains(missing_field));
    }
}

#[tokio::test]
async fn require_expected_facts_rejects_negative_persisted_size_as_database_error() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    sqlx::query("UPDATE artifact_handles SET size_bytes = -1 WHERE id = ?")
        .bind(i64::try_from(handle.id.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let error = repo.require_expected_facts(handle.id).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("size_bytes"));
}

#[tokio::test]
async fn get_handle_rejects_unknown_persisted_access_mode() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    sqlx::query(
        "UPDATE artifact_handles SET allowed_access_modes = '[\"read\",\"future_mode\"]' \
         WHERE id = ?",
    )
    .bind(i64::try_from(handle.id.0).unwrap())
    .execute(&pool)
    .await
    .unwrap();

    let error = repo.get_handle(handle.id).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("allowed_access_modes"));
}

#[tokio::test]
async fn get_handle_rejects_malformed_persisted_access_modes() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let handle_id = i64::try_from(handle.id.0).unwrap();
    with_check_constraints_disabled(&pool, move |connection| {
        Box::pin(async move {
            sqlx::query(
                "UPDATE artifact_handles SET allowed_access_modes = 'not-json' WHERE id = ?",
            )
            .bind(handle_id)
            .execute(&mut *connection)
            .await?;
            Ok(())
        })
    })
    .await
    .unwrap();

    let error = repo.get_handle(handle.id).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("allowed_access_modes"));
}

#[tokio::test]
async fn list_locations_rejects_unknown_persisted_kind() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/out.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let location_id = i64::try_from(location.id.0).unwrap();
    with_check_constraints_disabled(&pool, move |connection| {
        Box::pin(async move {
            sqlx::query("UPDATE artifact_locations SET kind = 'future_kind' WHERE id = ?")
                .bind(location_id)
                .execute(&mut *connection)
                .await?;
            Ok(())
        })
    })
    .await
    .unwrap();

    let error = repo.list_locations_for_handle(handle.id).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("artifact_locations.kind"));
}

#[tokio::test]
async fn require_expected_facts_rejects_negative_size_before_missing_checksum() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    sqlx::query("UPDATE artifact_handles SET size_bytes = -1, checksum = NULL WHERE id = ?")
        .bind(i64::try_from(handle.id.0).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let error = repo.require_expected_facts(handle.id).await.unwrap_err();

    assert!(matches!(error, VoomError::Database { .. }));
    assert!(error.to_string().contains("size_bytes"));
}

#[tokio::test]
async fn live_location_of_kind_selects_the_exact_single_live_location() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/exact.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    assert_eq!(
        repo.live_location_of_kind_in_tx(&mut tx, handle.id, ArtifactLocationKind::Staging)
            .await
            .unwrap(),
        Some(LiveArtifactLocation {
            id: location.id,
            kind: ArtifactLocationKind::Staging,
            value: location.value,
        })
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn live_location_of_kind_conflicts_when_multiple_locations_are_live() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    for value in ["/staging/first.mkv", "/staging/second.mkv"] {
        repo.record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: value.to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    }
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let error = repo
        .live_location_of_kind_in_tx(&mut tx, handle.id, ArtifactLocationKind::Staging)
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Conflict(_)));
    assert!(error.to_string().contains("found 2"));
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn require_live_location_rejects_retired_or_replaced_rows() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let old = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/old.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    repo.retire_location(old.id, OffsetDateTime::UNIX_EPOCH)
        .await
        .unwrap();
    repo.record_location(NewArtifactLocation {
        artifact_handle_id: handle.id,
        kind: ArtifactLocationKind::Staging,
        value: "/staging/replacement.mkv".to_owned(),
        observed_at: OffsetDateTime::UNIX_EPOCH,
    })
    .await
    .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    let error = repo
        .require_live_location_in_tx(
            &mut tx,
            handle.id,
            old.id,
            ArtifactLocationKind::Staging,
            "/staging/old.mkv",
        )
        .await
        .unwrap_err();

    assert!(matches!(error, VoomError::Config(_)));
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn require_live_location_rejects_wrong_owner_kind_and_value() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let handle = repo.create_handle(sample_new_handle()).await.unwrap();
    let other = repo.create_handle(sample_new_handle()).await.unwrap();
    let location = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: handle.id,
            kind: ArtifactLocationKind::Staging,
            value: "/staging/exact.mkv".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let mut tx = crate::test_support::begin_test_tx(&pool).await.unwrap();

    for (owner, kind, value) in [
        (
            other.id,
            ArtifactLocationKind::Staging,
            "/staging/exact.mkv",
        ),
        (
            handle.id,
            ArtifactLocationKind::LocalPath,
            "/staging/exact.mkv",
        ),
        (
            handle.id,
            ArtifactLocationKind::Staging,
            "/staging/wrong.mkv",
        ),
    ] {
        let error = repo
            .require_live_location_in_tx(&mut tx, owner, location.id, kind, value)
            .await
            .unwrap_err();
        assert!(matches!(error, VoomError::Conflict(_)));
    }
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn create_staged_handle_links_to_source_file_version() {
    let (pool, _tmp) = pool().await;
    let (source_version_id, _source_location_id) = source_version_and_location(&pool).await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());

    let mut input = sample_new_handle();
    input.file_version_id = Some(source_version_id);
    input.source_lineage = Some(json!({
        "kind": "staged_commit_source",
        "source_file_version_id": source_version_id.0,
    }));
    let handle = repo.create_handle(input).await.unwrap();

    assert_eq!(handle.file_version_id, Some(source_version_id));
    let got = repo.get_handle(handle.id).await.unwrap().unwrap();
    assert_eq!(got.file_version_id, Some(source_version_id));
}

#[tokio::test]
async fn record_location_attaches_to_handle() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let h = repo.create_handle(sample_new_handle()).await.unwrap();
    let loc = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: h.id,
            kind: ArtifactLocationKind::LocalPath,
            value: "/tmp/x".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    assert!(loc.id.0 > 0);
    let locs = repo.list_locations_for_handle(h.id).await.unwrap();
    assert_eq!(locs.len(), 1);
}

#[tokio::test]
async fn retire_location_sets_retired_at() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let h = repo.create_handle(sample_new_handle()).await.unwrap();
    let loc = repo
        .record_location(NewArtifactLocation {
            artifact_handle_id: h.id,
            kind: ArtifactLocationKind::LocalPath,
            value: "/tmp/x".to_owned(),
            observed_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let when = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
    repo.retire_location(loc.id, when).await.unwrap();
    let live = repo.list_locations_for_handle(h.id).await.unwrap();
    assert_eq!(
        live.len(),
        0,
        "retired locations excluded from live listing"
    );
}

#[tokio::test]
async fn record_lineage_links_two_handles() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let parent = repo.create_handle(sample_new_handle()).await.unwrap();
    let child = repo.create_handle(sample_new_handle()).await.unwrap();
    let edge = repo
        .record_lineage(NewArtifactLineage {
            parent_artifact_id: parent.id,
            child_artifact_id: child.id,
            operation: "transcode".to_owned(),
            recorded_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap();
    assert!(edge.id > 0);
}

#[tokio::test]
async fn record_lineage_rejects_self_edge() {
    let (pool, _tmp) = pool().await;
    let repo = SqliteArtifactRepo::new(pool.clone().into());
    let h = repo.create_handle(sample_new_handle()).await.unwrap();
    let err = repo
        .record_lineage(NewArtifactLineage {
            parent_artifact_id: h.id,
            child_artifact_id: h.id,
            operation: "noop".to_owned(),
            recorded_at: OffsetDateTime::UNIX_EPOCH,
        })
        .await
        .unwrap_err();
    // CHECK constraint rejects self-references; surfaces as Database.
    assert!(matches!(err, voom_core::VoomError::Database { .. }));
}
