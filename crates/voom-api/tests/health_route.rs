#![expect(
    clippy::unwrap_used,
    reason = "integration tests favor unwrap over plumbing Result<()> through every assertion"
)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;
use voom_api::router;
use voom_control_plane::HealthPlane;
use voom_store::test_support::{insert_synthetic_migration, sqlite_url_for};
use voom_test_support::TempDatabase;

async fn fixture_uninit() -> (TempDatabase, axum::Router) {
    let tmp = TempDatabase::new().unwrap();
    let url = sqlite_url_for(tmp.path());
    voom_store::test_support::create_uninitialized_pool(&url)
        .await
        .unwrap();
    let hp = HealthPlane::open(&url).await.unwrap();
    (tmp, router(hp))
}

async fn fixture_initialized() -> (TempDatabase, axum::Router) {
    let tmp = TempDatabase::new().unwrap();
    let url = sqlite_url_for(tmp.path());
    voom_store::init(&url).await.unwrap();
    let hp = HealthPlane::open(&url).await.unwrap();
    (tmp, router(hp))
}

#[tokio::test]
async fn health_on_uninitialized_returns_503_db_uninitialized() {
    let (_keep, app) = fixture_uninit().await;
    let res = app
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "error");
    assert_eq!(json["error"]["code"], "DB_UNINITIALIZED");
    assert!(
        json.get("local").is_none(),
        "API must NEVER include local block"
    );
}

#[tokio::test]
async fn health_on_initialized_returns_200_current() {
    let (_keep, app) = fixture_initialized().await;
    let res = app
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["data"]["db"]["status"], "current");
    assert_eq!(
        json["data"]["db"]["migration_count"],
        voom_store::expected_migrations()
    );
    assert!(
        json.get("local").is_none(),
        "API must NEVER include local block"
    );
}

#[tokio::test]
async fn health_on_too_new_db_returns_503_db_schema_too_new() {
    let tmp = TempDatabase::new().unwrap();
    let url = sqlite_url_for(tmp.path());

    voom_store::init(&url).await.unwrap();
    {
        let pool = voom_store::connect(&url).await.unwrap();
        insert_synthetic_migration(&pool, 99999, true)
            .await
            .unwrap();
    }

    let hp = HealthPlane::open(&url).await.unwrap();
    let app = router(hp);
    let res = app
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "DB_SCHEMA_TOO_NEW");
    assert!(
        json.get("local").is_none(),
        "API must NEVER include local block"
    );
}

#[tokio::test]
async fn health_with_dirty_migration_row_returns_503_db_dirty_migration() {
    // Synthesize a dirty migration: known version with success=0. sqlx will
    // refuse to migrate further, so this is a manual-recovery scenario, not
    // a rerun-init scenario. The API must surface it as a distinct error
    // code with manual-cleanup guidance.
    let tmp = TempDatabase::new().unwrap();
    let url = sqlite_url_for(tmp.path());

    voom_store::init(&url).await.unwrap();
    {
        let pool = voom_store::connect(&url).await.unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET success = 0 WHERE version = 1")
            .execute(&pool)
            .await
            .unwrap();
    }

    let hp = HealthPlane::open(&url).await.unwrap();
    let app = router(hp);
    let res = app
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "DB_DIRTY_MIGRATION");
    let hint = json["error"]["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains("Manual recovery") || hint.contains("_sqlx_migrations"),
        "Dirty hint must point at manual cleanup, not a rerun-init: {hint:?}"
    );
    assert!(
        json.get("local").is_none(),
        "API must NEVER include local block"
    );
}

#[tokio::test]
async fn health_with_corrupted_schema_meta_returns_503_db_partial_schema() {
    // Migrations applied successfully but schema_meta is missing/corrupted —
    // probe_schema surfaces a Migration error (DB_PARTIAL_SCHEMA). The router
    // must classify this as a 503 dependency failure with a recovery hint,
    // not a 500 (handler bug).
    let tmp = TempDatabase::new().unwrap();
    let url = sqlite_url_for(tmp.path());

    voom_store::init(&url).await.unwrap();
    {
        let pool = voom_store::connect(&url).await.unwrap();
        sqlx::query("DROP TABLE schema_meta")
            .execute(&pool)
            .await
            .unwrap();
    }

    let hp = HealthPlane::open(&url).await.unwrap();
    let app = router(hp);
    let res = app
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "corrupted schema_meta is a dependency failure, not an internal server error"
    );

    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "DB_PARTIAL_SCHEMA");
    assert!(
        json["error"]["hint"].is_string(),
        "503 from known DB error codes must include a recovery hint"
    );
    assert!(
        json.get("local").is_none(),
        "API must NEVER include local block"
    );
}

#[tokio::test]
async fn health_reports_schema_change_made_after_startup_through_shared_pool() {
    let tmp = TempDatabase::new().unwrap();
    let url = sqlite_url_for(tmp.path());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    let app = router(HealthPlane::from_pool(pool.clone().into()));

    let res = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    insert_synthetic_migration(&pool, 99999, true)
        .await
        .unwrap();
    let res = app
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["code"], "DB_SCHEMA_TOO_NEW");
}
