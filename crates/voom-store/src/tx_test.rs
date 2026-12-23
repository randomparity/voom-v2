use std::error::Error;

use sqlx::SqlitePool;

use super::*;

async fn pool_with_table() -> (StorePool, SqlitePool, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", tmp.path().display());
    let raw = crate::pool::connect_or_create(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (n INTEGER NOT NULL)")
        .execute(&raw)
        .await
        .unwrap();
    (StorePool::wrap(&raw), raw, tmp)
}

async fn count(raw: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM t")
        .fetch_one(raw)
        .await
        .unwrap()
}

#[tokio::test]
async fn commit_persists_rows() {
    let (pool, raw, _tmp) = pool_with_table().await;
    let mut tx = begin_write_first(&pool, "test").await.unwrap();
    sqlx::query("INSERT INTO t (n) VALUES (1)")
        .execute(tx.raw_conn())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(count(&raw).await, 1);
}

#[tokio::test]
async fn rollback_discards_rows() {
    let (pool, raw, _tmp) = pool_with_table().await;
    let mut tx = begin_read_then_write(&pool, "test").await.unwrap();
    sqlx::query("INSERT INTO t (n) VALUES (1)")
        .execute(tx.raw_conn())
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(count(&raw).await, 0);
}

#[tokio::test]
async fn savepoint_rolls_back_independently_of_its_parent() {
    let (pool, raw, _tmp) = pool_with_table().await;
    let mut tx = begin_serialized_read(&pool, "test").await.unwrap();
    sqlx::query("INSERT INTO t (n) VALUES (1)")
        .execute(tx.raw_conn())
        .await
        .unwrap();
    {
        let mut inner = begin_savepoint(&mut tx, "test").await.unwrap();
        sqlx::query("INSERT INTO t (n) VALUES (2)")
            .execute(&mut **inner)
            .await
            .unwrap();
        inner.rollback().await.unwrap();
    }
    {
        let mut inner = tx.savepoint().await.unwrap();
        sqlx::query("INSERT INTO t (n) VALUES (3)")
            .execute(&mut **inner)
            .await
            .unwrap();
        inner.commit().await.unwrap();
    }
    tx.commit().await.unwrap();
    let rows: Vec<i64> = sqlx::query_scalar("SELECT n FROM t ORDER BY n")
        .fetch_all(&raw)
        .await
        .unwrap();
    assert_eq!(rows, vec![1, 3]);
}

#[tokio::test]
async fn conn_runs_a_query_on_the_transaction_connection() {
    let (pool, _raw, _tmp) = pool_with_table().await;
    let mut tx = begin_read_only(&pool, "test").await.unwrap();
    let mut conn = tx.conn();
    let one: i64 = sqlx::query_scalar("SELECT 1")
        .fetch_one(conn.as_raw_mut())
        .await
        .unwrap();
    assert_eq!(one, 1);
}

#[tokio::test]
async fn commit_error_keeps_display_and_downcastable_sqlx_source() {
    let (pool, _raw, _tmp) = pool_with_table().await;
    // A deferred foreign-key violation is only checked at COMMIT.
    sqlx::query("CREATE TABLE p (id INTEGER PRIMARY KEY)")
        .execute(pool.as_raw())
        .await
        .unwrap();
    sqlx::query("CREATE TABLE c (pid INTEGER REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)")
        .execute(pool.as_raw())
        .await
        .unwrap();
    let mut tx = begin_write_first(&pool, "test").await.unwrap();
    sqlx::query("INSERT INTO c (pid) VALUES (42)")
        .execute(tx.raw_conn())
        .await
        .unwrap();
    let store_error = tx.commit().await.unwrap_err();
    let display = store_error.to_string();
    assert_eq!(display, store_error.as_raw().to_string());

    let error = VoomError::database_context("commit", store_error);
    let source = error.source().expect("source");
    let sqlx_error = source
        .downcast_ref::<sqlx::Error>()
        .expect("sqlx::Error source");
    assert_eq!(sqlx_error.to_string(), display);
    assert_eq!(
        error.to_string(),
        format!("database error: commit: {display}")
    );
}
