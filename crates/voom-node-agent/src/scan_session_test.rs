//! Pump tests against a real control plane and scripted worker children
//! (ADR 0077 design C4 test plan). The control plane is the production
//! `ControlPlane` behind the production axum router, so start/batch/complete/
//! fail exercise the durable session state machine, not a mock of it.

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value as JsonValue, json};
use sqlx::SqlitePool;
use tokio::io::AsyncWriteExt;
use voom_control_plane::ControlPlane;
use voom_control_plane::execution::{
    RemoteActivateInput, RemoteWorkerDeclaration, RemoteWorkerReadinessInput,
};
use voom_control_plane::workers::RegisterNodeInput;
use voom_core::{
    ArtifactAccessMode, ErrorCode, FailureClass, LeaseId, NodeId, NodeIncarnationId, NodeKind,
    OperationKind, WorkerId, WorkerReadiness,
};
use voom_store::test_support::sqlite_url_for;
use voom_test_support::TempDatabase;
use voom_worker_protocol::{
    ClientHandle, DispatchStream, HandshakeResponse, HashFileResult, NdjsonReader,
    ObservedFileFacts, OperationRequest, OperationResponse, ProbeFileResult, ProgressFrame,
    ScanCandidate, ScanCandidateFile, WorkerCredentials,
};

use super::{pump_scan_session, require_inventory_facts};
use crate::client::{ArtifactAccessPlan, ControlPlaneClient, LeaseDispatch};
use crate::config::{AgentConfig, LoadedAgentConfig, TokenSource};
use crate::runtime::{ChildEndpoint, ChildEndpointRegistry, LeaseOutcome};
use crate::scan_session::ScanPumpContext;
use crate::tool_runs::ToolRunQueue;

const SESSION: u64 = 1;
/// `1970-01-01T00:00:00Z` — the shared fixture timestamp.
const T0: &str = "1970-01-01T00:00:00.000000000Z";
const HASH: &str = "blake3:0000000000000000000000000000000000000000000000000000000000000000";
/// Pre-read ctime the scripted hash worker reports; the guard must echo it.
const CTIME_NS: i128 = 1_793_000_000_123_456_789;

// ---------------------------------------------------------------- fixtures --

struct PumpFixture {
    _database: TempDatabase,
    root_directory: tempfile::TempDir,
    root_id: voom_core::StorageRootId,
    /// Keeps the control plane (and its pool) alive alongside the server.
    cp: ControlPlane,
    node_id: NodeId,
    /// Independent pool for raw assertions; `pool_for_test` is crate-private
    /// to the control plane.
    db: SqlitePool,
    client: ControlPlaneClient,
    incarnation_id: NodeIncarnationId,
    dispatch: LeaseDispatch,
    _server: tokio::task::JoinHandle<()>,
}

impl PumpFixture {
    fn context(&self) -> ScanPumpContext {
        let mut context = pump_context(self.node_id, self.incarnation_id);
        context.lease_id = self.dispatch.lease_id;
        context
            .storage_roots
            .insert(self.root_id.0, self.root_directory.path().to_owned());
        context.tool_runs = ToolRunQueue::start(Arc::new(self.client.clone()), self.node_id);
        context
    }

    async fn empty_scan(&self, context: &ScanPumpContext) -> (LeaseOutcome, usize) {
        self.scan(context, vec![ScanFrame::Result(0, 0)]).await
    }

    async fn scan(
        &self,
        context: &ScanPumpContext,
        frames: Vec<ScanFrame>,
    ) -> (LeaseOutcome, usize) {
        let scan = ScriptedScanWorker::new(frames);
        let registry = registry_with(
            scan.clone(),
            ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
            ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree),
        );
        let credentials = registry
            .resolve(OperationKind::ScanLibrary)
            .unwrap()
            .credentials;
        let outcome = pump_scan_session(
            &self.dispatch,
            scan.clone(),
            &credentials,
            &registry,
            &self.client,
            context,
        )
        .await;
        (outcome, scan.keys.lock().await.len())
    }
}

/// Seed a real control plane with an activated owner node and one available
/// root, request a scan run, and return the pump inputs.
/// Register one remote node and activate it with the scan worker set.
async fn seed_owner_node(cp: &ControlPlane) -> (NodeId, NodeIncarnationId, SecretString) {
    let incarnation_id: NodeIncarnationId = "0123456789abcdef0123456789abcdef".parse().unwrap();
    let registered = cp
        .register_node(RegisterNodeInput {
            name: "pump-owner".to_owned(),
            kind: NodeKind::Remote,
            heartbeat_ttl_seconds: 600,
            metadata: json!({}),
        })
        .await
        .unwrap();
    let activation = cp
        .remote_activate(RemoteActivateInput {
            storage_roots: Vec::new(),
            max_parallel_jobs: 1,
            node_id: registered.node.id,
            token: registered.token.clone(),
            idempotency_key: "activate-pump-owner".to_owned(),
            request_hash: "activate-pump-owner-body".to_owned(),
            incarnation_id,
            workers: vec![
                RemoteWorkerDeclaration {
                    logical_name: "scan".to_owned(),
                    operations: vec![OperationKind::ScanLibrary],
                    artifact_access: vec![ArtifactAccessMode::SharedMount],
                    accelerator: None,
                    max_parallel: 1,
                },
                RemoteWorkerDeclaration {
                    logical_name: "hash".to_owned(),
                    operations: vec![OperationKind::HashFile],
                    artifact_access: vec![ArtifactAccessMode::SharedMount],
                    accelerator: None,
                    max_parallel: 2,
                },
                RemoteWorkerDeclaration {
                    logical_name: "probe".to_owned(),
                    operations: vec![OperationKind::ProbeFile],
                    artifact_access: vec![ArtifactAccessMode::SharedMount],
                    accelerator: None,
                    max_parallel: 2,
                },
            ],
        })
        .await
        .unwrap();
    for worker in activation.workers {
        cp.remote_worker_readiness(RemoteWorkerReadinessInput {
            node_id: registered.node.id,
            token: registered.token.clone(),
            incarnation_id,
            worker_id: worker.worker_id,
            readiness: WorkerReadiness::Ready,
            quality_metrics: Vec::new(),
            scorers: Vec::new(),
        })
        .await
        .unwrap();
    }
    (
        registered.node.id,
        incarnation_id,
        SecretString::from(registered.token.expose_secret().to_owned()),
    )
}

/// Create one enabled movie library with an active local root owned by `node`.
async fn seeded_pump_root(
    cp: &ControlPlane,
    node_id: NodeId,
    directory: &std::path::Path,
) -> voom_core::StorageRootId {
    let library = cp
        .create_library(voom_store::repo::library::libraries::NewLibrary {
            slug: "pump".to_owned(),
            display_name: "Pump".to_owned(),
            media_kind: voom_store::repo::library::libraries::LibraryMediaKind::Movie,
            description: None,
            enabled: true,
        })
        .await
        .unwrap();
    let root = cp
        .create_library_root(voom_store::repo::library::library_roots::NewLibraryRoot {
            library_id: library.id,
            owner_node_id: node_id,
            provider_kind: voom_core::StorageProviderKind::LocalFilesystem,
            provider_locator: voom_core::ProviderLocator::new(
                directory.to_str().unwrap().to_owned(),
            )
            .unwrap(),
            display_locator: directory.display().to_string(),
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            extension_allowlist: vec![".mkv".to_owned()],
            scan_mode: voom_store::repo::library::library_roots::LibraryScanMode::ManualRecursive,
            symlink_policy: voom_store::repo::library::library_roots::SymlinkPolicy::Reject,
            hidden_file_policy: voom_store::repo::library::library_roots::HiddenFilePolicy::Ignore,
            max_depth: None,
            stability_seconds: 0,
            debounce_seconds: 0,
            default_output_root_id: None,
            default_staging_root_id: None,
            default_backup_root_id: None,
            enabled: true,
        })
        .await
        .unwrap();
    cp.activate_library_root(root.id, "pump-fixture".to_owned())
        .await
        .unwrap();
    root.id
}

async fn pump_fixture() -> PumpFixture {
    scoped_pump_fixture(false).await
}

async fn scoped_pump_fixture(inventory: bool) -> PumpFixture {
    let database = TempDatabase::new().unwrap();
    let url = sqlite_url_for(database.path());
    voom_store::init(&url).await.unwrap();
    let cp = ControlPlane::open(&url).await.unwrap();

    let (node_id, incarnation_id, node_token) = seed_owner_node(&cp).await;
    let root_directory = tempfile::tempdir().unwrap();
    let root = seeded_pump_root(&cp, node_id, root_directory.path()).await;

    let outcome = if inventory {
        cp.request_inventory(root, 600).await.unwrap()
    } else {
        cp.request_scan_run(root, 600).await.unwrap()
    };
    let voom_control_plane::scan::ScanRunOutcome::Requested(requested) = outcome else {
        unreachable!("an available fixture root requests cleanly");
    };
    let ticket = cp
        .tickets()
        .get(requested.ticket_id)
        .await
        .unwrap()
        .unwrap();

    // Serve the production API routes over loopback for the pump's client.
    let health = voom_control_plane::HealthPlane::open(&url).await.unwrap();
    let app = voom_api::router_with_control_plane(health, cp.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let config = pump_config(node_id, node_token, address);

    let assertion_pool = voom_store::connect(&url).await.unwrap();
    let root_epoch: i64 = sqlx::query_scalar("SELECT root_epoch FROM library_roots WHERE id = ?")
        .bind(i64::try_from(root.0).unwrap())
        .fetch_one(&assertion_pool)
        .await
        .unwrap();
    let access_evidence = voom_core::OwnerAccessEvidence::new(
        serde_json::from_value(ticket.payload["declared_artifact_access"].clone()).unwrap(),
        vec![voom_core::RootEpoch {
            storage_root_id: root,
            root_epoch: u64::try_from(root_epoch).unwrap(),
        }],
    )
    .unwrap();
    let mut fixture = PumpFixture {
        _database: database,
        root_directory,
        root_id: root,
        cp: cp.clone(),
        node_id,
        db: assertion_pool,
        client: ControlPlaneClient::from_config(&config).unwrap(),
        incarnation_id,
        dispatch: LeaseDispatch {
            lease_id: LeaseId(77),
            scheduler_decision_id: 1,
            ticket_id: requested.ticket_id,
            worker_id: WorkerId(3),
            operation: "scan_library".to_owned(),
            dispatch_payload: ticket.payload,
            lease_ttl_seconds: 30,
            heartbeat_after_seconds: 10,
            artifact_access_plan: ArtifactAccessPlan {
                id: 1,
                owner_node_id: Some(node_id.0),
                access_evidence: Some(access_evidence),
            },
        },
        _server: server,
    };
    if inventory {
        acquire_scan(&mut fixture).await;
    }
    fixture
}

fn pump_config(
    node_id: NodeId,
    node_token: SecretString,
    address: std::net::SocketAddr,
) -> LoadedAgentConfig {
    LoadedAgentConfig {
        config: AgentConfig {
            control_plane_url: format!("http://{address}"),
            ca_cert: None,
            node_id,
            poll_interval_ms: 50,
            lease_ttl_seconds: 30,
            progress_idle_timeout_seconds: 5,
            shutdown_grace_seconds: 1,
            node_token: TokenSource::Env {
                name: "VOOM_TEST_TOKEN".to_owned(),
            },
            probe_hash_reuse: false,
            max_parallel_jobs: 1,
            workers: Vec::new(),
            storage_roots: Vec::new(),
        },
        node_token,
    }
}

async fn acquire_scan(
    fixture: &mut PumpFixture,
) -> crate::client::RetryRequest<crate::client::AcquireRequest> {
    use crate::client::{AcquireOutcome, AcquireRequest, RetryRequest};
    let worker: i64 = sqlx::query_scalar(
        "SELECT worker_id FROM worker_capabilities WHERE operation = 'scan_library'",
    )
    .fetch_one(&fixture.db)
    .await
    .unwrap();
    let acquire = RetryRequest::new(
        format!("rooted-scan-acquire-{}", fixture.dispatch.lease_id.0),
        &AcquireRequest {
            node_id: fixture.node_id,
            worker_id: WorkerId(u64::try_from(worker).unwrap()),
            incarnation_id: fixture.incarnation_id,
            lease_ttl_seconds: 30,
        },
    )
    .unwrap();
    let AcquireOutcome::Leased(dispatch) = fixture.client.acquire(&acquire).await.unwrap() else {
        unreachable!("the owner scan must acquire");
    };
    fixture.dispatch = dispatch;
    acquire
}

fn pump_context(node_id: NodeId, incarnation_id: NodeIncarnationId) -> ScanPumpContext {
    ScanPumpContext {
        node_id: node_id.0,
        incarnation_id,
        lease_id: LeaseId(77),
        lease_ttl_ms: 30_000,
        progress_timeout: Duration::from_secs(5),
        storage_roots: std::collections::HashMap::new(),
        probe_hash_reuse: false,
        tool_runs: ToolRunQueue::closed(),
    }
}

async fn session_status(fixture: &PumpFixture) -> String {
    sqlx::query_scalar("SELECT status FROM scan_sessions WHERE id = ?")
        .bind(i64::try_from(SESSION).unwrap())
        .fetch_one(&fixture.db)
        .await
        .unwrap()
}

async fn session_counters(fixture: &PumpFixture) -> (i64, i64) {
    sqlx::query_as("SELECT batch_count, observation_count FROM scan_sessions WHERE id = ?")
        .bind(i64::try_from(SESSION).unwrap())
        .fetch_one(&fixture.db)
        .await
        .unwrap()
}

/// The single observation's evidence JSON, if any.
async fn only_evidence(fixture: &PumpFixture) -> Option<String> {
    sqlx::query_scalar("SELECT evidence_json FROM scan_observations WHERE scan_session_id = ?")
        .bind(i64::try_from(SESSION).unwrap())
        .fetch_one(&fixture.db)
        .await
        .unwrap()
}

async fn observation_count(fixture: &PumpFixture) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM scan_observations WHERE scan_session_id = ?")
        .bind(i64::try_from(SESSION).unwrap())
        .fetch_one(&fixture.db)
        .await
        .unwrap()
}

// ------------------------------------------------------- worker fakes ------

async fn write_frame(writer: &mut tokio::io::DuplexStream, frame: &ProgressFrame) {
    let mut bytes = serde_json::to_vec(frame).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
}

fn stream_for(request: &OperationRequest, reader: tokio::io::DuplexStream) -> DispatchStream {
    let reader: Pin<Box<dyn tokio::io::AsyncRead + Send + Unpin>> = Box::pin(reader);
    DispatchStream {
        response: OperationResponse {
            lease_id: request.lease_id,
            accepted_at: time::OffsetDateTime::UNIX_EPOCH,
        },
        frames: NdjsonReader::new(reader, request.lease_id),
    }
}

fn candidate(locator: &str) -> ScanCandidate {
    ScanCandidate {
        primary: ScanCandidateFile {
            provider_relative_locator: locator.to_owned(),
            provider_object_identity: "dev=1;ino=2".to_owned(),
            size_bytes: 123,
            modified_at: T0.to_owned(),
            kind: None,
        },
        sidecars: Vec::new(),
    }
}

fn sidecar_candidate(locator: &str, sidecar_locator: &str) -> ScanCandidate {
    let mut candidate = candidate(locator);
    candidate.sidecars.push(ScanCandidateFile {
        provider_relative_locator: sidecar_locator.to_owned(),
        provider_object_identity: "dev=1;ino=3".to_owned(),
        size_bytes: 45,
        modified_at: T0.to_owned(),
        kind: Some("external_subtitle".to_owned()),
    });
    candidate
}

fn agreeing_hash_result() -> HashFileResult {
    HashFileResult {
        content_hash: HASH.to_owned(),
        size_bytes: 123,
        modified_at: T0.to_owned(),
        file_key: Some(voom_core::FileKeyFacts {
            dev: 1,
            ino: 2,
            nlink: 1,
        }),
        changed_at_ns: Some(CTIME_NS),
        stability_started_at: T0.to_owned(),
        stability_confirmed_at: T0.to_owned(),
        sidecars: Vec::new(),
    }
}

fn observed_agreeing() -> ObservedFileFacts {
    ObservedFileFacts {
        size_bytes: 123,
        content_hash: HASH.to_owned(),
        modified_at: Some(T0.to_owned()),
        local_file_key: None,
    }
}

fn agreeing_probe_result(snapshot: JsonValue) -> ProbeFileResult {
    ProbeFileResult {
        status: voom_worker_protocol::ProbeFileStatus::Probed,
        provider: "test-ffprobe".to_owned(),
        provider_version: "0".to_owned(),
        pre_probe: observed_agreeing(),
        post_probe: observed_agreeing(),
        snapshot,
        hash_source: None,
    }
}

/// Fake scan worker: emits scripted candidate frames then a terminal frame.
#[derive(Debug)]
struct ScriptedScanWorker {
    frames: Vec<ScanFrame>,
    keys: tokio::sync::Mutex<Vec<String>>,
    recheck: Option<(Arc<ScriptedSingleFileWorker>, Vec<ScanFrame>)>,
}

#[derive(Debug, Clone)]
enum ScanFrame {
    Candidates(Vec<ScanCandidate>),
    /// Terminal success with `(discovered, skipped)`.
    Result(u64, u64),
    InventoryResult(u64, u64),
    /// Terminal success with one skipped path, which could not be read.
    Unread(&'static str),
    /// The storage root goes away, or leads to other storage; the next frame follows.
    ReplaceRoot(std::path::PathBuf, Option<&'static str>),
    /// The storage root cannot be read any more; the next frame follows.
    LockRoot(std::path::PathBuf, u32),
    Error(FailureClass, &'static str),
    /// The stream ends without a terminal frame.
    GoAway,
}

impl ScriptedScanWorker {
    fn new(frames: Vec<ScanFrame>) -> Arc<Self> {
        Arc::new(Self {
            frames,
            keys: tokio::sync::Mutex::default(),
            recheck: None,
        })
    }

    async fn dispatch_frames(&self, idempotency_key: &str) -> Vec<ScanFrame> {
        let mut keys = self.keys.lock().await;
        keys.push(idempotency_key.to_owned());
        match (&self.recheck, keys.len()) {
            (Some((probe, frames)), 2) => {
                assert_eq!(
                    probe.dispatches.lock().await.len(),
                    1,
                    "recheck must follow the probe"
                );
                frames.clone()
            }
            _ => self.frames.clone(),
        }
    }
}

#[async_trait::async_trait]
impl ClientHandle for ScriptedScanWorker {
    async fn handshake(
        &self,
        offered: u32,
    ) -> Result<HandshakeResponse, voom_worker_protocol::ProtocolError> {
        Ok(HandshakeResponse { agreed: offered })
    }

    async fn identity(
        &self,
        credentials: &WorkerCredentials,
    ) -> Result<voom_worker_protocol::WorkerIdentityResponse, voom_worker_protocol::ProtocolError>
    {
        Ok(voom_worker_protocol::WorkerIdentityResponse {
            worker_id: credentials.worker_id,
            worker_epoch: credentials.worker_epoch,
            protocol_version: voom_core::PROTOCOL_VERSION,
            proof: String::new(),
        })
    }

    async fn dispatch(
        &self,
        _credentials: &WorkerCredentials,
        idempotency_key: &str,
        request: OperationRequest,
    ) -> Result<DispatchStream, voom_worker_protocol::ProtocolError> {
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        let frames = self.dispatch_frames(idempotency_key).await;
        tokio::spawn(async move {
            let mut seq = 0_u64;
            for frame in frames {
                match frame {
                    ScanFrame::ReplaceRoot(root, other) => {
                        std::fs::rename(&root, root.with_extension("away")).unwrap();
                        if let Some(other) = other {
                            std::os::unix::fs::symlink(other, &root).unwrap();
                        }
                    }
                    ScanFrame::LockRoot(root, mode) => {
                        std::fs::set_permissions(&root, Permissions::from_mode(mode)).unwrap();
                    }
                    ScanFrame::Unread(path) => {
                        write_frame(
                            &mut writer,
                            &ProgressFrame::Result {
                                lease_id: request.lease_id,
                                seq,
                                emitted_at: time::OffsetDateTime::UNIX_EPOCH,
                                payload: json!({
                                    "discovered_count": 0,
                                    "skipped_count": 1,
                                    "unread": [path],
                                }),
                            },
                        )
                        .await;
                        return;
                    }
                    ScanFrame::Candidates(candidates) => {
                        let payload =
                            voom_worker_protocol::encode_candidate_progress(&candidates).unwrap();
                        write_frame(
                            &mut writer,
                            &ProgressFrame::Progress {
                                lease_id: request.lease_id,
                                seq,
                                emitted_at: time::OffsetDateTime::UNIX_EPOCH,
                                percent: None,
                                message: None,
                                payload: Some(payload),
                            },
                        )
                        .await;
                        seq += 1;
                    }
                    ScanFrame::InventoryResult(discovered, groups) => {
                        write_frame(&mut writer,&ProgressFrame::Result {
                            lease_id: request.lease_id,seq,
                            emitted_at: time::OffsetDateTime::UNIX_EPOCH,
                            payload:json!({"discovered_count":discovered,"skipped_count":0,"inventory_group_count":groups}),
                        }).await;
                        return;
                    }
                    ScanFrame::Result(discovered, skipped) => {
                        write_frame(
                            &mut writer,
                            &ProgressFrame::Result {
                                lease_id: request.lease_id,
                                seq,
                                emitted_at: time::OffsetDateTime::UNIX_EPOCH,
                                payload: json!({
                                    "discovered_count": discovered,
                                    "skipped_count": skipped,
                                }),
                            },
                        )
                        .await;
                        return;
                    }
                    ScanFrame::GoAway => return,
                    ScanFrame::Error(class, message) => {
                        write_frame(
                            &mut writer,
                            &ProgressFrame::Error {
                                lease_id: request.lease_id,
                                seq,
                                emitted_at: time::OffsetDateTime::UNIX_EPOCH,
                                class,
                                code: ErrorCode::Internal,
                                message: message.to_owned(),
                                payload: None,
                            },
                        )
                        .await;
                        return;
                    }
                }
            }
        });
        Ok(stream_for(&request, reader))
    }
}

/// How the fake single-file worker answers every request.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SingleFileBehavior {
    Agree,
    NotFound,
    Unreadable,
    /// Probe-only: observed facts disagree with the expected hash facts.
    ModifiedDrift,
    /// Probe-only: agreeing facts marked as a reused owner hash.
    Reused,
    /// The stream ends before any terminal frame, as when the worker dies.
    StreamEnd,
    /// Answers with bytes that are not a frame.
    Garbage,
    /// Accepts the request and never answers.
    Silent,
    /// Probe-only: refuses `dense.mkv` as oversized media and agrees on every other path.
    RefuseDense,
    /// Dense file: normalize actual content or mixed provider defects through production translation.
    RefuseNormalization {
        provider_defect: bool,
    },
}

async fn answers_without_a_frame(
    behavior: SingleFileBehavior,
    writer: &mut tokio::io::DuplexStream,
) -> bool {
    match behavior {
        SingleFileBehavior::StreamEnd => {}
        SingleFileBehavior::Silent => std::future::pending().await,
        SingleFileBehavior::Garbage => {
            tokio::io::AsyncWriteExt::write_all(writer, b"{}\n")
                .await
                .unwrap();
        }
        _ => return false,
    }
    true
}

#[derive(Debug)]
struct ScriptedSingleFileWorker {
    operation: OperationKind,
    behavior: SingleFileBehavior,
    dispatches: tokio::sync::Mutex<Vec<(String, OperationRequest)>>,
}

impl ScriptedSingleFileWorker {
    fn new(operation: OperationKind, behavior: SingleFileBehavior) -> Arc<Self> {
        Arc::new(Self {
            operation,
            behavior,
            dispatches: tokio::sync::Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl ClientHandle for ScriptedSingleFileWorker {
    async fn handshake(
        &self,
        offered: u32,
    ) -> Result<HandshakeResponse, voom_worker_protocol::ProtocolError> {
        Ok(HandshakeResponse { agreed: offered })
    }

    async fn identity(
        &self,
        credentials: &WorkerCredentials,
    ) -> Result<voom_worker_protocol::WorkerIdentityResponse, voom_worker_protocol::ProtocolError>
    {
        Ok(voom_worker_protocol::WorkerIdentityResponse {
            worker_id: credentials.worker_id,
            worker_epoch: credentials.worker_epoch,
            protocol_version: voom_core::PROTOCOL_VERSION,
            proof: String::new(),
        })
    }

    async fn dispatch(
        &self,
        _credentials: &WorkerCredentials,
        idempotency_key: &str,
        request: OperationRequest,
    ) -> Result<DispatchStream, voom_worker_protocol::ProtocolError> {
        self.dispatches
            .lock()
            .await
            .push((idempotency_key.to_owned(), request.clone()));
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        let (operation, behavior) = (self.operation, self.behavior);
        let key = idempotency_key.to_owned();
        let dense = request.payload["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("dense.mkv"));
        tokio::spawn(async move {
            if answers_without_a_frame(behavior, &mut writer).await {
                return;
            }
            let run = voom_worker_protocol::tool_run_frame(request.lease_id, 0, started_run(&key));
            write_frame(&mut writer, &run).await;
            let frame = match (operation, behavior) {
                (OperationKind::HashFile, SingleFileBehavior::Agree) => {
                    single_file_result(request.lease_id, json!(agreeing_hash_result()))
                }
                (
                    OperationKind::ProbeFile,
                    SingleFileBehavior::RefuseNormalization { provider_defect },
                ) if dense => {
                    let mut raw = json!({"format": {"duration": "NaN"}});
                    if provider_defect {
                        raw["streams"] = json!({});
                    }
                    let error =
                        voom_ffprobe_worker::normalize_ffprobe_json(raw, "test", T0).unwrap_err();
                    let error = voom_ffprobe_worker::FfprobeError::from(error);
                    single_file_error(
                        request.lease_id,
                        error.failure_class(),
                        error.error_code(),
                        error.to_string(),
                        Some(error.payload()),
                    )
                }
                (OperationKind::ProbeFile, SingleFileBehavior::RefuseDense) if dense => {
                    single_file_error(
                        request.lease_id,
                        FailureClass::MalformedMedia,
                        ErrorCode::MalformedMedia,
                        "scripted oversized snapshot",
                        None,
                    )
                }
                (
                    OperationKind::ProbeFile,
                    SingleFileBehavior::Agree
                    | SingleFileBehavior::RefuseDense
                    | SingleFileBehavior::RefuseNormalization { .. },
                ) => single_file_result(
                    request.lease_id,
                    json!(agreeing_probe_result(json!({"format": "publish-v1"}))),
                ),
                (OperationKind::ProbeFile, SingleFileBehavior::Reused) => {
                    let result = ProbeFileResult {
                        hash_source: Some(voom_core::HashSource::Reused),
                        ..agreeing_probe_result(json!({"format": "publish-v1"}))
                    };
                    single_file_result(request.lease_id, json!(result))
                }
                (OperationKind::ProbeFile, SingleFileBehavior::ModifiedDrift) => {
                    let mut drifted = observed_agreeing();
                    drifted.modified_at = Some("1971-01-01T00:00:00Z".to_owned());
                    let result = ProbeFileResult {
                        status: voom_worker_protocol::ProbeFileStatus::Probed,
                        provider: "test-ffprobe".to_owned(),
                        provider_version: "0".to_owned(),
                        pre_probe: drifted.clone(),
                        post_probe: drifted,
                        snapshot: json!({"format": "publish-v1"}),
                        hash_source: None,
                    };
                    single_file_result(request.lease_id, json!(result))
                }
                (_, SingleFileBehavior::NotFound) => single_file_error(
                    request.lease_id,
                    FailureClass::ArtifactUnavailable,
                    ErrorCode::NotFound,
                    "scripted absence",
                    None,
                ),
                (_, _) => single_file_error(
                    request.lease_id,
                    FailureClass::ArtifactUnavailable,
                    ErrorCode::Internal,
                    "scripted unreadable",
                    None,
                ),
            };
            write_frame(&mut writer, &frame).await;
        });
        Ok(stream_for(&request, reader))
    }
}

fn started_run(key: &str) -> voom_worker_protocol::ToolRunReport {
    voom_worker_protocol::ToolRunReport::Started(voom_worker_protocol::ToolRunStart {
        run_id: blake3::hash(key.as_bytes()).to_hex().to_string(),
        purpose: voom_worker_protocol::ToolRunPurpose::Probe,
        tool: voom_worker_protocol::MediaTool::Ffprobe,
        tool_version: None,
        program: "ffprobe".to_owned(),
        args: Vec::new(),
        cuda_visible_devices: None,
        started_at: time::OffsetDateTime::UNIX_EPOCH,
    })
}

/// Every single-file answer follows one tool run, so its sequence is 1.
fn single_file_result(lease_id: LeaseId, payload: JsonValue) -> ProgressFrame {
    ProgressFrame::Result {
        lease_id,
        seq: 1,
        emitted_at: time::OffsetDateTime::UNIX_EPOCH,
        payload,
    }
}

fn single_file_error(
    lease_id: LeaseId,
    class: FailureClass,
    code: ErrorCode,
    message: impl Into<String>,
    payload: Option<JsonValue>,
) -> ProgressFrame {
    ProgressFrame::Error {
        lease_id,
        seq: 1,
        emitted_at: time::OffsetDateTime::UNIX_EPOCH,
        class,
        code,
        message: message.into(),
        payload,
    }
}

fn credentials() -> WorkerCredentials {
    WorkerCredentials {
        worker_id: WorkerId(1),
        worker_epoch: 1,
        secret: SecretString::from("secret".to_owned()),
    }
}

fn registry_with(
    scan: Arc<dyn ClientHandle>,
    hash: Arc<dyn ClientHandle>,
    probe: Arc<dyn ClientHandle>,
) -> ChildEndpointRegistry {
    use crate::config::WorkerConfig;
    let named = |name: &str, operation: OperationKind| WorkerConfig {
        name: name.to_owned(),
        program: "/bin/true".into(),
        args: Vec::new(),
        operations: vec![operation],
        artifact_access: vec![voom_core::ArtifactAccessMode::SharedMount],
        dependencies: crate::config::WorkerDependencyPaths::default(),
        accelerator: None,
        max_parallel: 1,
    };
    let registry = ChildEndpointRegistry::new(&[
        named("scan", OperationKind::ScanLibrary),
        named("hash", OperationKind::HashFile),
        named("probe", OperationKind::ProbeFile),
    ]);
    let credentials = credentials();
    registry.publish(
        "scan",
        ChildEndpoint {
            client: scan,
            credentials: credentials.clone(),
            operations: vec![OperationKind::ScanLibrary],
        },
    );
    registry.publish(
        "hash",
        ChildEndpoint {
            client: hash,
            credentials: credentials.clone(),
            operations: vec![OperationKind::HashFile],
        },
    );
    registry.publish(
        "probe",
        ChildEndpoint {
            client: probe,
            credentials,
            operations: vec![OperationKind::ProbeFile],
        },
    );
    registry
}

// -------------------------------------------------------------- the tests --

#[tokio::test]
async fn scan_access_mismatches_fail_before_start_or_dispatch() {
    for defect in [
        "owner",
        "owner_absent",
        "node",
        "plan_id",
        "unbound",
        "file",
        "missing_path",
        "write_plan",
        "missing",
        "root",
        "zero_root",
        "rights",
        "declaration",
        "locator",
    ] {
        let mut fixture = pump_fixture().await;
        assert!(fixture.root_directory.path().is_dir());
        let other_directory = tempfile::tempdir().unwrap();
        let mut context = fixture.context();
        match defect {
            "owner" => fixture.dispatch.artifact_access_plan.owner_node_id = Some(999),
            "owner_absent" => fixture.dispatch.artifact_access_plan.owner_node_id = None,
            "node" => fixture.dispatch.dispatch_payload["node_id"] = json!("999"),
            "plan_id" => fixture.dispatch.artifact_access_plan.id = 0,
            "unbound" => context.storage_roots.clear(),
            "file" | "missing_path" => {
                let file = other_directory.path().join("source");
                if defect == "file" {
                    std::fs::write(&file, b"fixture").unwrap();
                }
                context
                    .storage_roots
                    .insert(fixture.root_id.0, file.clone());
                fixture.dispatch.dispatch_payload["rendered_payload"]["provider_locator"] =
                    json!(file);
            }
            "write_plan" => {
                fixture
                    .dispatch
                    .artifact_access_plan
                    .access_evidence
                    .as_mut()
                    .unwrap()
                    .declaration = serde_json::from_value(json!([{
                    "target": {"kind": "storage_root", "storage_root_id": fixture.root_id},
                    "rights": ["write"],
                }]))
                .unwrap();
                fixture.dispatch.dispatch_payload["declared_artifact_access"] =
                    serde_json::to_value(
                        &fixture
                            .dispatch
                            .artifact_access_plan
                            .access_evidence
                            .as_ref()
                            .unwrap()
                            .declaration,
                    )
                    .unwrap();
            }
            "missing" => fixture.dispatch.artifact_access_plan.access_evidence = None,
            "root" => {
                fixture.dispatch.dispatch_payload["rendered_payload"]["source_storage_root_id"] =
                    json!(999);
            }
            "zero_root" => {
                fixture.dispatch.dispatch_payload["rendered_payload"]["source_storage_root_id"] =
                    json!(0);
            }
            "rights" => {
                fixture.dispatch.dispatch_payload["declared_artifact_access"][0]["rights"] =
                    json!(["write"]);
            }
            "declaration" => {
                fixture.dispatch.dispatch_payload["declared_artifact_access"] = json!([]);
            }
            "locator" => {
                fixture.dispatch.dispatch_payload["rendered_payload"]["provider_locator"] =
                    json!(other_directory.path());
            }
            _ => unreachable!(),
        }
        let (outcome, dispatch_count) = fixture.empty_scan(&context).await;
        assert!(
            matches!(outcome, LeaseOutcome::Failure(_, _, _)),
            "{defect}"
        );
        assert_eq!(session_status(&fixture).await, "requested", "{defect}");
        assert_eq!(dispatch_count, 0, "{defect}");
    }
}

#[tokio::test]
async fn rooted_scan_settles_acquired_lease_with_exact_evidence() {
    use crate::client::{AcquireOutcome, CompleteRequest, RetryRequest};

    let mut fixture = pump_fixture().await;
    let acquire = acquire_scan(&mut fixture).await;
    let lease_id = fixture.dispatch.lease_id;
    let mut context = fixture.context();
    context.lease_id = lease_id;
    let (LeaseOutcome::Complete(summary), dispatch_count) = fixture.empty_scan(&context).await
    else {
        unreachable!("valid rooted scan must publish");
    };
    assert_eq!(dispatch_count, 1);
    assert_eq!(
        summary["artifact_access"],
        json!({
            "validated": true,
            "owner_node_id": fixture.dispatch.artifact_access_plan.owner_node_id,
            "access_evidence": fixture.dispatch.artifact_access_plan.access_evidence,
        })
    );
    let complete = |key: &str, result| {
        RetryRequest::new(
            key.to_owned(),
            &CompleteRequest {
                node_id: fixture.node_id,
                worker_id: fixture.dispatch.worker_id,
                incarnation_id: fixture.incarnation_id,
                result,
            },
        )
        .unwrap()
    };
    let mut changed = summary.clone();
    changed["artifact_access"]["access_evidence"]["root_epochs"][0]["root_epoch"] = json!(999);
    let error = fixture
        .client
        .complete(lease_id, &complete("rooted-scan-mismatch", changed))
        .await
        .unwrap_err();
    assert!(matches!(error, voom_core::VoomError::Conflict(_)));
    let request = complete("rooted-scan-complete", summary);
    let first = fixture.client.complete(lease_id, &request).await.unwrap();
    assert_eq!(
        fixture.client.complete(lease_id, &request).await.unwrap(),
        first
    );
    assert_eq!(
        fixture.client.acquire(&acquire).await.unwrap(),
        AcquireOutcome::Leased(fixture.dispatch.clone())
    );
    let states: (String, String, String) = sqlx::query_as(
        "SELECT t.state, l.state, p.status FROM tickets t JOIN leases l ON l.ticket_id=t.id \
         JOIN artifact_access_plans p ON p.lease_id=l.id WHERE l.id = ?",
    )
    .bind(i64::try_from(lease_id.0).unwrap())
    .fetch_one(&fixture.db)
    .await
    .unwrap();
    assert_eq!(
        states,
        (
            "succeeded".to_owned(),
            "released".to_owned(),
            "consumed".to_owned()
        )
    );
    let terminal_issues: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM issues WHERE kind='terminal_failure'")
            .fetch_one(&fixture.db)
            .await
            .unwrap();
    assert_eq!(terminal_issues, 0);
    assert_eq!(session_status(&fixture).await, "succeeded");
}

#[tokio::test]
async fn candidate_dispatch_keys_isolate_scan_executions_and_preserve_retries() {
    let incarnation = "0123456789abcdef0123456789abcdef".parse().unwrap();
    let hash = ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree);
    let probe = ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree);
    let registry = registry_with(
        ScriptedScanWorker::new(Vec::new()),
        hash.clone(),
        probe.clone(),
    );
    for (root, lease) in [
        ("/media/a", 77),
        ("/media/a", 78),
        ("/media/b", 79),
        ("/media/a", 77),
    ] {
        let mut context = pump_context(NodeId(9_000_001), incarnation);
        context.lease_id = LeaseId(lease);
        let contribution = super::process_candidate(
            registry.clone(),
            root.into(),
            sidecar_candidate("source.mkv", "source.srt"),
            context,
            false,
        )
        .await
        .unwrap_or_else(|failure| unreachable!("candidate failed: {}", failure.reason));
        assert!(contribution.observation.unwrap().evidence.is_some());
    }
    let hashes = hash.dispatches.lock().await;
    let probes = probe.dispatches.lock().await;
    for (dispatches, width) in [(&hashes[..], 2), (&probes[..], 1)] {
        assert_eq!(dispatches.len(), 4 * width);
        let mut bodies = std::collections::BTreeMap::new();
        for (key, request) in dispatches {
            let body = serde_json::to_vec(request).unwrap();
            if let Some(previous) = bodies.insert(key, body.clone()) {
                assert_eq!(
                    previous, body,
                    "reused child key must not refer to another scan"
                );
            }
        }
        assert_eq!(
            bodies.len(),
            3 * width,
            "fresh scan executions require fresh child keys"
        );
        for offset in 0..width {
            assert_eq!(dispatches[offset], dispatches[3 * width + offset]);
        }
    }
}

#[tokio::test]
async fn candidate_dispatch_keys_encode_unicode_and_separate_locator_components() {
    let incarnation = "0123456789abcdef0123456789abcdef".parse().unwrap();
    let context = pump_context(NodeId(9_000_001), incarnation);
    let hash = ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree);
    let probe = ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree);
    let registry = registry_with(
        ScriptedScanWorker::new(Vec::new()),
        hash.clone(),
        probe.clone(),
    );
    let long_locator = format!("{}.mkv", "路".repeat(200));
    for (primary, sidecar) in [
        ("é.mkv", "字幕.srt"),
        ("a-b", "c.srt"),
        ("a", "b-c.srt"),
        (long_locator.as_str(), "space and | delimiter.srt"),
        ("é.mkv", "字幕.srt"),
    ] {
        let contribution = super::process_candidate(
            registry.clone(),
            "/media".into(),
            sidecar_candidate(primary, sidecar),
            context.clone(),
            false,
        )
        .await
        .unwrap_or_else(|failure| unreachable!("candidate failed: {}", failure.reason));
        assert!(contribution.observation.unwrap().evidence.is_some());
    }
    let hashes = hash.dispatches.lock().await;
    let probes = probe.dispatches.lock().await;
    assert_eq!(hashes[0].1.payload["provider_relative_locator"], "é.mkv");
    assert_eq!(hashes[1].1.payload["provider_relative_locator"], "字幕.srt");
    assert_eq!(probes[0].1.payload["path"], "/media/é.mkv");
    let mut bodies = std::collections::BTreeMap::new();
    for (key, request) in hashes.iter().chain(probes.iter()) {
        assert!(key.is_ascii(), "valid locators must yield HTTP-text keys");
        assert!(key.len() <= 192, "locator length must not grow the key");
        let body = serde_json::to_vec(request).unwrap();
        if let Some(previous) = bodies.insert(key, body.clone()) {
            assert_eq!(previous, body, "distinct locator tuples must not alias");
        }
    }
    assert_eq!(
        bodies.len(),
        12,
        "four distinct candidates, three operations"
    );
    assert_eq!(&hashes[..2], &hashes[8..]);
    assert_eq!(probes[0], probes[4]);
}

#[tokio::test]
async fn inventory_runs_without_hash_or_probe_endpoints() {
    let fixture = scoped_pump_fixture(true).await;
    let context = fixture.context();
    let scan = ScriptedScanWorker::new(vec![
        ScanFrame::Candidates(vec![candidate("a.mkv"), candidate("b.mkv")]),
        ScanFrame::Candidates(vec![sidecar_candidate("a.mkv", "b/a.srt")]),
        ScanFrame::InventoryResult(2, 1),
    ]);
    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan,
        &credentials(),
        &ChildEndpointRegistry::default(),
        &fixture.client,
        &context,
    )
    .await;
    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("inventory must not require content workers")
    };
    assert_eq!(summary["observed_count"], 2);
    assert_eq!(
        session_counters(&fixture).await,
        (2, 2),
        "first sighting must flush immediately"
    );
    let counts: Vec<i64> = sqlx::query_scalar(
        "SELECT json_array_length(sidecars_json) FROM inventory_groups ORDER BY primary_locator",
    )
    .fetch_all(&fixture.db)
    .await
    .unwrap();
    assert_eq!(counts, [1, 0]);
    assert!(only_evidence(&fixture).await.is_none());
}

#[tokio::test]
async fn ordered_batches_reach_the_control_plane_and_complete() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let registry = registry_with(
        ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(vec![candidate("a.mkv"), candidate("b.mkv")]),
            ScanFrame::Candidates(vec![candidate("c.mkv")]),
            ScanFrame::Result(3, 0),
        ]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("scripted workers drive this fixture to completion")
    };
    assert_eq!(summary["observed_count"], 3);
    assert_eq!(summary["failed_content_count"], 0);
    assert_eq!(summary["skipped_count"], 0);
    assert_eq!(session_status(&fixture).await, "succeeded");
    let (batches, observations) = session_counters(&fixture).await;
    assert_eq!((batches, observations), (1, 3));
}

#[tokio::test]
async fn empty_enumeration_completes_with_null_last_sequence() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let (outcome, dispatch_count) = fixture.empty_scan(&context).await;
    assert_eq!(dispatch_count, 1);

    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("scripted workers drive this fixture to completion")
    };
    assert_eq!(summary["observed_count"], 0);
    assert_eq!(session_counters(&fixture).await, (0, 0));
    assert_eq!(session_status(&fixture).await, "succeeded");
}

#[tokio::test]
async fn partial_worker_results_cannot_complete_an_inventory() {
    let fixture = scoped_pump_fixture(true).await;
    let context = fixture.context();
    let outcome = fixture
        .scan(&context, vec![ScanFrame::Unread("locked")])
        .await
        .0;
    let LeaseOutcome::Failure(class, reason, _) = outcome else {
        unreachable!("partial coverage must not authorize inventory reconciliation")
    };
    assert_eq!(class, FailureClass::MalformedWorkerResult);
    assert!(reason.contains("unread paths"), "{reason}");
}

#[tokio::test]
async fn what_the_scan_could_not_read_stays_known() {
    for unread in ["locked", "locked/a.mkv"] {
        let fixture = pump_fixture().await;
        seed_two_known_files(&fixture).await;

        let context = fixture.context();
        let frames = vec![ScanFrame::Unread(unread)];
        let outcome = fixture.scan(&context, frames).await.0;

        assert!(matches!(outcome, LeaseOutcome::Complete(_)));
        assert_eq!(session_status(&fixture).await, "succeeded");
        assert_eq!(known_files(&fixture).await, ["locked/a.mkv"], "{unread}");
    }
}

#[tokio::test]
async fn storage_that_goes_away_during_the_scan_fails_it() {
    for other in [None, Some("/dev")] {
        let fixture = pump_fixture().await;
        seed_two_known_files(&fixture).await;
        let context = fixture.context();
        let root = fixture.root_directory.path().to_owned();
        let frames = vec![
            ScanFrame::ReplaceRoot(root.clone(), other),
            ScanFrame::Result(0, 0),
        ];

        let outcome = fixture.scan(&context, frames).await.0;
        if other.is_some() {
            std::fs::remove_file(&root).unwrap();
        }
        std::fs::rename(root.with_extension("away"), &root).unwrap();

        let LeaseOutcome::Failure(class, reason, _) = outcome else {
            unreachable!("the scan must not succeed")
        };
        assert_eq!(class, FailureClass::ExternalSystemUnavailable);
        assert!(reason.contains("went away during the scan"), "{reason}");
        assert_eq!(known_files(&fixture).await, ["locked/a.mkv", "open/b.mkv"]);
    }
}

#[tokio::test]
async fn a_storage_root_that_cannot_be_read_at_the_end_fails_the_scan() {
    let fixture = pump_fixture().await;
    seed_two_known_files(&fixture).await;
    let context = fixture.context();
    let root = fixture.root_directory.path();
    let frames = vec![
        ScanFrame::LockRoot(root.to_owned(), 0o000),
        ScanFrame::Result(0, 0),
    ];

    let outcome = fixture.scan(&context, frames).await.0;
    let is_locked = std::fs::read_dir(root).is_err();
    std::fs::set_permissions(root, Permissions::from_mode(0o700)).unwrap();

    // The system's administrator can read it anyway.
    if is_locked {
        assert!(matches!(outcome, LeaseOutcome::Failure(..)));
        assert_eq!(known_files(&fixture).await, ["locked/a.mkv", "open/b.mkv"]);
    }
}

/// Two files that are known before the scan starts, in the root of the fixture.
async fn seed_two_known_files(fixture: &PumpFixture) {
    voom_store::test_support::seed_synthetic_rooted_locations(&fixture.db, 501, 2)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE file_locations SET storage_root_id = ?, \
         provider_relative_locator = iif(id = 501, 'locked/a.mkv', 'open/b.mkv')",
    )
    .bind(i64::try_from(fixture.root_id.0).unwrap())
    .execute(&fixture.db)
    .await
    .unwrap();
}

async fn known_files(fixture: &PumpFixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT provider_relative_locator FROM file_locations WHERE retired_at IS NULL ORDER BY id",
    )
    .fetch_all(&fixture.db)
    .await
    .unwrap()
}

#[tokio::test]
async fn drift_candidate_yields_evidence_less_observation() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let registry = registry_with(
        ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(vec![candidate("drifting.mkv")]),
            ScanFrame::Result(1, 0),
        ]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::ModifiedDrift),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("scripted workers drive this fixture to completion")
    };
    assert_eq!(summary["observed_count"], 1);
    assert_eq!(summary["failed_content_count"], 1);
    assert!(
        only_evidence(&fixture).await.is_none(),
        "drift must publish no identity"
    );
}

/// #816: a probe refused as oversized media degrades only its own file; the
/// session still completes and every other file publishes its evidence.
#[tokio::test]
async fn oversized_probe_refusal_degrades_only_that_file() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let registry = registry_with(
        ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(vec![candidate("plain.mkv"), candidate("dense.mkv")]),
            ScanFrame::Result(2, 0),
        ]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::RefuseDense),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("one refused probe must not fail the session")
    };
    assert_eq!(summary["observed_count"], 2);
    assert_eq!(summary["failed_content_count"], 1);
    assert_eq!(session_status(&fixture).await, "succeeded");
    let evidence: Vec<(String, bool)> = sqlx::query_as(
        "SELECT provider_relative_locator, evidence_json IS NOT NULL FROM scan_observations \
         WHERE scan_session_id = ? ORDER BY provider_relative_locator",
    )
    .bind(i64::try_from(SESSION).unwrap())
    .fetch_all(&fixture.db)
    .await
    .unwrap();
    assert_eq!(
        evidence,
        vec![
            ("dense.mkv".to_owned(), false),
            ("plain.mkv".to_owned(), true)
        ]
    );
}

#[tokio::test]
async fn normalization_content_refusal_is_per_file_but_provider_defects_are_fatal() {
    for provider_defect in [false, true] {
        let fixture = pump_fixture().await;
        let context = fixture.context();
        let registry = registry_with(
            ScriptedScanWorker::new(vec![
                ScanFrame::Candidates(vec![candidate("plain.mkv"), candidate("dense.mkv")]),
                ScanFrame::Result(2, 0),
            ]),
            ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
            ScriptedSingleFileWorker::new(
                OperationKind::ProbeFile,
                SingleFileBehavior::RefuseNormalization { provider_defect },
            ),
        );
        let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();
        let outcome = pump_scan_session(
            &fixture.dispatch,
            scan_worker.client.clone(),
            &scan_worker.credentials,
            &registry,
            &fixture.client,
            &context,
        )
        .await;
        if provider_defect {
            assert!(matches!(
                outcome,
                LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, _, _)
            ));
            for _ in 0..100 {
                if session_status(&fixture).await == "failed" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(session_status(&fixture).await, "failed");
            continue;
        }
        let LeaseOutcome::Complete(summary) = outcome else {
            unreachable!("one rejected content value must not fail a scan");
        };
        assert_eq!(summary["observed_count"], 2);
        assert_eq!(summary["failed_content_count"], 1);
        assert_eq!(session_status(&fixture).await, "succeeded");
        let evidence: Vec<(String, bool)> = sqlx::query_as(
            "SELECT provider_relative_locator, evidence_json IS NOT NULL FROM scan_observations \
             WHERE scan_session_id = ? ORDER BY provider_relative_locator",
        )
        .bind(i64::try_from(SESSION).unwrap())
        .fetch_all(&fixture.db)
        .await
        .unwrap();
        assert_eq!(
            evidence,
            vec![
                ("dense.mkv".to_owned(), false),
                ("plain.mkv".to_owned(), true)
            ]
        );
    }
}

#[tokio::test]
async fn vanished_candidate_records_no_observation() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let registry = registry_with(
        ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(vec![candidate("gone.mkv")]),
            ScanFrame::Result(1, 0),
        ]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::NotFound),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("scripted workers drive this fixture to completion")
    };
    assert_eq!(summary["observed_count"], 0);
    assert_eq!(observation_count(&fixture).await, 0);
}

#[tokio::test]
async fn unreadable_candidate_records_existence_without_evidence() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let registry = registry_with(
        ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(vec![candidate("locked.mkv")]),
            ScanFrame::Result(1, 0),
        ]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Unreadable),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("scripted workers drive this fixture to completion")
    };
    assert_eq!(summary["observed_count"], 1);
    assert_eq!(summary["failed_content_count"], 1);
    assert!(only_evidence(&fixture).await.is_none());
}

#[tokio::test]
async fn sidecar_digests_ride_the_primary_evidence() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let registry = registry_with(
        ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(vec![sidecar_candidate("movie.mkv", "movie.srt")]),
            ScanFrame::Result(1, 0),
        ]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Complete(_) = outcome else {
        unreachable!("scripted workers drive this fixture to completion");
    };
    let evidence: JsonValue =
        serde_json::from_str(&only_evidence(&fixture).await.unwrap()).unwrap();
    assert_eq!(
        evidence["sidecars"][0]["provider_relative_locator"],
        "movie.srt"
    );
    assert_eq!(evidence["sidecars"][0]["role"], "external_subtitle");
}

#[tokio::test]
async fn oversized_enumeration_splits_into_ordered_batches() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let mut frames = Vec::new();
    for index in 0..8 {
        frames.push(ScanFrame::Candidates(
            (0..150)
                .map(|offset| candidate(&format!("movie-{index}-{offset}.mkv")))
                .collect(),
        ));
    }
    frames.push(ScanFrame::Result(1200, 0));
    let registry = registry_with(
        ScriptedScanWorker::new(frames),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("scripted workers drive this fixture to completion")
    };
    assert_eq!(summary["observed_count"], 1200);
    let (batches, observations) = session_counters(&fixture).await;
    assert_eq!(
        batches, 2,
        "1000-observation cap splits 1200 into two batches"
    );
    assert_eq!(observations, 1200);
}

#[tokio::test]
async fn evidence_dense_root_flushes_on_the_byte_budget() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    // One agreeing probe whose snapshot alone exceeds the 512 KiB batch
    // budget: the flush must fire before the API's request-body cap can.
    let registry = registry_with(
        ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(
                (0..12)
                    .map(|offset| candidate(&format!("big-{offset}.mkv")))
                    .collect(),
            ),
            ScanFrame::Result(12, 0),
        ]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        Arc::new(DenseProbeWorker),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Complete(_) = outcome else {
        unreachable!("scripted workers drive this fixture to completion");
    };
    // ~60 KiB evidence per observation reaches the 512 KiB budget partway
    // through the twelve candidates, so the run flushes mid-enumeration and
    // again at the end.
    let (batches, observations) = session_counters(&fixture).await;
    assert_eq!(observations, 12);
    assert!(batches >= 2, "byte budget must force an early flush");
}

/// Probe worker whose snapshot is ~600 KiB, forcing the byte-budget flush.
#[derive(Debug)]
struct DenseProbeWorker;

#[async_trait::async_trait]
impl ClientHandle for DenseProbeWorker {
    async fn handshake(
        &self,
        offered: u32,
    ) -> Result<HandshakeResponse, voom_worker_protocol::ProtocolError> {
        Ok(HandshakeResponse { agreed: offered })
    }

    async fn identity(
        &self,
        credentials: &WorkerCredentials,
    ) -> Result<voom_worker_protocol::WorkerIdentityResponse, voom_worker_protocol::ProtocolError>
    {
        Ok(voom_worker_protocol::WorkerIdentityResponse {
            worker_id: credentials.worker_id,
            worker_epoch: credentials.worker_epoch,
            protocol_version: voom_core::PROTOCOL_VERSION,
            proof: String::new(),
        })
    }

    async fn dispatch(
        &self,
        _credentials: &WorkerCredentials,
        _idempotency_key: &str,
        request: OperationRequest,
    ) -> Result<DispatchStream, voom_worker_protocol::ProtocolError> {
        let (mut writer, reader) = tokio::io::duplex(1024 * 1024);
        let lease_id = request.lease_id;
        tokio::spawn(async move {
            let mut snapshot = agreeing_probe_result(json!({}));
            snapshot.snapshot = json!({"blob": "x".repeat(60 * 1024)});
            write_frame(
                &mut writer,
                &ProgressFrame::Result {
                    lease_id,
                    seq: 0,
                    emitted_at: time::OffsetDateTime::UNIX_EPOCH,
                    payload: json!(snapshot),
                },
            )
            .await;
        });
        Ok(stream_for(&request, reader))
    }
}

#[tokio::test]
async fn fatal_scan_worker_crash_fails_session_and_lease() {
    assert_scan_crash(
        ScanFrame::Error(FailureClass::WorkerCrash, "scripted crash"),
        "scan worker failed",
    )
    .await;
}

#[tokio::test]
async fn a_scan_worker_that_goes_away_fails_session_and_lease_as_a_crash() {
    assert_scan_crash(ScanFrame::GoAway, "ended its stream before").await;
}

async fn assert_scan_crash(frame: ScanFrame, text: &str) {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let registry = registry_with(
        ScriptedScanWorker::new(vec![frame]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;

    let LeaseOutcome::Failure(class, reason, evidence) = outcome else {
        unreachable!("the scripted crash fails this session");
    };
    assert_eq!(evidence, json!({}));
    assert_eq!(class, FailureClass::WorkerCrash);
    assert!(reason.contains(text));
    // The best-effort fail call is fire-and-forget; poll briefly for it.
    for _ in 0..100 {
        if session_status(&fixture).await == "failed" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    unreachable!(
        "session never reached failed; got {}",
        session_status(&fixture).await
    );
}

#[tokio::test]
async fn re_delivered_ticket_after_restart_fails_closed() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let registry = registry_with(
        ScriptedScanWorker::new(vec![ScanFrame::Result(0, 0)]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();

    // A restart mints a new incarnation; the replayed ticket arrives under it
    // and can no longer start the consumed session, so it must fail closed
    // instead of resuming mid-tree.
    let restarted_incarnation: NodeIncarnationId =
        "fedcba9876543210fedcba9876543210".parse().unwrap();
    let first = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &context,
    )
    .await;
    assert!(matches!(first, LeaseOutcome::Complete(_)));

    let second = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &ScanPumpContext {
            incarnation_id: restarted_incarnation,
            ..fixture.context()
        },
    )
    .await;
    let LeaseOutcome::Failure(_, reason, _) = second else {
        unreachable!("the consumed session cannot start again");
    };
    assert!(
        reason.contains("re-request the scan"),
        "restart rule must name the remedy: {reason}"
    );
}

#[tokio::test]
async fn batch_idempotency_keys_are_deterministic_per_sequence() {
    // The frozen-request replay contract lives in `client_test`; here we pin
    // the key format the durable batch route dedupes on.
    let node_id = NodeId(9_000_001);
    let incarnation: NodeIncarnationId = "0123456789abcdef0123456789abcdef".parse().unwrap();
    let context = pump_context(node_id, incarnation);
    let key =
        super::scan_idempotency_key_for_test(&context, voom_core::ScanSessionId(SESSION), "3");
    assert_eq!(key, format!("{incarnation}-scan-{SESSION}-3"));
}

/// Run one candidate through the pump with the given probe behaviour and
/// reuse setting; returns the outcome and the probe requests it sent.
async fn pump_one_candidate(
    fixture: &PumpFixture,
    hash: SingleFileBehavior,
    probe: SingleFileBehavior,
    probe_hash_reuse: bool,
) -> (LeaseOutcome, Vec<OperationRequest>) {
    let probe_worker = ScriptedSingleFileWorker::new(OperationKind::ProbeFile, probe);
    let registry = registry_with(
        ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(vec![candidate("film.mkv")]),
            ScanFrame::Result(1, 0),
        ]),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, hash),
        probe_worker.clone(),
    );
    let scan_worker = registry.resolve(OperationKind::ScanLibrary).unwrap();
    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan_worker.client.clone(),
        &scan_worker.credentials,
        &registry,
        &fixture.client,
        &ScanPumpContext {
            probe_hash_reuse,
            ..fixture.context()
        },
    )
    .await;
    let requests = probe_worker
        .dispatches
        .lock()
        .await
        .iter()
        .map(|(_, request)| request.clone())
        .collect();
    (outcome, requests)
}

// G7: with the setting off no guard is sent and no reused row is written.
#[tokio::test]
async fn setting_off_sends_no_guard_and_writes_no_reused_row() {
    let fixture = pump_fixture().await;

    let (outcome, probes) = pump_one_candidate(
        &fixture,
        SingleFileBehavior::Agree,
        SingleFileBehavior::Agree,
        false,
    )
    .await;

    assert!(matches!(outcome, LeaseOutcome::Complete(_)));
    assert_eq!(probes.len(), 1);
    assert!(
        probes[0].payload.get("guard").is_none(),
        "{}",
        probes[0].payload
    );
    let evidence = only_evidence(&fixture).await.unwrap();
    assert!(!evidence.contains("hash_source"), "{evidence}");
}

// Contracts 3 and 7: the guard carries the hash leg's ctime and file key, and
// an accepted reused hash is recorded in the durable evidence.
#[tokio::test]
async fn guarded_reuse_persists_hash_source() {
    let fixture = pump_fixture().await;

    let (outcome, probes) = pump_one_candidate(
        &fixture,
        SingleFileBehavior::Agree,
        SingleFileBehavior::Reused,
        true,
    )
    .await;

    assert!(matches!(outcome, LeaseOutcome::Complete(_)));
    let hash = agreeing_hash_result();
    assert_eq!(
        probes[0].payload["guard"],
        json!({"changed_at_ns": CTIME_NS, "file_key": hash.file_key})
    );
    let evidence: JsonValue =
        serde_json::from_str(&only_evidence(&fixture).await.unwrap()).unwrap();
    assert_eq!(evidence["hash_source"], "reused");
    assert_eq!(evidence["content_hash"], HASH);
}

// Contract 6 / G7: a reused hash answering a request that carried no guard
// is not agreement; the file is recorded without identity.
#[tokio::test]
async fn reused_result_without_guard_is_refused() {
    let fixture = pump_fixture().await;

    let (outcome, probes) = pump_one_candidate(
        &fixture,
        SingleFileBehavior::Agree,
        SingleFileBehavior::Reused,
        false,
    )
    .await;

    assert!(probes[0].payload.get("guard").is_none());
    let LeaseOutcome::Complete(summary) = outcome else {
        unreachable!("an unusable identity still completes the session")
    };
    assert_eq!(summary["failed_content_count"], 1);
    assert!(only_evidence(&fixture).await.is_none());
}

#[tokio::test]
async fn a_single_file_failure_keeps_its_class() {
    for (behavior, expected) in [
        (
            SingleFileBehavior::Garbage,
            FailureClass::MalformedWorkerResult,
        ),
        (SingleFileBehavior::Silent, FailureClass::WorkerTimeout),
    ] {
        for (hash, probe) in [
            (behavior, SingleFileBehavior::Agree),
            (SingleFileBehavior::Agree, behavior),
        ] {
            let fixture = pump_fixture().await;
            let (outcome, _) = pump_one_candidate(&fixture, hash, probe, false).await;
            let LeaseOutcome::Failure(class, reason, _) = outcome else {
                unreachable!("{behavior:?} fails the session");
            };
            assert_eq!(class, expected, "{reason}");
        }
    }
}

/// A worker killed mid-dispatch fails the lease and publishes nothing.
async fn assert_crash_publishes_nothing(hash: SingleFileBehavior, probe: SingleFileBehavior) {
    let fixture = pump_fixture().await;

    let (outcome, _) = pump_one_candidate(&fixture, hash, probe, true).await;

    let LeaseOutcome::Failure(class, _, _) = outcome else {
        unreachable!("a stream without a terminal frame fails the session");
    };
    assert_eq!(class, FailureClass::WorkerCrash);
    assert_eq!(observation_count(&fixture).await, 0);
}

// G7 (O14): killed mid-probe under the guard.
#[tokio::test]
async fn guarded_probe_crash_publishes_nothing() {
    assert_crash_publishes_nothing(SingleFileBehavior::Agree, SingleFileBehavior::StreamEnd).await;
}

// G7 (O14): killed mid-hash.
#[tokio::test]
async fn hash_crash_publishes_nothing() {
    assert_crash_publishes_nothing(SingleFileBehavior::StreamEnd, SingleFileBehavior::Agree).await;
}

#[tokio::test]
async fn scan_runs_are_stored_with_the_file_version_their_batch_published() {
    let fixture = pump_fixture().await;
    sqlx::query(
        "INSERT INTO leases (id, ticket_id, worker_id, state, acquired_at, expires_at, \
         last_heartbeat_at, ttl_seconds) SELECT 77, id, 1, 'held', '1970-01-01T00:00:00Z', \
         '1970-01-01T00:01:00Z', '1970-01-01T00:00:00Z', 60 FROM tickets",
    )
    .execute(&fixture.db)
    .await
    .unwrap();

    let agree = SingleFileBehavior::Agree;
    let (outcome, _) = pump_one_candidate(&fixture, agree, agree, false).await;

    assert!(matches!(outcome, LeaseOutcome::Complete(_)));
    let runs: Vec<(Option<i64>, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT scan_session_id, relative_path, file_version_id FROM tool_runs ORDER BY id",
    )
    .fetch_all(&fixture.db)
    .await
    .unwrap();
    let version: i64 = sqlx::query_scalar("SELECT id FROM file_versions")
        .fetch_one(&fixture.db)
        .await
        .unwrap();
    let session = i64::try_from(SESSION).unwrap();
    let expected = (Some(session), Some("film.mkv".to_owned()), Some(version));
    assert_eq!(runs, [expected.clone(), expected]);
}

#[tokio::test]
async fn inventory_cannot_invent_empty_groups_when_the_worker_omits_its_tally() {
    let fixture = scoped_pump_fixture(true).await;
    let outcome = fixture
        .scan(
            &fixture.context(),
            vec![
                ScanFrame::Candidates(vec![candidate("movie.mkv")]),
                ScanFrame::Result(1, 0),
            ],
        )
        .await
        .0;
    let LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, reason, _) = outcome else {
        unreachable!()
    };
    assert!(reason.contains("inventory count differs"), "{reason}");
}

#[tokio::test]
async fn inventory_rejects_singleton_role_before_streaming_a_sighting() {
    let fixture = scoped_pump_fixture(true).await;
    let mut malformed = candidate("a.mkv");
    malformed.primary.kind = Some("poster".to_owned());
    let outcome = fixture
        .scan(
            &fixture.context(),
            vec![
                ScanFrame::Candidates(vec![malformed]),
                ScanFrame::InventoryResult(1, 0),
            ],
        )
        .await
        .0;
    let LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, reason, _) = outcome else {
        unreachable!()
    };
    assert!(reason.contains("invalid inventory primary"), "{reason}");
    assert_eq!(session_counters(&fixture).await, (0, 0));
}

#[tokio::test]
async fn inventory_rejects_late_sightings_even_when_both_counts_match() {
    let fixture = scoped_pump_fixture(true).await;
    let (outcome, _) = fixture
        .scan(
            &fixture.context(),
            vec![
                ScanFrame::Candidates(vec![candidate("a.mkv")]),
                ScanFrame::Candidates(vec![sidecar_candidate("a.mkv", "a.srt")]),
                ScanFrame::Candidates(vec![candidate("b.mkv")]),
                ScanFrame::InventoryResult(2, 1),
            ],
        )
        .await;
    let LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, reason, _) = outcome else {
        unreachable!()
    };
    assert!(reason.contains("sighting after groups"), "{reason}");
    assert_eq!(session_counters(&fixture).await, (1, 1));
}

async fn leased_inventory_target() -> (PumpFixture, voom_core::ScanSessionId) {
    use crate::client::{CompleteRequest, RetryRequest};
    use voom_control_plane::scan::ScanRunOutcome;
    let mut fixture = scoped_pump_fixture(true).await;
    let inventory = vec![
        ScanFrame::Candidates(vec![candidate("a.mkv")]),
        ScanFrame::InventoryResult(1, 0),
    ];
    let LeaseOutcome::Complete(result) = fixture.scan(&fixture.context(), inventory).await.0 else {
        unreachable!("inventory must publish");
    };
    let complete = RetryRequest::new(
        "inventory-complete".to_owned(),
        &CompleteRequest {
            node_id: fixture.node_id,
            worker_id: fixture.dispatch.worker_id,
            incarnation_id: fixture.incarnation_id,
            result,
        },
    )
    .unwrap();
    fixture
        .client
        .complete(fixture.dispatch.lease_id, &complete)
        .await
        .unwrap();
    let entry = fixture
        .cp
        .inventory_page(fixture.root_id, None, 1)
        .await
        .unwrap()
        .remove(0);
    let ScanRunOutcome::Requested(run) = fixture
        .cp
        .request_inventory_verification(entry.id, 30)
        .await
        .unwrap()
    else {
        unreachable!("the completed group must be selectable");
    };
    acquire_scan(&mut fixture).await;
    assert_eq!(fixture.dispatch.ticket_id, run.ticket_id);
    (fixture, run.scan_session_id)
}

// This peer accepts connections into its backlog but never replies. No SQLite here.
#[tokio::test(start_paused = true)]
async fn verification_failure_wait_is_bounded_even_with_unlimited_retries() {
    use crate::client::REQUEST_TIMEOUT;
    let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = pump_config(
        NodeId(1),
        SecretString::from("test".to_owned()),
        peer.local_addr().unwrap(),
    );
    let client = ControlPlaneClient::from_config_with_unbounded_retries(&config).unwrap();
    let context = pump_context(NodeId(1), NodeIncarnationId::generate().unwrap());
    let session = Some(voom_core::ScanSessionId(1));
    let started = tokio::time::Instant::now();
    let report =
        |scope| super::fail_session_best_effort(&client, &context, session, "changed", Some(scope));
    let primary = voom_core::ProviderRelativeLocator::new("a.mkv".to_owned()).unwrap();
    tokio::time::timeout(
        REQUEST_TIMEOUT + Duration::from_secs(1),
        report(voom_core::ScanScope::Verify(primary)),
    )
    .await
    .unwrap();
    assert!(started.elapsed() >= REQUEST_TIMEOUT);
    for traversal in [voom_core::ScanScope::Full, voom_core::ScanScope::Inventory] {
        tokio::time::timeout(Duration::from_secs(1), report(traversal))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn verification_failure_is_durable_before_lease_settlement() {
    use crate::client::{FailRequest, RetryRequest};
    let (fixture, session) = leased_inventory_target().await;
    let (outcome, _) = fixture
        .scan(
            &fixture.context(),
            vec![ScanFrame::Error(
                FailureClass::ArtifactUnavailable,
                "changed sidecar, run inventory again",
            )],
        )
        .await;
    let LeaseOutcome::Failure(class, reason, evidence) = outcome else {
        unreachable!("changed membership must fail the lease");
    };
    assert_eq!(class, FailureClass::ArtifactUnavailable);
    assert!(reason.contains("run inventory again"));
    // The caller can settle as soon as the pump returns. Do not poll.
    let reported = fixture.cp.scan_session(session).await.unwrap();
    assert_eq!(reported.status, voom_core::ScanSessionStatus::Failed);
    assert_eq!(reported.terminal_reason.unwrap().as_str(), reason);
    let failure = RetryRequest::new(
        "changed-member".to_owned(),
        &FailRequest {
            node_id: fixture.node_id,
            worker_id: fixture.dispatch.worker_id,
            incarnation_id: fixture.incarnation_id,
            reason,
            class,
            evidence,
        },
    )
    .unwrap();
    fixture
        .client
        .fail(fixture.dispatch.lease_id, &failure)
        .await
        .unwrap();
}

#[tokio::test]
async fn verification_rechecks_original_root_alias_even_if_old_storage_is_readable() {
    let (mut fixture, session) = leased_inventory_target().await;
    let aliases = tempfile::tempdir().unwrap();
    let current = aliases.path().join("current");
    std::fs::create_dir(aliases.path().join("other")).unwrap();
    std::os::unix::fs::symlink(fixture.root_directory.path(), &current).unwrap();
    let mut context = fixture.context();
    context
        .storage_roots
        .insert(fixture.root_id.0, current.clone());
    fixture.dispatch.dispatch_payload["rendered_payload"]["provider_locator"] = json!(current);
    let frames = vec![
        ScanFrame::Candidates(vec![candidate("a.mkv")]),
        ScanFrame::Result(1, 0),
    ];
    let mut recheck = frames.clone();
    recheck.insert(0, ScanFrame::ReplaceRoot(current.clone(), Some("other")));
    let probe = ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree);
    let scan = Arc::new(ScriptedScanWorker {
        frames,
        keys: tokio::sync::Mutex::default(),
        recheck: Some((probe.clone(), recheck)),
    });
    let registry = registry_with(
        scan.clone(),
        ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
        probe,
    );
    let outcome = pump_scan_session(
        &fixture.dispatch,
        scan,
        &credentials(),
        &registry,
        &fixture.client,
        &context,
    )
    .await;
    assert!(current.is_dir() && fixture.root_directory.path().is_dir());
    assert_ne!(
        current.canonicalize().unwrap(),
        fixture.root_directory.path().canonicalize().unwrap()
    );
    assert!(
        matches!(
            outcome,
            LeaseOutcome::Failure(FailureClass::ExternalSystemUnavailable, _, _)
        ),
        "{outcome:?}"
    );
    assert_failed_without_publication(&fixture, session).await;
}

#[tokio::test]
async fn inventory_direct_rechecks_member_and_root_before_publication() {
    for lock_root in [false, true] {
        let (fixture, session) = leased_inventory_target().await;
        let root = fixture.root_directory.path();
        let mut member = candidate("a.mkv");
        let frames = vec![
            ScanFrame::Candidates(vec![member.clone()]),
            ScanFrame::Result(1, 0),
        ];
        let recheck = if lock_root {
            // The file can still be opened by name, but inventory coverage is lost.
            std::fs::write(root.join("a.mkv"), b"readable").unwrap();
            let mut frames = frames.clone();
            frames.insert(0, ScanFrame::LockRoot(root.to_owned(), 0o100));
            frames
        } else {
            member.primary.size_bytes += 1;
            vec![ScanFrame::Candidates(vec![member]), ScanFrame::Result(1, 0)]
        };
        let probe =
            ScriptedSingleFileWorker::new(OperationKind::ProbeFile, SingleFileBehavior::Agree);
        let scan = Arc::new(ScriptedScanWorker {
            frames,
            keys: tokio::sync::Mutex::default(),
            recheck: Some((probe.clone(), recheck)),
        });
        let registry = registry_with(
            scan.clone(),
            ScriptedSingleFileWorker::new(OperationKind::HashFile, SingleFileBehavior::Agree),
            probe,
        );
        let outcome = pump_scan_session(
            &fixture.dispatch,
            scan.clone(),
            &credentials(),
            &registry,
            &fixture.client,
            &fixture.context(),
        )
        .await;
        let keys = scan.keys.lock().await;
        assert_eq!(keys.len(), 2, "{outcome:?}");
        assert_ne!(
            keys[0], keys[1],
            "worker replay must not satisfy the recheck"
        );
        if lock_root {
            assert_eq!(
                std::fs::metadata(root).unwrap().permissions().mode() & 0o777,
                0o100
            );
            let locked = std::fs::read_dir(root).is_err();
            let file = std::fs::read(root.join("a.mkv"));
            std::fs::set_permissions(root, Permissions::from_mode(0o700)).unwrap();
            assert_eq!(file.unwrap(), b"readable");
            if !locked {
                // An administrator can read the directory anyway.
                continue;
            }
        }
        let LeaseOutcome::Failure(class, reason, _) = outcome else {
            unreachable!("verification published despite losing coverage");
        };
        if lock_root {
            assert_eq!(class, FailureClass::ExternalSystemUnavailable);
            assert!(reason.contains("went away during the scan"), "{reason}");
        } else {
            assert_eq!(class, FailureClass::MalformedWorkerResult);
            assert!(reason.contains("pinned inventory group"), "{reason}");
        }
        assert_failed_without_publication(&fixture, session).await;
    }
}

async fn assert_failed_without_publication(
    fixture: &PumpFixture,
    session: voom_core::ScanSessionId,
) {
    // Failure is reported asynchronously. Even before it settles no observation may escape.
    for _ in 0..100 {
        let (status, accepted, observations, snapshots, locations): (String, i64, i64, i64, i64) =
            sqlx::query_as(
                "SELECT status, observation_count, \
                (SELECT count(*) FROM scan_observations WHERE scan_session_id=scan_sessions.id), \
                (SELECT count(*) FROM media_snapshots), (SELECT count(*) FROM file_locations) \
             FROM scan_sessions WHERE id=?",
            )
            .bind(i64::try_from(session.0).unwrap())
            .fetch_one(&fixture.db)
            .await
            .unwrap();
        assert_eq!((accepted, observations, snapshots, locations), (0, 0, 0, 0));
        if status == "failed" {
            return;
        }
        assert_eq!(status, "running");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    unreachable!("session never reached failed");
}
#[tokio::test]
async fn inventory_tally_is_invalid_on_both_direct_member_checks() {
    let fixture = pump_fixture().await;
    let context = fixture.context();
    let session = voom_core::ScanSessionId(SESSION);
    let mut batches = super::BatchSubmitter::new(&fixture.client, &context, session);
    let file = candidate("a.mkv");
    let group: voom_core::InventoryGroup = serde_json::from_value(json!(file)).unwrap();
    let request = voom_worker_protocol::ScanLibraryRequest {
        provider_locator: fixture.root_directory.path().to_str().unwrap().to_owned(),
        extension_allowlist: Vec::new(),
        scope: voom_core::ScanScope::Verify(group.primary.provider_relative_locator.clone()),
        membership: Some(group),
        patterns: voom_core::ScanPatterns::default(),
    };
    for recheck in [false, true] {
        let worker = ScriptedScanWorker::new(vec![
            ScanFrame::Candidates(vec![file.clone()]),
            ScanFrame::InventoryResult(1, 0),
        ]);
        let result = super::dispatch_scan_library(
            worker.as_ref(),
            &credentials(),
            &context,
            &request,
            recheck,
            &mut batches,
        )
        .await;
        assert!(
            matches!(
                result,
                Err(super::PumpFailure {
                    class: FailureClass::MalformedWorkerResult,
                    ..
                })
            ),
            "recheck={recheck}"
        );
    }
}

#[test]
fn verification_requires_a_matching_file_key_on_every_hash() {
    let file = candidate("film.mkv").primary;
    let mut result = agreeing_hash_result();
    assert!(require_inventory_facts(&file, &result).is_ok());
    result.file_key.as_mut().unwrap().ino += 1;
    assert!(require_inventory_facts(&file, &result).is_err());
    result.file_key = None;
    assert!(require_inventory_facts(&file, &result).is_err());
}
