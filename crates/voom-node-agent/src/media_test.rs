//! Media-executor tests against a scripted worker child (ADR 0075 design C3
//! test strategy). Hermetic: every fixture lives under a unique temp dir, the
//! child is an in-process [`ClientHandle`] over a duplex stream, and no
//! control plane is contacted because the executor settles outcomes locally.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use secrecy::SecretString;
use serde_json::{Value as JsonValue, json};
use tempfile::TempDir;
use tokio::sync::Mutex;
use voom_core::ids::ArtifactCommitIntentId;
use voom_core::{
    ArtifactAccessMode, FailureClass, LeaseId, NodeId, NodeIncarnationId, OperationKind, TicketId,
    VoomError, WorkerId,
};
use voom_worker_protocol::{
    ClientHandle, DispatchStream, HandshakeResponse, NdjsonReader, OperationRequest,
    OperationResponse, ProgressFrame, ProtocolError, WorkerCredentials,
};

use crate::client::{
    AcquireOutcome, AcquireRequest, ActivateOutcome, ActivateRequest, ArtifactAccessPlan,
    CommitApplyingOutcome, CommitApplyingRequest, CommitAuthorizeOutcome, CommitAuthorizeRequest,
    CommitCompleteOutcome, CommitCompleteRequest, CommitOpenOutcome, CommitOpenRequest,
    CommitOutcomeRequest, CommitReceiptOutcome, CompleteOutcome, CompleteRequest,
    DeactivateOutcome, DeactivateRequest, FailOutcome, FailRequest, LeaseDispatch,
    LeaseHeartbeatOutcome, LeaseHeartbeatRequest, NodeHeartbeatOutcome, NodeHeartbeatRequest,
    RetryRequest,
};
use crate::config::WorkerConfig;
use crate::runtime::{ChildEndpoint, ChildEndpointRegistry, ControlPlaneApi, CoordinatorContext};

use super::is_media_dispatch_operation;
use super::{media_outcome, remove_worker_outputs};

/// Shared fixture bytes: what the "source" file on disk contains.
const SOURCE_BYTES: &[u8] = b"voom-media-source-bytes";
/// What the scripted transcode child writes as the staged output.
const OUTPUT_BYTES: &[u8] = b"transcoded-output-bytes";

// ---------------------------------------------------------------- fixtures --

fn hash_of(bytes: &[u8]) -> String {
    format!("blake3:{}", blake3::hash(bytes).to_hex())
}

fn write_source(root: &TempDir) -> PathBuf {
    let directory = root.path().join("media");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("source.mkv");
    std::fs::write(&path, SOURCE_BYTES).unwrap();
    path
}

fn ensure_output_parent(root: &TempDir) -> PathBuf {
    let directory = root.path().join("staged");
    std::fs::create_dir_all(&directory).unwrap();
    directory.join("out.mkv")
}

fn storage_roots(root: &TempDir) -> HashMap<u64, PathBuf> {
    HashMap::from([(1_u64, root.path().to_path_buf())])
}

/// The workflow wrapper retained by the acquisition API around rendered media.
fn media_payload(envelope: &JsonValue) -> JsonValue {
    voom_control_plane::workflow::WorkflowTicketPayload::new_for_test(
        "media-workflow",
        "media-plan",
        "media-node",
        "media-branch",
        OperationKind::TranscodeAudio,
        json!({"ticket_id": 7, "media_dispatch": envelope}),
    )
    .to_ticket_payload()
    .unwrap()
}

fn transcode_audio_envelope(source_size: u64, source_hash: &str) -> JsonValue {
    json!({
        "operation": "transcode_audio",
        "schema": voom_core::PROTOCOL_VERSION,
        "source": {
            "storage_root_id": 1,
            "provider_relative_locator": "media/source.mkv"
        },
        "expected": {
            "size_bytes": source_size,
            "content_hash": source_hash,
            "modified_at": null,
            "local_file_key": null
        },
        "output_container": "mkv",
        "output": {
            "storage_root_id": 1,
            "provider_relative_locator": "staged/out.mkv",
            "overwrite": false
        },
        "selection": {
            "selected_streams": [
                {"snapshot_stream_id": "s1", "provider_stream_index": 1}
            ]
        },
        "settings": {"target_codec": "opus", "profile": "default"}
    })
}

fn audio_observed(size_bytes: u64, content_hash: &str) -> JsonValue {
    json!({"size_bytes": size_bytes, "content_hash": content_hash})
}

/// The typed result the scripted transcode child emits for [`OUTPUT_BYTES`],
/// reporting `reported_output_size` so the fact-mismatch test can lie by one.
fn transcode_audio_result(reported_output_size: u64) -> JsonValue {
    json!({
        "status": "transcoded",
        "provider": "test-ffmpeg",
        "provider_version": "0",
        "input_pre": audio_observed(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES)),
        "input_post": audio_observed(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES)),
        "output": audio_observed(reported_output_size, &hash_of(OUTPUT_BYTES)),
        "output_container": "mkv",
        "selected_snapshot_stream_ids": ["s1"],
        "output_audio_codecs": ["opus"],
        "selected_output_streams": [
            {
                "snapshot_stream_id": "s1",
                "output_provider_stream_index": 0,
                "codec": "opus"
            }
        ]
    })
}

fn result_frame(lease_id: LeaseId, payload: JsonValue) -> ProgressFrame {
    ProgressFrame::Result {
        lease_id,
        seq: 0,
        emitted_at: time::OffsetDateTime::UNIX_EPOCH,
        payload,
    }
}

type Script = Box<dyn Fn(&OperationRequest) -> ProgressFrame + Send + Sync>;

/// One in-process child: records every request, then answers through the
/// caller's script. Scripts may touch the filesystem to emulate real workers.
struct ScriptedMediaWorker {
    requests: Mutex<Vec<(OperationKind, JsonValue)>>,
    script: Script,
}

impl ScriptedMediaWorker {
    fn new(script: Script) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            script,
        })
    }
}

impl std::fmt::Debug for ScriptedMediaWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ScriptedMediaWorker").finish()
    }
}

async fn write_frame(writer: &mut tokio::io::DuplexStream, frame: &ProgressFrame) {
    let mut bytes = serde_json::to_vec(frame).unwrap();
    bytes.push(b'\n');
    tokio::io::AsyncWriteExt::write_all(writer, &bytes)
        .await
        .unwrap();
    tokio::io::AsyncWriteExt::flush(writer).await.unwrap();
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

#[async_trait::async_trait]
impl ClientHandle for ScriptedMediaWorker {
    async fn handshake(&self, offered: u32) -> Result<HandshakeResponse, ProtocolError> {
        Ok(HandshakeResponse { agreed: offered })
    }

    async fn identity(
        &self,
        credentials: &WorkerCredentials,
    ) -> Result<voom_worker_protocol::WorkerIdentityResponse, ProtocolError> {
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
    ) -> Result<DispatchStream, ProtocolError> {
        self.requests
            .lock()
            .await
            .push((request.operation, request.payload.clone()));
        let frame = (self.script)(&request);
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            write_frame(&mut writer, &frame).await;
        });
        Ok(stream_for(&request, reader))
    }
}

/// A stand-in control-plane API; the media executor never calls it.
#[derive(Debug)]
struct UnusedControlPlane;

macro_rules! never_called {
    () => {
        unimplemented!("the media executor settles outcomes without the control plane")
    };
}

#[async_trait::async_trait]
impl crate::tool_runs::ToolRunReceiver for UnusedControlPlane {
    async fn record_tool_runs(
        &self,
        request: &RetryRequest<voom_worker_protocol::ToolRunBatch>,
    ) -> Result<voom_worker_protocol::ToolRunBatchOutcome, VoomError> {
        let _ = request;
        never_called!()
    }
}

#[async_trait::async_trait]
impl ControlPlaneApi for UnusedControlPlane {
    async fn activate(
        &self,
        _: NodeId,
        _: &RetryRequest<ActivateRequest>,
    ) -> Result<ActivateOutcome, VoomError> {
        never_called!()
    }

    async fn worker_readiness(
        &self,
        _: NodeId,
        _: WorkerId,
        _: &RetryRequest<crate::client::WorkerReadinessRequest>,
    ) -> Result<crate::client::WorkerReadinessOutcome, VoomError> {
        never_called!()
    }

    async fn deactivate(
        &self,
        _: NodeId,
        _: &RetryRequest<DeactivateRequest>,
    ) -> Result<DeactivateOutcome, VoomError> {
        never_called!()
    }

    async fn node_heartbeat(
        &self,
        _: NodeId,
        _: &RetryRequest<NodeHeartbeatRequest>,
    ) -> Result<NodeHeartbeatOutcome, VoomError> {
        never_called!()
    }

    async fn acquire(&self, _: &RetryRequest<AcquireRequest>) -> Result<AcquireOutcome, VoomError> {
        never_called!()
    }

    async fn lease_heartbeat(
        &self,
        _: LeaseId,
        _: &RetryRequest<LeaseHeartbeatRequest>,
    ) -> Result<LeaseHeartbeatOutcome, VoomError> {
        never_called!()
    }

    async fn complete(
        &self,
        _: LeaseId,
        _: &RetryRequest<CompleteRequest>,
    ) -> Result<CompleteOutcome, VoomError> {
        never_called!()
    }

    async fn fail(
        &self,
        _: LeaseId,
        _: &RetryRequest<FailRequest>,
    ) -> Result<FailOutcome, VoomError> {
        never_called!()
    }

    async fn commit_open(
        &self,
        _: &RetryRequest<CommitOpenRequest>,
    ) -> Result<CommitOpenOutcome, VoomError> {
        never_called!()
    }

    async fn authorize_commit_intent(
        &self,
        _: ArtifactCommitIntentId,
        _: &RetryRequest<CommitAuthorizeRequest>,
    ) -> Result<CommitAuthorizeOutcome, VoomError> {
        never_called!()
    }

    async fn report_commit_applying(
        &self,
        _: ArtifactCommitIntentId,
        _: &RetryRequest<CommitApplyingRequest>,
    ) -> Result<CommitApplyingOutcome, VoomError> {
        never_called!()
    }

    async fn report_commit_outcome(
        &self,
        _: ArtifactCommitIntentId,
        _: &RetryRequest<CommitOutcomeRequest>,
    ) -> Result<CommitReceiptOutcome, VoomError> {
        never_called!()
    }

    async fn complete_commit_intent(
        &self,
        _: ArtifactCommitIntentId,
        _: &RetryRequest<CommitCompleteRequest>,
    ) -> Result<CommitCompleteOutcome, VoomError> {
        never_called!()
    }
}

fn credentials() -> WorkerCredentials {
    WorkerCredentials {
        worker_id: WorkerId(31),
        worker_epoch: 0,
        secret: SecretString::from("media-child-secret"),
    }
}

fn media_worker_config(name: &str, operations: Vec<OperationKind>) -> WorkerConfig {
    WorkerConfig {
        name: name.to_owned(),
        program: PathBuf::from("/bin/false"),
        args: Vec::new(),
        operations,
        artifact_access: vec![ArtifactAccessMode::SharedMount],
        dependencies: crate::config::WorkerDependencyPaths::default(),
        accelerator: None,
        max_parallel: 2,
    }
}

fn context(
    storage_roots: HashMap<u64, PathBuf>,
    endpoints: ChildEndpointRegistry,
) -> CoordinatorContext {
    CoordinatorContext {
        tool_runs: crate::tool_runs::ToolRunQueue::start(Arc::new(UnusedControlPlane), NodeId(7)),
        client: Arc::new(UnusedControlPlane),
        scan_client: None,
        node_id: NodeId(7),
        incarnation_id: NodeIncarnationId::generate().unwrap(),
        worker_id: WorkerId(14),
        lease_ttl: Duration::from_secs(30),
        progress_timeout: Duration::from_secs(5),
        poll_interval: Duration::from_millis(50),
        shutdown_grace: Duration::from_secs(1),
        budgets: crate::runtime::ShutdownBudgets::DEFAULT,
        worker: media_worker_config("ffmpeg", vec![OperationKind::TranscodeAudio]),
        endpoints,
        storage_roots,
        probe_hash_reuse: false,
        fatal_tx: tokio::sync::mpsc::unbounded_channel().0,
    }
}

fn media_dispatch(operation: &str, payload: JsonValue) -> LeaseDispatch {
    LeaseDispatch {
        lease_id: LeaseId(423),
        scheduler_decision_id: 1,
        ticket_id: TicketId(9),
        worker_id: WorkerId(14),
        operation: operation.to_owned(),
        dispatch_payload: payload,
        lease_ttl_seconds: 30,
        heartbeat_after_seconds: 10,
        artifact_access_plan: ArtifactAccessPlan {
            id: 1,
            owner_node_id: Some(7),
            access_evidence: None,
        },
    }
}

/// Registry carrying the media child's own entry plus an optional live ffprobe
/// endpoint for the staged-output snapshot attachment.
fn registry_with(probe: Option<Arc<dyn ClientHandle>>) -> ChildEndpointRegistry {
    let mut workers = vec![media_worker_config(
        "ffmpeg",
        vec![OperationKind::TranscodeAudio],
    )];
    if probe.is_some() {
        workers.push(media_worker_config(
            "ffprobe",
            vec![OperationKind::ProbeFile],
        ));
    }
    let registry = ChildEndpointRegistry::new(&workers);
    if let Some(client) = probe {
        registry.publish(
            "ffprobe",
            ChildEndpoint {
                client,
                credentials: WorkerCredentials {
                    worker_id: WorkerId(99),
                    ..credentials()
                },
                operations: vec![OperationKind::ProbeFile],
            },
        );
    }
    registry
}

/// Script answering a transcode-audio dispatch by writing the staged output
/// and reporting its true facts.
fn transcode_script(output: PathBuf) -> Script {
    Box::new(move |request| {
        std::fs::write(&output, OUTPUT_BYTES).unwrap();
        result_frame(
            request.lease_id,
            transcode_audio_result(OUTPUT_BYTES.len() as u64),
        )
    })
}

/// Script emulating the ffprobe child: echoes the requested expected facts
/// back as observed and attaches a recognizable snapshot.
fn probe_script() -> Script {
    Box::new(|request| {
        let expected = &request.payload["expected"];
        let observed = json!({
            "size_bytes": expected["size_bytes"],
            "content_hash": expected["content_hash"]
        });
        result_frame(
            request.lease_id,
            json!({
                "status": "probed",
                "provider": "test-ffprobe",
                "provider_version": "0",
                "pre_probe": observed,
                "post_probe": observed,
                "snapshot": {"format": "probe-v1"}
            }),
        )
    })
}

#[tokio::test]
async fn mutation_requires_attributed_matching_probe() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let output = ensure_output_parent(&root);
    let worker = ScriptedMediaWorker::new(transcode_script(output));
    let probe = ScriptedMediaWorker::new(Box::new(|request| {
        let expected = &request.payload["expected"];
        result_frame(
            request.lease_id,
            json!({
                "status": "probed", "provider": "test-ffprobe", "provider_version": "0",
                "pre_probe": {"size_bytes": expected["size_bytes"], "content_hash": "blake3:wrong"},
                "post_probe": {"size_bytes": expected["size_bytes"], "content_hash": expected["content_hash"]},
                "snapshot": {"format": "probe-v1"}
            }),
        )
    }));
    let outcome = run(
        &root,
        worker,
        registry_with(Some(probe)),
        media_payload(&transcode_audio_envelope(
            SOURCE_BYTES.len() as u64,
            &hash_of(SOURCE_BYTES),
        )),
    )
    .await;
    assert!(
        matches!(
            outcome,
            super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, _, _)
        ),
        "a probe of different bytes cannot authorize publication: {outcome:?}"
    );
}

/// Run a transcode whose staged output is probed by `probe`; it must fail.
async fn failed_output_probe(probe: Option<Arc<dyn ClientHandle>>) -> (FailureClass, String) {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let output = ensure_output_parent(&root);
    let outcome = run(
        &root,
        ScriptedMediaWorker::new(transcode_script(output)),
        registry_with(probe),
        media_payload(&transcode_audio_envelope(
            SOURCE_BYTES.len() as u64,
            &hash_of(SOURCE_BYTES),
        )),
    )
    .await;
    let super::LeaseOutcome::Failure(class, reason, _) = outcome else {
        unreachable!("an output without a probe cannot be published: {outcome:?}");
    };
    (class, reason)
}

/// A probe worker that goes away: before it answers, or during its answer.
#[derive(Debug)]
struct VanishingProbe {
    answers: bool,
}

#[async_trait::async_trait]
impl ClientHandle for VanishingProbe {
    async fn handshake(&self, offered: u32) -> Result<HandshakeResponse, ProtocolError> {
        Ok(HandshakeResponse { agreed: offered })
    }

    async fn identity(
        &self,
        _credentials: &WorkerCredentials,
    ) -> Result<voom_worker_protocol::WorkerIdentityResponse, ProtocolError> {
        unreachable!("the media executor does not ask for the identity")
    }

    async fn dispatch(
        &self,
        _credentials: &WorkerCredentials,
        _idempotency_key: &str,
        request: OperationRequest,
    ) -> Result<DispatchStream, ProtocolError> {
        if self.answers {
            let (_, reader) = tokio::io::duplex(64);
            return Ok(stream_for(&request, reader));
        }
        Err(ProtocolError::ConnectionLost {
            detail: "request: reset".to_owned(),
        })
    }
}

#[tokio::test]
async fn a_crash_while_probing_a_staged_output_is_a_crash() {
    let tool_crash = ScriptedMediaWorker::new(Box::new(|request| ProgressFrame::Error {
        lease_id: request.lease_id,
        seq: 0,
        emitted_at: time::OffsetDateTime::UNIX_EPOCH,
        class: FailureClass::WorkerCrash,
        code: voom_core::ErrorCode::WorkerCrash,
        message: "ffprobe was ended by signal 11".to_owned(),
        payload: None,
    }));
    let cases: [(Arc<dyn ClientHandle>, &str); 3] = [
        (tool_crash, "ffprobe was ended by signal 11"),
        (Arc::new(VanishingProbe { answers: false }), "reset"),
        (
            Arc::new(VanishingProbe { answers: true }),
            "ended before a terminal frame",
        ),
    ];
    for (probe, text) in cases {
        let (class, reason) = failed_output_probe(Some(probe)).await;
        assert_eq!(class, FailureClass::WorkerCrash, "{reason}");
        assert!(reason.starts_with("staged output probe: "), "{reason}");
        assert!(reason.contains(text), "{reason}");
    }
}

#[tokio::test]
async fn a_staged_output_without_a_probe_worker_names_the_missing_worker() {
    let (class, reason) = failed_output_probe(None).await;
    assert_eq!(class, FailureClass::NoEligibleWorker, "{reason}");
}

async fn run(
    root: &TempDir,
    worker: Arc<dyn ClientHandle>,
    registry: ChildEndpointRegistry,
    payload: JsonValue,
) -> super::LeaseOutcome {
    run_operation(root, worker, registry, "transcode_audio", payload).await
}

async fn run_operation(
    root: &TempDir,
    worker: Arc<dyn ClientHandle>,
    registry: ChildEndpointRegistry,
    operation: &str,
    payload: JsonValue,
) -> super::LeaseOutcome {
    let context = context(storage_roots(root), registry);
    let credentials = credentials();
    media_outcome(
        &media_dispatch(operation, payload),
        worker,
        &credentials,
        &context,
        &context.storage_roots,
        &context.endpoints,
    )
    .await
}

async fn recorded_requests(worker: &Arc<ScriptedMediaWorker>) -> Vec<(OperationKind, JsonValue)> {
    worker.requests.lock().await.clone()
}

// ------------------------------------------------------------------ tests --

#[test]
fn media_operations_are_exactly_the_byte_touching_set() {
    for operation in [
        "probe_file",
        "transcode_audio",
        "extract_audio",
        "transcode_video",
        "remux",
        "back_up_file",
        "verify_artifact",
        "check_finished_file",
        "score_quality",
    ] {
        assert!(is_media_dispatch_operation(operation));
    }
    for operation in ["scan_library", "hash_file", "commit_artifact", "nonsense"] {
        assert!(!is_media_dispatch_operation(operation));
    }
}

/// A payload without the nested `media_dispatch` object is not a renderable
/// media dispatch and must fail before any child sees work.
#[tokio::test]
async fn missing_envelope_object_fails_before_child_dispatch() {
    let root = TempDir::new().unwrap();
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
    let outcome = run(&root, worker.clone(), registry_with(None), json!({})).await;

    assert!(matches!(
        outcome,
        super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, _, _)
    ));
    assert!(recorded_requests(&worker).await.is_empty());
}

#[tokio::test]
async fn malformed_workflow_payloads_fail_before_child_dispatch() {
    let envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    for payload in [
        json!({"media_dispatch": envelope}),
        json!({"rendered_payload": null}),
        json!({"rendered_payload": []}),
        json!({"rendered_payload": "invalid"}),
        json!({"rendered_payload": {}}),
        json!({"rendered_payload": {"media_dispatch": null}}),
        json!({"rendered_payload": {"media_dispatch": []}}),
    ] {
        let root = TempDir::new().unwrap();
        let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
        let outcome = run(&root, worker.clone(), registry_with(None), payload).await;
        assert!(matches!(
            outcome,
            super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, _, _)
        ));
        assert!(recorded_requests(&worker).await.is_empty());
        assert!(!root.path().join("staged").exists());
    }
}

#[tokio::test]
async fn unknown_envelope_field_fails_before_child_dispatch() {
    let root = TempDir::new().unwrap();
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    envelope["sneaky"] = json!("extra");
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(None),
        media_payload(&envelope),
    )
    .await;

    assert!(matches!(
        outcome,
        super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, _, _)
    ));
    assert!(recorded_requests(&worker).await.is_empty());
}

#[tokio::test]
async fn schema_mismatch_fails_before_child_dispatch() {
    let root = TempDir::new().unwrap();
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    envelope["schema"] = json!(3); // A legacy API's envelope must fail before byte access.
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(None),
        media_payload(&envelope),
    )
    .await;

    assert!(matches!(outcome,
        super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, reason, _)
            if reason.contains("media dispatch schema 3 does not match protocol version 23")
    ));
    assert!(recorded_requests(&worker).await.is_empty());
}

#[tokio::test]
async fn binding_miss_fails_before_child_dispatch() {
    let root = TempDir::new().unwrap();
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    envelope["source"]["storage_root_id"] = json!(99);
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(None),
        media_payload(&envelope),
    )
    .await;

    assert!(matches!(
        outcome,
        super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, _, _)
    ));
    assert!(recorded_requests(&worker).await.is_empty());
}

#[tokio::test]
async fn locator_escape_fails_without_child_dispatch() {
    let root = TempDir::new().unwrap();
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    envelope["output"]["provider_relative_locator"] = json!("../escape.bin");
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(None),
        media_payload(&envelope),
    )
    .await;

    assert!(matches!(
        outcome,
        super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, _, _)
    ));
    assert!(recorded_requests(&worker).await.is_empty());
}

#[tokio::test]
async fn source_fact_mismatch_fails_without_child_dispatch() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    // Pin facts for different bytes than the fixture actually wrote.
    let envelope =
        transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(b"drifted-content"));
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(None),
        media_payload(&envelope),
    )
    .await;

    match outcome {
        super::LeaseOutcome::Failure(FailureClass::ArtifactChecksumMismatch, reason, evidence) => {
            assert!(reason.contains("source"), "{reason}");
            assert!(evidence.get("agent_observed").is_some());
        }
        other => unreachable!("expected checksum-mismatch failure, got {other:?}"),
    }
    assert!(recorded_requests(&worker).await.is_empty());
}

#[tokio::test]
async fn invalid_output_parents_fail_before_child_dispatch() {
    for (root_id, locator, expected_reason) in [
        (99, "fresh/out.mkv", "no provider locator configured"),
        (1, "../escape/out.mkv", "provider-relative locator invalid"),
        (
            1,
            "blocked/out.mkv",
            "cannot prepare planned media output parent",
        ),
    ] {
        let root = TempDir::new().unwrap();
        write_source(&root);
        std::fs::write(root.path().join("blocked"), b"keep-existing-file").unwrap();
        let mut envelope =
            transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
        envelope["output"]["storage_root_id"] = json!(root_id);
        envelope["output"]["provider_relative_locator"] = json!(locator);
        let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
        let outcome = run(
            &root,
            worker.clone(),
            registry_with(None),
            media_payload(&envelope),
        )
        .await;
        match outcome {
            super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, reason, _) => {
                assert!(reason.contains(expected_reason), "{reason}");
            }
            other => unreachable!("expected invalid parent failure, got {other:?}"),
        }
        assert!(recorded_requests(&worker).await.is_empty());
        assert!(!root.path().join("fresh").exists());
        assert_eq!(
            std::fs::read(root.path().join("blocked")).unwrap(),
            b"keep-existing-file"
        );
        assert_eq!(
            std::fs::read(root.path().join("media/source.mkv")).unwrap(),
            SOURCE_BYTES
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_output_parent_fails_without_creating_outside_directories() {
    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    write_source(&root);
    std::os::unix::fs::symlink(outside.path(), root.path().join("linked")).unwrap();
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    envelope["output"]["provider_relative_locator"] = json!("linked/new/out.mkv");
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(None),
        media_payload(&envelope),
    )
    .await;
    assert!(matches!(
        outcome,
        super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, _, _)
    ));
    assert!(recorded_requests(&worker).await.is_empty());
    assert!(!outside.path().join("new").exists());
}

#[tokio::test]
async fn read_only_media_source_parent_is_not_created() {
    let root = TempDir::new().unwrap();
    let envelope = json!({
        "operation": "probe", "schema": voom_core::PROTOCOL_VERSION,
        "source": {"storage_root_id": 1, "provider_relative_locator": "missing/source.mkv"},
        "expected": {"size_bytes": 1, "content_hash": hash_of(SOURCE_BYTES),
                     "modified_at": null, "local_file_key": null}
    });
    let decoded = voom_worker_protocol::decode_media_dispatch(&envelope).unwrap();
    super::resolve_plan(&storage_roots(&root), &decoded)
        .await
        .unwrap();
    assert!(!root.path().join("missing").exists());
}

#[tokio::test]
async fn fresh_output_parent_is_prepared_before_child_dispatch() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let output = std::fs::canonicalize(root.path())
        .unwrap()
        .join("fresh/nested/out.mkv");
    assert!(!output.parent().unwrap().exists());
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    envelope["output"]["provider_relative_locator"] = json!("fresh/nested/out.mkv");
    let decoded = voom_worker_protocol::decode_media_dispatch(&envelope).unwrap();
    let plan = super::resolve_plan(&storage_roots(&root), &decoded)
        .await
        .unwrap();
    assert!(plan.outputs[0].path.parent().unwrap().is_dir());
    let worker = ScriptedMediaWorker::new(transcode_script(output.clone()));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(Some(ScriptedMediaWorker::new(probe_script()))),
        media_payload(&envelope),
    )
    .await;
    assert!(
        matches!(outcome, super::LeaseOutcome::Complete(_)),
        "{outcome:?}"
    );
    assert_eq!(recorded_requests(&worker).await.len(), 1);
    assert_eq!(std::fs::read(output).unwrap(), OUTPUT_BYTES);
    assert_eq!(
        std::fs::read(root.path().join("media/source.mkv")).unwrap(),
        SOURCE_BYTES
    );
}

#[tokio::test]
async fn happy_path_completes_with_agent_observed_evidence() {
    let root = TempDir::new().unwrap();
    // The resolver canonicalizes the storage root before joining the handle's
    // locator (macOS hands back /var/... while the bytes live under
    // /private/var/...), so expectations must be built from canonical paths
    // too — same fixture rule as commit_test's rooted resolver tests.
    let source = tokio::fs::canonicalize(write_source(&root)).await.unwrap();
    let staged_parent = ensure_output_parent(&root);
    let output = tokio::fs::canonicalize(staged_parent.parent().unwrap())
        .await
        .unwrap()
        .join(staged_parent.file_name().unwrap());
    let probe = ScriptedMediaWorker::new(probe_script());
    let worker = ScriptedMediaWorker::new(transcode_script(output.clone()));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(Some(probe)),
        media_payload(&transcode_audio_envelope(
            SOURCE_BYTES.len() as u64,
            &hash_of(SOURCE_BYTES),
        )),
    )
    .await;

    let result = match outcome {
        super::LeaseOutcome::Complete(result) => result,
        other => unreachable!("expected completion, got {other:?}"),
    };

    // The path-based child request was built from resolved node-local paths.
    let requests = recorded_requests(&worker).await;
    assert_eq!(requests.len(), 1);
    let (operation, payload) = &requests[0];
    assert_eq!(*operation, OperationKind::TranscodeAudio);
    assert_eq!(payload["input"]["path"], json!(source.to_string_lossy()));
    assert_eq!(payload["output"]["overwrite"], json!(false));
    assert_eq!(
        payload["output"]["staging_root"],
        json!(output.parent().unwrap().to_string_lossy())
    );
    assert_eq!(payload["output"]["path"], json!(output.to_string_lossy()));

    // Evidence carries this agent's own observations plus the ffprobe snapshot.
    let observed = &result["agent_observed"];
    assert_eq!(
        observed["input_pre"]["content_hash"],
        json!(hash_of(SOURCE_BYTES))
    );
    assert_eq!(
        observed["input_post"]["content_hash"],
        json!(hash_of(SOURCE_BYTES))
    );
    let outputs = observed["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 1);
    assert_eq!(
        outputs[0]["provider_relative_locator"],
        json!("staged/out.mkv")
    );
    assert_eq!(
        outputs[0]["facts"]["size_bytes"],
        json!(OUTPUT_BYTES.len() as u64)
    );
    assert_eq!(
        outputs[0]["facts"]["content_hash"],
        json!(hash_of(OUTPUT_BYTES))
    );
    assert_eq!(outputs[0]["snapshot"]["format"], json!("probe-v1"));
    assert_eq!(
        outputs[0]["probe"]["worker_id"],
        json!(99),
        "probe attribution must name the actual child, not mutation credentials"
    );

    // Validation keeps the output: the commit still has to read it.
    assert_eq!(std::fs::read(&output).unwrap(), OUTPUT_BYTES);
}

#[tokio::test]
async fn stale_residue_is_cleared_before_child_dispatch() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let output = ensure_output_parent(&root);
    std::fs::write(&output, b"residue-from-a-crashed-attempt").unwrap();

    // Whether the planned output was already gone when the child ran.
    let absent_at_dispatch = Arc::new(AtomicBool::new(false));
    let watcher = Arc::clone(&absent_at_dispatch);
    let watched_output = output.clone();
    let script = Box::new(move |request: &OperationRequest| {
        watcher.store(!watched_output.exists(), Ordering::SeqCst);
        std::fs::write(&watched_output, OUTPUT_BYTES).unwrap();
        result_frame(
            request.lease_id,
            transcode_audio_result(OUTPUT_BYTES.len() as u64),
        )
    });
    let worker = ScriptedMediaWorker::new(script);
    let outcome = run(
        &root,
        worker,
        registry_with(Some(ScriptedMediaWorker::new(probe_script()))),
        media_payload(&transcode_audio_envelope(
            SOURCE_BYTES.len() as u64,
            &hash_of(SOURCE_BYTES),
        )),
    )
    .await;

    assert!(matches!(outcome, super::LeaseOutcome::Complete(_)));
    assert!(absent_at_dispatch.load(Ordering::SeqCst));
}

#[tokio::test]
async fn output_fact_mismatch_fails_with_evidence() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let output = ensure_output_parent(&root);
    // The child writes real bytes but lies about their length by one.
    let lying_output = output.clone();
    let script = Box::new(move |request: &OperationRequest| {
        std::fs::write(&lying_output, OUTPUT_BYTES).unwrap();
        result_frame(
            request.lease_id,
            transcode_audio_result(OUTPUT_BYTES.len() as u64 + 1),
        )
    });
    let worker = ScriptedMediaWorker::new(script);
    let outcome = run(
        &root,
        worker,
        registry_with(None),
        media_payload(&transcode_audio_envelope(
            SOURCE_BYTES.len() as u64,
            &hash_of(SOURCE_BYTES),
        )),
    )
    .await;

    match outcome {
        super::LeaseOutcome::Failure(class, reason, evidence) => {
            assert_eq!(class, FailureClass::ArtifactChecksumMismatch);
            assert!(reason.contains("output"), "{reason}");
            let observed = &evidence["agent_observed"];
            assert_eq!(
                observed["input_post"]["content_hash"],
                json!(hash_of(SOURCE_BYTES))
            );
        }
        other => unreachable!("expected checksum-mismatch failure, got {other:?}"),
    }
    // The mismatching bytes stay put for control-plane recovery inspection.
    assert_eq!(std::fs::read(&output).unwrap(), OUTPUT_BYTES);
}

#[tokio::test]
async fn compatibility_fields_and_the_tag_reach_child_request() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let output = ensure_output_parent(&root);
    let output = output
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join("out.mkv");
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    let compatibility = json!({
        "source_snapshot_stream_id": "original-source", "source_channels": 2,
        "source_channel_layout": "stereo", "target_channel_layout": "stereo",
        "retained_streams": [{"snapshot_stream_id": "original-source", "provider_stream_index": 1}]
    });
    envelope["settings"] = json!({"target_codec": "aac", "profile": "default", "add_track": true,
        "target_channels": 2, "compatibility": compatibility});
    let mut payload = media_payload(&envelope);
    let tag = json!({"policy": "movies v3", "record": 7, "source_encoder": "libx265 crf=20"});
    payload["conversion_tag"] = tag.clone();
    let worker = ScriptedMediaWorker::new(transcode_script(output));
    let outcome = run(
        &root,
        worker.clone(),
        registry_with(Some(ScriptedMediaWorker::new(probe_script()))),
        payload,
    )
    .await;
    assert!(
        matches!(outcome, super::LeaseOutcome::Complete(_)),
        "{outcome:?}"
    );
    let requests = recorded_requests(&worker).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].1["audio"], envelope["settings"]);
    assert_eq!(requests[0].1["tag"], tag);
    assert_eq!(requests[0].1["selection"], envelope["selection"]);
    assert_eq!(
        requests[0].1["audio"]["compatibility"]["source_snapshot_stream_id"],
        "original-source"
    );
    assert_eq!(
        requests[0].1["selection"]["selected_streams"][0]["snapshot_stream_id"], "s1",
        "source and result identities must not be conflated"
    );
}

// ADR 0120 contract 3: only the scan pump may ask for hash reuse. The
// media-child probe and every staged-output probe carry no guard, so the
// worker always re-reads their bytes and never reports a hash source (G8).
#[tokio::test]
async fn media_probes_send_no_guard() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let envelope = json!({
        "operation": "probe", "schema": voom_core::PROTOCOL_VERSION,
        "source": {"storage_root_id": 1, "provider_relative_locator": "media/source.mkv"},
        "expected": {"size_bytes": SOURCE_BYTES.len(), "content_hash": hash_of(SOURCE_BYTES),
                     "modified_at": null, "local_file_key": null}
    });
    let decoded = voom_worker_protocol::decode_media_dispatch(&envelope).unwrap();
    let plan = super::resolve_plan(&storage_roots(&root), &decoded)
        .await
        .unwrap();
    let (operation, payload) = super::child_request(&decoded, &plan, None).unwrap();
    assert_eq!(operation, OperationKind::ProbeFile);
    assert!(payload.get("guard").is_none(), "{payload}");

    let output_root = TempDir::new().unwrap();
    write_source(&output_root);
    let staged_parent = ensure_output_parent(&output_root);
    let output = std::fs::canonicalize(staged_parent.parent().unwrap())
        .unwrap()
        .join(staged_parent.file_name().unwrap());
    let probe = ScriptedMediaWorker::new(probe_script());
    let outcome = run(
        &output_root,
        ScriptedMediaWorker::new(transcode_script(output)),
        registry_with(Some(probe.clone())),
        media_payload(&transcode_audio_envelope(
            SOURCE_BYTES.len() as u64,
            &hash_of(SOURCE_BYTES),
        )),
    )
    .await;
    assert!(
        matches!(outcome, super::LeaseOutcome::Complete(_)),
        "{outcome:?}"
    );
    let probes = recorded_requests(&probe).await;
    assert!(!probes.is_empty());
    for (operation, payload) in probes {
        assert_eq!(operation, OperationKind::ProbeFile);
        assert!(payload.get("guard").is_none(), "{payload}");
    }
}

// G6: bytes edited after a reused observation, with size and mtime kept,
// still fail the transform's full input hash before any child dispatch.
#[tokio::test]
async fn restored_mtime_edit_before_transform_fails_checksum_mismatch() {
    use std::io::{Seek, SeekFrom, Write};

    let root = TempDir::new().unwrap();
    let source = write_source(&root);
    let envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    let original_mtime = std::fs::metadata(&source).unwrap().modified().unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .unwrap();
    file.seek(SeekFrom::Start(3)).unwrap();
    file.write_all(b"X").unwrap();
    file.set_modified(original_mtime).unwrap();
    drop(file);
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));

    let outcome = run(
        &root,
        worker.clone(),
        registry_with(None),
        media_payload(&envelope),
    )
    .await;

    assert!(
        matches!(
            outcome,
            super::LeaseOutcome::Failure(FailureClass::ArtifactChecksumMismatch, _, _)
        ),
        "{outcome:?}"
    );
    assert!(recorded_requests(&worker).await.is_empty());
}

fn planned(locator: &str) -> JsonValue {
    json!({
        "storage_root_id": 1,
        "provider_relative_locator": locator,
        "overwrite": false
    })
}

#[tokio::test]
async fn every_output_of_an_extraction_is_removed_and_a_missing_one_is_fine() {
    let root = TempDir::new().unwrap();
    let source = write_source(&root);
    let first = ensure_output_parent(&root);
    std::fs::write(&first, OUTPUT_BYTES).unwrap();
    let neighbour = first.with_file_name("neighbour.mkv");
    std::fs::write(&neighbour, OUTPUT_BYTES).unwrap();
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    let object = envelope.as_object_mut().unwrap();
    object.insert("operation".to_owned(), json!("extract_audio"));
    for field in ["output", "selection", "settings"] {
        object.remove(field);
    }
    let output = |id: &str, locator: &str| {
        json!({
            "output_id": id,
            "selection": {"snapshot_stream_id": id, "provider_stream_index": 1},
            "audio_codec": "opus",
            "output": planned(locator)
        })
    };
    // The missing output comes first, so stopping there would leave the other.
    object.insert(
        "outputs".to_owned(),
        json!([
            output("s1", "staged/missing.mkv"),
            output("s2", "staged/out.mkv")
        ]),
    );
    voom_worker_protocol::decode_media_dispatch(&envelope).unwrap();

    let dispatch = media_dispatch("extract_audio", media_payload(&envelope));
    remove_worker_outputs(&dispatch, &storage_roots(&root)).await;

    assert!(!first.exists());
    assert!(neighbour.exists());
    assert!(source.exists());
}

#[tokio::test]
async fn a_backup_is_never_removed() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let backup = ensure_output_parent(&root);
    std::fs::write(&backup, SOURCE_BYTES).unwrap();
    let envelope = json!({
        "operation": "back_up_file",
        "schema": voom_core::PROTOCOL_VERSION,
        "source": {
            "storage_root_id": 1,
            "provider_relative_locator": "media/source.mkv"
        },
        "destination": planned("staged/out.mkv")
    });
    voom_worker_protocol::decode_media_dispatch(&envelope).unwrap();

    let dispatch = media_dispatch("back_up_file", media_payload(&envelope));
    remove_worker_outputs(&dispatch, &storage_roots(&root)).await;

    assert!(backup.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn removal_does_not_follow_a_symlinked_folder() {
    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let victim = outside.path().join("out.mkv");
    std::fs::write(&victim, b"not ours").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("staged")).unwrap();
    let envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));

    let dispatch = media_dispatch("transcode_audio", media_payload(&envelope));
    remove_worker_outputs(&dispatch, &storage_roots(&root)).await;

    assert!(victim.exists());
}

fn kept_original_result() -> JsonValue {
    json!({
        "status": "original_kept", "provider": "test-ffmpeg", "provider_version": "0",
        "input_pre": audio_observed(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES)),
        "input_post": audio_observed(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES)),
        "kept": {"reason": "over_size_limit", "source_bytes": 1000, "result_bytes": 1100,
            "max_size_percent": 100}
    })
}

fn transcode_video_payload() -> JsonValue {
    let mut envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    let fields = envelope.as_object_mut().unwrap();
    fields.remove("selection");
    fields.remove("settings");
    fields.insert("operation".to_owned(), json!("transcode_video"));
    fields.insert("output_video_codec".to_owned(), json!("hevc"));
    fields.insert(
        "profile".to_owned(),
        json!(voom_worker_protocol::TranscodeVideoProfile::default_hevc()),
    );
    voom_control_plane::workflow::WorkflowTicketPayload::new_for_test(
        "media-workflow",
        "media-plan",
        "media-node",
        "media-branch",
        OperationKind::TranscodeVideo,
        json!({"ticket_id": 7, "media_dispatch": envelope}),
    )
    .to_ticket_payload()
    .unwrap()
}

#[tokio::test]
async fn working_folders_of_a_quality_target_go_before_a_video_job_and_after_its_worker() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let folder = ensure_output_parent(&root).with_file_name("voom-quality-a1b2c3");
    let leave = |folder: &std::path::Path| {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("try-28-0.mkv"), OUTPUT_BYTES).unwrap();
    };
    leave(&folder);

    let absent_at_dispatch = Arc::new(AtomicBool::new(false));
    let (watcher, watched) = (Arc::clone(&absent_at_dispatch), folder.clone());
    let worker = ScriptedMediaWorker::new(Box::new(move |request| {
        watcher.store(!watched.exists(), Ordering::SeqCst);
        result_frame(request.lease_id, kept_original_result())
    }));
    let outcome = run_operation(
        &root,
        worker,
        registry_with(None),
        "transcode_video",
        transcode_video_payload(),
    )
    .await;
    assert!(
        matches!(outcome, super::LeaseOutcome::Complete(_)),
        "{outcome:?}"
    );
    assert!(absent_at_dispatch.load(Ordering::SeqCst));

    if !folder.exists() {
        leave(&folder);
    }
    let dispatch = media_dispatch("transcode_video", transcode_video_payload());
    remove_worker_outputs(&dispatch, &storage_roots(&root)).await;
    assert!(!folder.exists());
}

#[tokio::test]
async fn a_kept_original_completes_without_an_output() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    ensure_output_parent(&root);
    let envelope = transcode_audio_envelope(SOURCE_BYTES.len() as u64, &hash_of(SOURCE_BYTES));
    let worker = ScriptedMediaWorker::new(Box::new(|request| {
        result_frame(request.lease_id, kept_original_result())
    }));
    let audio = run(
        &root,
        worker.clone(),
        registry_with(None),
        media_payload(&envelope),
    )
    .await;
    assert!(
        matches!(
            audio,
            super::LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, ..)
        ),
        "only a video step can keep its original: {audio:?}"
    );

    let outcome = run_operation(
        &root,
        worker,
        registry_with(None),
        "transcode_video",
        transcode_video_payload(),
    )
    .await;

    let super::LeaseOutcome::Complete(result) = outcome else {
        unreachable!("expected completion, got {outcome:?}")
    };
    assert_eq!(result["kept"]["result_bytes"], json!(1100));
    assert_eq!(result["agent_observed"]["outputs"], json!([]));
    assert_eq!(
        result["agent_observed"]["input_post"]["content_hash"],
        json!(hash_of(SOURCE_BYTES))
    );
}

fn check_payload(original: &str) -> JsonValue {
    comparison_payload(
        OperationKind::CheckFinishedFile,
        original,
        json!({"film_rebuilt": true}),
    )
}

fn score_payload(original: &str) -> JsonValue {
    let scoring = json!({
        "scorers": ["acme.faces"],
        "changes": {"deinterlace": "auto", "new_size": null},
    });
    comparison_payload(OperationKind::ScoreQuality, original, scoring)
}

fn comparison_payload(operation: OperationKind, original: &str, more: JsonValue) -> JsonValue {
    let facts = |bytes: &[u8]| {
        json!({
            "size_bytes": bytes.len(), "content_hash": hash_of(bytes),
            "modified_at": null, "local_file_key": null
        })
    };
    let source =
        |locator: &str| json!({"storage_root_id": 1, "provider_relative_locator": locator});
    let mut envelope = json!({
        "operation": operation.as_str(),
        "schema": voom_core::PROTOCOL_VERSION,
        "source": source("media/source.mkv"),
        "expected": facts(SOURCE_BYTES),
        "original": source(original),
        "original_expected": facts(b"original"),
    });
    let JsonValue::Object(more) = more else {
        unreachable!("{more}");
    };
    envelope.as_object_mut().unwrap().extend(more);
    let mut rendered = json!({"media_dispatch": envelope});
    if operation == OperationKind::ScoreQuality {
        rendered["original_storage_root_id"] = json!(1);
    }
    voom_control_plane::workflow::WorkflowTicketPayload::new_for_test(
        "media-workflow",
        "media-plan",
        "media-node",
        "media-branch",
        operation,
        rendered,
    )
    .to_ticket_payload()
    .unwrap()
}

#[tokio::test]
async fn a_check_hands_both_files_to_the_worker() {
    let root = TempDir::new().unwrap();
    let finished = write_source(&root);
    let original = root.path().join("original.mkv");
    std::fs::write(&original, b"original").unwrap();
    let worker = ScriptedMediaWorker::new(Box::new(|request| {
        let result = json!({"problems": ["short"], "original": null, "finished": null});
        result_frame(request.lease_id, result)
    }));

    let outcome = run_operation(
        &root,
        worker.clone(),
        registry_with(None),
        "check_finished_file",
        check_payload("original.mkv"),
    )
    .await;

    let super::LeaseOutcome::Complete(result) = outcome else {
        unreachable!("{outcome:?}");
    };
    assert_eq!(result["problems"], json!(["short"]));
    let requests = recorded_requests(&worker).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, OperationKind::CheckFinishedFile);
    let same = |field: &str, path: &std::path::Path| {
        let given = requests[0].1[field].as_str().unwrap().to_owned();
        assert_eq!(
            std::fs::canonicalize(given).unwrap(),
            std::fs::canonicalize(path).unwrap()
        );
    };
    same("finished_path", &finished);
    same("original_path", &original);
    assert_eq!(requests[0].1["film_rebuilt"], true);
}

#[tokio::test]
async fn a_check_whose_original_is_outside_the_root_reaches_no_worker() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    let outside = TempDir::new().unwrap();
    std::fs::write(outside.path().join("original.mkv"), b"original").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
    let worker = ScriptedMediaWorker::new(Box::new(|_| unreachable!("no dispatch expected")));

    let outcome = run_operation(
        &root,
        worker.clone(),
        registry_with(None),
        "check_finished_file",
        check_payload("link/original.mkv"),
    )
    .await;

    assert!(matches!(outcome, super::LeaseOutcome::Failure(_, _, _)));
    assert!(recorded_requests(&worker).await.is_empty());
}

fn scores() -> JsonValue {
    json!({"scores": [{"scorer": "acme.faces", "version": "1", "values": {"found": 700}}]})
}

#[tokio::test]
async fn a_scorer_gets_both_files_and_what_was_changed_on_purpose() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    std::fs::create_dir(root.path().join(".voom-held")).unwrap();
    std::fs::write(root.path().join(".voom-held/original.mkv"), b"original").unwrap();
    let worker =
        ScriptedMediaWorker::new(Box::new(|request| result_frame(request.lease_id, scores())));

    let outcome = run_operation(
        &root,
        worker.clone(),
        registry_with(None),
        "score_quality",
        score_payload(".voom-held/original.mkv"),
    )
    .await;

    let super::LeaseOutcome::Complete(result) = outcome else {
        unreachable!("{outcome:?}");
    };
    assert_eq!(result["scores"], scores()["scores"]);
    let requests = recorded_requests(&worker).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, OperationKind::ScoreQuality);
    let sent = &requests[0].1;
    assert_eq!(sent["scorers"], json!(["acme.faces"]));
    assert_eq!(sent["changes"]["deinterlace"], "auto");
    let original = sent["original_path"].as_str().unwrap();
    assert!(original.ends_with(".voom-held/original.mkv"), "{original}");
}

#[tokio::test]
async fn scores_of_a_file_that_is_not_the_recorded_one_are_refused() {
    for (changed, during) in [
        ("original.mkv", false),
        ("original.mkv", true),
        ("media/source.mkv", true),
    ] {
        let root = TempDir::new().unwrap();
        write_source(&root);
        std::fs::write(root.path().join("original.mkv"), b"original").unwrap();
        let path = root.path().join(changed);
        if !during {
            std::fs::write(&path, b"0riginal").unwrap();
        }
        let worker = ScriptedMediaWorker::new(Box::new(move |request| {
            assert!(during, "the worker must not start");
            std::fs::write(&path, b"changed").unwrap();
            result_frame(request.lease_id, scores())
        }));

        let outcome = run_operation(
            &root,
            worker.clone(),
            registry_with(None),
            "score_quality",
            score_payload("original.mkv"),
        )
        .await;

        assert!(
            matches!(outcome, super::LeaseOutcome::Failure(_, _, _)),
            "{changed} {during}: {outcome:?}"
        );
        let started = recorded_requests(&worker).await.len();
        assert_eq!(started, usize::from(during));
    }
}

fn pictures_payload() -> JsonValue {
    let source =
        |locator: &str| json!({"storage_root_id": 1, "provider_relative_locator": locator});
    let mut payload = score_payload("original.mkv");
    payload["operation"] = json!("take_pictures");
    payload["rendered_payload"]["media_dispatch"] = json!({
        "operation": "take_pictures",
        "schema": voom_core::PROTOCOL_VERSION,
        "source": source("media/source.mkv"),
        "source_bytes": SOURCE_BYTES.len(),
        "original": source("original.mkv"),
        "original_bytes": b"original".len(),
        "changes": {"deinterlace": "auto", "new_size": null},
        "at_ms": 6000,
    });
    payload
}

fn pictures() -> JsonValue {
    json!({"original": "/9j/", "converted": "/9j/"})
}

#[tokio::test]
async fn pictures_come_from_both_files() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    // Only the size is compared: reading a film whole takes far longer than its pictures.
    std::fs::write(root.path().join("original.mkv"), b"0riginal").unwrap();
    let worker = ScriptedMediaWorker::new(Box::new(|request| {
        result_frame(request.lease_id, pictures())
    }));

    let outcome = run_operation(
        &root,
        worker.clone(),
        registry_with(None),
        "take_pictures",
        pictures_payload(),
    )
    .await;

    let super::LeaseOutcome::Complete(result) = outcome else {
        unreachable!("{outcome:?}");
    };
    assert_eq!(result["original"], "/9j/");
    assert_eq!(result["artifact_access"]["validated"], true);
    let requests = recorded_requests(&worker).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, OperationKind::TakePictures);
    let sent = &requests[0].1;
    assert_eq!(sent["at_ms"], 6000);
    assert_eq!(sent["changes"]["deinterlace"], "auto");
    for (field, end) in [
        ("converted_path", "media/source.mkv"),
        ("original_path", "original.mkv"),
    ] {
        assert!(sent[field].as_str().unwrap().ends_with(end), "{sent}");
    }
}

#[tokio::test]
async fn pictures_of_a_file_with_another_size_are_refused() {
    for changed in ["original.mkv", "media/source.mkv"] {
        for during in [false, true] {
            let root = TempDir::new().unwrap();
            write_source(&root);
            std::fs::write(root.path().join("original.mkv"), b"original").unwrap();
            let path = root.path().join(changed);
            if !during {
                std::fs::write(&path, b"longer than each of them was").unwrap();
            }
            let worker = ScriptedMediaWorker::new(Box::new(move |request| {
                assert!(during, "the worker must not start");
                std::fs::write(&path, b"longer than each of them was").unwrap();
                result_frame(request.lease_id, pictures())
            }));

            let outcome = run_operation(
                &root,
                worker.clone(),
                registry_with(None),
                "take_pictures",
                pictures_payload(),
            )
            .await;

            assert!(
                matches!(&outcome, super::LeaseOutcome::Failure(
                    FailureClass::ArtifactUnavailable, reason, _) if reason.contains("has 28 bytes")),
                "{changed} {during}: {outcome:?}"
            );
            assert_eq!(recorded_requests(&worker).await.len(), usize::from(during));
        }
    }
}

#[tokio::test]
async fn pictures_that_are_none_are_refused() {
    let root = TempDir::new().unwrap();
    write_source(&root);
    std::fs::write(root.path().join("original.mkv"), b"original").unwrap();
    let worker = ScriptedMediaWorker::new(Box::new(|request| {
        result_frame(
            request.lease_id,
            json!({"original": "/9j/", "converted": "PHN2Zz4="}),
        )
    }));
    let outcome = run_operation(
        &root,
        worker,
        registry_with(None),
        "take_pictures",
        pictures_payload(),
    )
    .await;
    assert!(
        matches!(&outcome, super::LeaseOutcome::Failure(
            FailureClass::MalformedWorkerResult, reason, _) if reason.contains("no JPEG file")),
        "{outcome:?}"
    );
}
