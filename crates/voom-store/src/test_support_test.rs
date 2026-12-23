use std::sync::Arc;

use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
use tokio::sync::Notify;
use voom_test_support::TempDatabase;

use super::*;

async fn checked_pool() -> (SqlitePool, TempDatabase) {
    let database = TempDatabase::new().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&sqlite_url_for(database.path()))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE checked_values (value INTEGER CHECK (value > 0))")
        .execute(&pool)
        .await
        .unwrap();
    (pool, database)
}

async fn assert_invalid_value_is_rejected(pool: &SqlitePool) {
    let mut connection = pool
        .acquire()
        .await
        .expect("reacquire connection after constraint bypass");
    let error = sqlx::query("INSERT INTO checked_values (value) VALUES (-1)")
        .execute(&mut *connection)
        .await
        .expect_err("reacquired connection must reject invalid CHECK value");
    let message = error.to_string();
    assert!(
        message.contains("CHECK constraint failed"),
        "expected SQLite CHECK constraint rejection, got {message}"
    );
}

#[tokio::test]
async fn operation_error_restores_check_constraints_before_pool_reuse() {
    let (pool, _database) = checked_pool().await;

    let result: Result<(), sqlx::Error> = with_check_constraints_disabled(&pool, |_| {
        Box::pin(async { Err(sqlx::Error::Protocol("operation failed".to_owned())) })
    })
    .await;

    assert!(matches!(
        result,
        Err(sqlx::Error::Protocol(message)) if message == "operation failed"
    ));
    assert_invalid_value_is_rejected(&pool).await;
}

#[tokio::test]
async fn cancelled_operation_never_returns_a_tainted_connection_to_the_pool() {
    let (pool, _database) = checked_pool().await;
    let entered = Arc::new(Notify::new());
    let pending = Arc::new(Notify::new());
    let operation_entered = Arc::clone(&entered);
    let operation_pending = Arc::clone(&pending);
    let task_pool = pool.clone();

    let task = tokio::spawn(async move {
        with_check_constraints_disabled(&task_pool, move |_| {
            Box::pin(async move {
                operation_entered.notify_one();
                operation_pending.notified().await;
                Ok(())
            })
        })
        .await
    });

    entered.notified().await;
    task.abort();
    let _ = task.await;

    assert_invalid_value_is_rejected(&pool).await;
}

#[tokio::test]
async fn reset_failure_discards_the_tainted_connection() {
    let (pool, _database) = checked_pool().await;
    let result: Result<(), sqlx::Error> = with_check_constraints_disabled(&pool, |connection| {
        Box::pin(async move {
            let mut handle = connection.lock_handle().await?;
            handle.set_progress_handler(1, || false);
            Ok(())
        })
    })
    .await;

    assert!(matches!(
        result,
        Err(sqlx::Error::Database(error)) if error.message() == "interrupted"
    ));
    assert_invalid_value_is_rejected(&pool).await;
}

#[tokio::test]
async fn pool_reads_keep_oversized_id_context() {
    use voom_core::{ArtifactHandleId, EvidenceId};

    use crate::repo::media::artifacts::SqliteArtifactRepo;
    use crate::repo::media::identity::{IdentityEvidenceTarget, SqliteIdentityRepo};

    let pool = create_uninitialized_pool("sqlite::memory:").await.unwrap();
    let identity = SqliteIdentityRepo::new(crate::StorePool::wrap(&pool));
    let artifacts = SqliteArtifactRepo::new(pool.into());
    let id = u64::MAX;
    let target = IdentityEvidenceTarget::FileAsset;
    let errors = [
        (
            identity
                .get_identity_evidence(EvidenceId(id))
                .await
                .unwrap_err(),
            "voom_store::repo::media::identity::evidence: id.0",
        ),
        (
            identity
                .list_identity_evidence_by_target(target, id)
                .await
                .unwrap_err(),
            "voom_store::repo::media::identity::evidence: target_id",
        ),
        (
            identity
                .list_live_identity_evidence_by_target(target, id)
                .await
                .unwrap_err(),
            "voom_store::repo::media::identity::evidence: target_id",
        ),
        (
            artifacts
                .get_handle(ArtifactHandleId(id))
                .await
                .unwrap_err(),
            "voom_store::repo::media::artifacts::handles: id.0",
        ),
    ];
    for (error, field) in errors {
        assert!(matches!(error, VoomError::Database { .. }));
        assert!(
            error
                .to_string()
                .contains(&format!("{field}: i64 conv from {id}")),
            "{error}"
        );
    }
}
