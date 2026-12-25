#![expect(clippy::unwrap_used, reason = "tests unwrap fallible fixtures")]

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use tower::ServiceExt;
use voom_control_plane::{ControlPlane, HealthPlane};
use voom_store::test_support::sqlite_url_for;
use voom_test_support::commit_node::SimulatedOwnerNode;

use crate::router_with_control_plane;

const OPEN: &str = "/v1/original-swap/open";
const REPORT: &str = "/v1/original-swap/1/report";

/// The status and the body of the answer.
async fn post(app: &axum::Router, path: &str, token: &str, body: &Value) -> (StatusCode, Value) {
    let request = Request::post(path)
        .header(
            "x-voom-protocol-version",
            voom_core::PROTOCOL_VERSION.to_string(),
        )
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header("x-voom-idempotency-key", "key")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn an_agent_gets_its_moves_and_reports_them() {
    let database = voom_test_support::TempDatabase::new().unwrap();
    let url = sqlite_url_for(database.path());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    voom_store::test_support::seed_synthetic_rooted_locations(&pool, 1, 2)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO original_swaps (id, state, file_asset_id, original_version_id, \
             converted_version_id, check_ticket_id, storage_root_id, original_locator, \
             held_locator, converted_root_id, converted_locator, title_locator, undone_locator, \
             requested_at, changed_at) \
         SELECT 1, 'replacing', 1, 1, 2, 1, id, 'synthetic-1.mkv', 'h', id, 'synthetic-2.mkv', \
             'synthetic-1.mkv', 'u', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z' \
         FROM library_roots",
    )
    .execute(&pool)
    .await
    .unwrap();
    let node = SimulatedOwnerNode::new().unwrap();
    node.install(&pool).await.unwrap();
    let app = router_with_control_plane(
        HealthPlane::open(&url).await.unwrap(),
        ControlPlane::open(&url).await.unwrap(),
    );
    let token = node.token.expose_secret();
    let who = json!({
        "node_id": node.node_id, "incarnation_id": node.incarnation_id,
        "storage": [{"storage_root_id": 1, "total_bytes": 9, "free_bytes": 1}],
    });
    let report = json!({
        "node_id": node.node_id, "incarnation_id": node.incarnation_id, "epoch": 0,
        "result": "done",
    });

    for path in [OPEN, REPORT] {
        let body = if path == OPEN { &who } else { &report };
        let (status, _) = post(&app, path, "voom-node-v1.wrong", body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = post(&app, path, token, &json!({"more": 1})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "BAD_ARGS");
    }
    let (status, body) = post(&app, OPEN, token, &who).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["swaps"][0]["swap_id"], 1);
    assert_eq!(body["data"]["swaps"][0]["action"], "replace");
    assert_eq!(body["data"]["deletion"], Value::Null);
    let (status, body) = post(&app, REPORT, token, &report).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["swap_id"], 1);
    let (_, body) = post(&app, OPEN, token, &who).await;
    assert_eq!(body["data"]["swaps"], json!([]));
    let (status, _) = post(&app, "/v1/original-swap/x/report", token, &report).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post(&app, "/v1/original-swap/9/report", token, &report).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
