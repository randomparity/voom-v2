//! Debt 0007: a bearer token that does not verify is refused before any
//! `BEGIN IMMEDIATE`, so a caller without credentials cannot queue on the
//! write lock. Each test holds the write lock on a second connection; a request
//! that tried to take it would wait out `busy_timeout` instead of returning.

use std::time::Duration;

use secrecy::SecretString;
use serde_json::json;
use sqlx::{Sqlite, Transaction};
use voom_core::{ErrorCode, NodeId, NodeIncarnationId, ScanSessionId};
use voom_store::repo::execution::nodes::NodeKind;
use voom_store::tx::begin_read_then_write;

use crate::ControlPlane;
use crate::artifact_commit::RemoteCommitIntentsOpenInput;
use crate::cases::workers::nodes::RegisterNodeInput;
use crate::scan::RemoteScanStartInput;

use crate::execution::RemoteNodeHeartbeatInput;

const REFUSAL_DEADLINE: Duration = Duration::from_secs(5);
const WAITING_PROBE: Duration = Duration::from_millis(500);
const INCARNATION: &str = "0123456789abcdef0123456789abcdef";

struct Fixture {
    cp: ControlPlane,
    node_id: NodeId,
    token: SecretString,
    writer: Transaction<'static, Sqlite>,
    _database: voom_test_support::TempDatabase,
}

async fn fixture() -> Fixture {
    let database = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", database.path().display());
    voom_store::init(&url).await.unwrap();
    let cp = ControlPlane::open(&url).await.unwrap();
    let registered = cp
        .register_node(RegisterNodeInput {
            name: "preauth-node".to_owned(),
            kind: NodeKind::Remote,
            heartbeat_ttl_seconds: 30,
            metadata: json!({}),
        })
        .await
        .unwrap();
    let writer_pool = voom_store::connect(&url).await.unwrap();
    let writer = begin_read_then_write(&writer_pool, "test: hold the write lock")
        .await
        .unwrap();
    Fixture {
        cp,
        node_id: registered.node.id,
        token: registered.token,
        writer,
        _database: database,
    }
}

fn bogus() -> SecretString {
    SecretString::from("not-the-node-token".to_owned())
}

fn incarnation() -> NodeIncarnationId {
    INCARNATION.parse().unwrap()
}

async fn refused_promptly<T: std::fmt::Debug>(
    attempt: impl std::future::Future<Output = Result<T, voom_core::VoomError>>,
) {
    let settled = tokio::time::timeout(REFUSAL_DEADLINE, attempt).await;
    assert!(settled.is_ok(), "a bogus token waited on the write lock");
    let error = settled.unwrap().unwrap_err();
    assert_eq!(error.error_code(), ErrorCode::Unauthorized, "{error}");
}

#[tokio::test]
async fn bogus_token_is_refused_while_another_writer_holds_the_lock() {
    let fixture = fixture().await;

    refused_promptly(fixture.cp.begin_authenticated_remote_tx(
        "test: bogus token",
        fixture.node_id,
        &bogus(),
    ))
    .await;
    refused_promptly(fixture.cp.begin_authenticated_remote_tx(
        "test: unknown node",
        NodeId(fixture.node_id.0 + 1000),
        &fixture.token,
    ))
    .await;
}

#[tokio::test]
async fn valid_token_still_queues_on_the_write_lock() {
    let fixture = fixture().await;

    let attempt = tokio::time::timeout(
        WAITING_PROBE,
        fixture.cp.begin_authenticated_remote_tx(
            "test: valid token",
            fixture.node_id,
            &fixture.token,
        ),
    )
    .await;

    assert!(
        attempt.is_err(),
        "a verified token must still take the write lock, behind the holder"
    );
    fixture.writer.rollback().await.unwrap();
}

#[tokio::test]
async fn valid_token_opens_the_write_transaction_when_the_lock_is_free() {
    let fixture = fixture().await;
    fixture.writer.rollback().await.unwrap();

    fixture
        .cp
        .begin_authenticated_remote_tx("test: free lock", fixture.node_id, &fixture.token)
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
}

#[tokio::test]
async fn remote_entry_points_refuse_bogus_tokens_before_the_write_lock() {
    let fixture = fixture().await;

    refused_promptly(fixture.cp.remote_node_heartbeat(RemoteNodeHeartbeatInput {
        node_id: fixture.node_id,
        token: bogus(),
        incarnation_id: incarnation(),
        idempotency_key: "preauth".to_owned(),
        request_hash: "preauth-body".to_owned(),
    }))
    .await;
    refused_promptly(fixture.cp.start_scan_session(RemoteScanStartInput {
        node_id: fixture.node_id,
        scan_session_id: ScanSessionId(1),
        incarnation_id: incarnation(),
        token: bogus(),
        idempotency_key: "preauth".to_owned(),
        request_hash: "preauth-body".to_owned(),
    }))
    .await;
    refused_promptly(
        fixture
            .cp
            .remote_open_commit_intents(RemoteCommitIntentsOpenInput {
                node_id: fixture.node_id,
                token: bogus(),
                incarnation_id: incarnation(),
            }),
    )
    .await;
}
