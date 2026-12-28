use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use super::control_plane::ControlPlaneApi;
use super::fixtures_test_support::{
    DispatchDropGuard, access_plan, idle, incarnation, lease_heartbeat_outcome,
};
use crate::client::{
    AcquireOutcome, AcquireRequest, ActivateOutcome, ActivateRequest, ActivatedWorker,
    CommitApplyingOutcome, CommitApplyingRequest, CommitAuthorizeOutcome, CommitAuthorizeRequest,
    CommitCompleteOutcome, CommitCompleteRequest, CommitOpenOutcome, CommitOpenRequest,
    CommitOutcomeRequest, CommitReceiptOutcome, CompleteOutcome, CompleteRequest,
    DeactivateOutcome, DeactivateRequest, FailOutcome, FailRequest, LeaseDispatch,
    LeaseHeartbeatOutcome, LeaseHeartbeatRequest, NodeHeartbeatOutcome, NodeHeartbeatRequest,
    RetryRequest, WorkerReadinessOutcome, WorkerReadinessRequest,
};
use async_trait::async_trait;
use serde_json::Value as JsonValue;
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncWriteExt};
use tokio::sync::{Mutex, Notify};
use voom_core::ids::{ArtifactCommitIntentId, ArtifactCommitRecordId};
use voom_core::{
    FailureClass, LeaseId, NodeId, NodeIncarnationEndReason, NodeIncarnationStatus, TicketId,
    VoomError, WorkerId, WorkerReadiness,
};
use voom_worker_protocol::{
    ClientHandle, DispatchStream, HandshakeResponse, NdjsonReader, OperationRequest,
    OperationResponse, ProgressFrame, ProtocolError, WorkerCredentials, WorkerIdentityResponse,
};

#[derive(Debug, Clone)]
pub(super) enum HeartbeatAction {
    Success,
    Delay(Duration),
    /// Never resolves, standing in for the client's unbounded retry against an
    /// unreachable control plane.
    Hang,
    Conflict,
}

#[derive(Debug, Clone)]
pub(super) enum AcquireMode {
    Idle,
    Lease(Box<LeaseDispatch>),
    Leases(Arc<StdMutex<VecDeque<LeaseDispatch>>>),
    GatedIdle(Arc<Notify>),
    Conflict,
}

#[derive(Debug)]
pub(super) struct FakeControlPlane {
    pub(super) node_heartbeats: AtomicUsize,
    pub(super) lease_heartbeats: AtomicUsize,
    pub(super) lease_heartbeat_started: Notify,
    pub(super) heartbeat_actions: Mutex<VecDeque<HeartbeatAction>>,
    pub(super) heartbeat_keys: Mutex<Vec<String>>,
    pub(super) heartbeat_ttls: Mutex<Vec<i64>>,
    pub(super) acquire_mode: Mutex<AcquireMode>,
    pub(super) acquire_started: AtomicUsize,
    pub(super) active_acquires: AtomicUsize,
    pub(super) max_active_acquires: AtomicUsize,
    pub(super) acquire_notify: Notify,
    pub(super) failures: Mutex<Vec<FailureClass>>,
    pub(super) failure_reasons: Mutex<Vec<String>>,
    pub(super) fail_gate: Mutex<Option<Arc<Notify>>>,
    pub(super) fail_started: Notify,
    pub(super) fail_started_count: AtomicUsize,
    pub(super) node_heartbeat_hangs: AtomicBool,
    pub(super) activate_gate: Mutex<Option<Arc<Notify>>>,
    pub(super) activate_started: Notify,
    pub(super) activate_started_count: AtomicUsize,
    pub(super) activation_bodies: Mutex<Vec<JsonValue>>,
    pub(super) deactivate_gate: Mutex<Option<Arc<Notify>>>,
    pub(super) deactivate_started: Notify,
    pub(super) deactivate_started_count: AtomicUsize,
    pub(super) readiness_gate: Mutex<Option<Arc<Notify>>>,
    pub(super) readiness_started: Notify,
    pub(super) readiness_started_count: AtomicUsize,
    pub(super) complete_calls: AtomicUsize,
    pub(super) complete_gate: Mutex<Option<Arc<Notify>>>,
    pub(super) complete_started: Notify,
    pub(super) reject_complete: AtomicBool,
    pub(super) lose_lease_on_complete: AtomicBool,
    pub(super) events: Mutex<Vec<String>>,
    pub(super) ignore_tool_runs: AtomicBool,
    pub(super) tool_runs: Mutex<Vec<voom_worker_protocol::NodeToolRun>>,
}

impl Default for FakeControlPlane {
    fn default() -> Self {
        Self {
            node_heartbeats: AtomicUsize::new(0),
            lease_heartbeats: AtomicUsize::new(0),
            lease_heartbeat_started: Notify::new(),
            heartbeat_actions: Mutex::new(VecDeque::new()),
            heartbeat_keys: Mutex::new(Vec::new()),
            heartbeat_ttls: Mutex::new(Vec::new()),
            acquire_mode: Mutex::new(AcquireMode::Idle),
            acquire_started: AtomicUsize::new(0),
            active_acquires: AtomicUsize::new(0),
            max_active_acquires: AtomicUsize::new(0),
            acquire_notify: Notify::new(),
            failures: Mutex::new(Vec::new()),
            failure_reasons: Mutex::new(Vec::new()),
            fail_gate: Mutex::new(None),
            fail_started: Notify::new(),
            fail_started_count: AtomicUsize::new(0),
            node_heartbeat_hangs: AtomicBool::new(false),
            activate_gate: Mutex::new(None),
            activate_started: Notify::new(),
            activate_started_count: AtomicUsize::new(0),
            activation_bodies: Mutex::new(Vec::new()),
            deactivate_gate: Mutex::new(None),
            deactivate_started: Notify::new(),
            deactivate_started_count: AtomicUsize::new(0),
            readiness_gate: Mutex::new(None),
            readiness_started: Notify::new(),
            readiness_started_count: AtomicUsize::new(0),
            complete_calls: AtomicUsize::new(0),
            complete_gate: Mutex::new(None),
            complete_started: Notify::new(),
            reject_complete: AtomicBool::new(false),
            lose_lease_on_complete: AtomicBool::new(false),
            events: Mutex::new(Vec::new()),
            ignore_tool_runs: AtomicBool::new(false),
            tool_runs: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl crate::tool_runs::ToolRunReceiver for FakeControlPlane {
    async fn record_tool_runs(
        &self,
        request: &RetryRequest<voom_worker_protocol::ToolRunBatch>,
    ) -> Result<voom_worker_protocol::ToolRunBatchOutcome, VoomError> {
        if self.ignore_tool_runs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let batch: voom_worker_protocol::ToolRunBatch =
            serde_json::from_slice(request.body()).unwrap();
        let recorded = batch.runs.len();
        // Slow enough that a completion which does not wait for it comes first.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        self.tool_runs.lock().await.extend(batch.runs);
        Ok(voom_worker_protocol::ToolRunBatchOutcome { recorded })
    }
}

#[async_trait]
impl ControlPlaneApi for FakeControlPlane {
    async fn activate(
        &self,
        node_id: NodeId,
        request: &RetryRequest<ActivateRequest>,
    ) -> Result<ActivateOutcome, VoomError> {
        self.activate_started_count.fetch_add(1, Ordering::SeqCst);
        self.activate_started.notify_waiters();
        if let Some(gate) = self.activate_gate.lock().await.clone() {
            gate.notified().await;
        }
        let body: JsonValue = serde_json::from_slice(request.body()).unwrap();
        let incarnation_id = body["incarnation_id"].as_str().unwrap().parse().unwrap();
        self.activation_bodies.lock().await.push(body.clone());
        Ok(ActivateOutcome {
            node_id,
            node_epoch: 1,
            incarnation_id,
            heartbeat_ttl_seconds: 6,
            workers: (14..)
                .zip(body["workers"].as_array().unwrap())
                .map(|(id, worker)| ActivatedWorker {
                    logical_name: worker["logical_name"].as_str().unwrap().to_owned(),
                    worker_id: WorkerId(id),
                    worker_epoch: 1,
                })
                .collect(),
        })
    }

    async fn worker_readiness(
        &self,
        node_id: NodeId,
        worker_id: WorkerId,
        request: &RetryRequest<WorkerReadinessRequest>,
    ) -> Result<WorkerReadinessOutcome, VoomError> {
        self.readiness_started_count.fetch_add(1, Ordering::SeqCst);
        self.readiness_started.notify_waiters();
        if let Some(gate) = self.readiness_gate.lock().await.clone() {
            gate.notified().await;
        }
        let body: JsonValue = serde_json::from_slice(request.body()).unwrap();
        let incarnation_id = body["incarnation_id"].as_str().unwrap().parse().unwrap();
        let readiness: WorkerReadiness = serde_json::from_value(body["readiness"].clone()).unwrap();
        self.events.lock().await.push(format!(
            "readiness:{}",
            match readiness {
                WorkerReadiness::Ready => "ready",
                WorkerReadiness::NotReady => "not_ready",
            }
        ));
        Ok(WorkerReadinessOutcome {
            node_id,
            incarnation_id,
            worker_id,
            readiness,
        })
    }

    async fn deactivate(
        &self,
        node_id: NodeId,
        _request: &RetryRequest<DeactivateRequest>,
    ) -> Result<DeactivateOutcome, VoomError> {
        self.deactivate_started_count.fetch_add(1, Ordering::SeqCst);
        self.deactivate_started.notify_waiters();
        if let Some(gate) = self.deactivate_gate.lock().await.clone() {
            gate.notified().await;
        }
        self.events.lock().await.push("deactivate".to_owned());
        Ok(DeactivateOutcome {
            node_id,
            node_epoch: 1,
            incarnation_id: incarnation(),
            status: NodeIncarnationStatus::Retired,
            reason: NodeIncarnationEndReason::GracefulShutdown,
            retired_worker_ids: vec![WorkerId(14)],
        })
    }

    async fn node_heartbeat(
        &self,
        node_id: NodeId,
        _request: &RetryRequest<NodeHeartbeatRequest>,
    ) -> Result<NodeHeartbeatOutcome, VoomError> {
        self.node_heartbeats.fetch_add(1, Ordering::SeqCst);
        if self.node_heartbeat_hangs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(NodeHeartbeatOutcome {
            node_id,
            status: "active".to_owned(),
        })
    }

    async fn acquire(
        &self,
        _request: &RetryRequest<AcquireRequest>,
    ) -> Result<AcquireOutcome, VoomError> {
        let mode = self.acquire_mode.lock().await.clone();
        match mode {
            AcquireMode::Idle => Ok(idle()),
            AcquireMode::Lease(dispatch) => Ok(AcquireOutcome::Leased(*dispatch)),
            AcquireMode::Leases(dispatches) => Ok(dispatches
                .lock()
                .unwrap()
                .pop_front()
                .map_or_else(idle, AcquireOutcome::Leased)),
            AcquireMode::Conflict => Err(VoomError::Conflict("incarnation fenced".to_owned())),
            AcquireMode::GatedIdle(gate) => {
                self.acquire_started.fetch_add(1, Ordering::SeqCst);
                let active = self.active_acquires.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active_acquires.fetch_max(active, Ordering::SeqCst);
                self.acquire_notify.notify_waiters();
                gate.notified().await;
                self.active_acquires.fetch_sub(1, Ordering::SeqCst);
                Ok(idle())
            }
        }
    }

    async fn lease_heartbeat(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<LeaseHeartbeatRequest>,
    ) -> Result<LeaseHeartbeatOutcome, VoomError> {
        self.lease_heartbeats.fetch_add(1, Ordering::SeqCst);
        self.heartbeat_keys
            .lock()
            .await
            .push(request.idempotency_key().to_owned());
        let body: JsonValue = serde_json::from_slice(request.body()).unwrap();
        self.heartbeat_ttls
            .lock()
            .await
            .push(body["lease_ttl_seconds"].as_i64().unwrap());
        self.lease_heartbeat_started.notify_waiters();
        let action = self
            .heartbeat_actions
            .lock()
            .await
            .pop_front()
            .unwrap_or(HeartbeatAction::Success);
        match action {
            HeartbeatAction::Success => Ok(lease_heartbeat_outcome(lease_id)),
            HeartbeatAction::Delay(delay) => {
                tokio::time::sleep(delay).await;
                Ok(lease_heartbeat_outcome(lease_id))
            }
            HeartbeatAction::Hang => std::future::pending().await,
            HeartbeatAction::Conflict => Err(VoomError::Conflict("lease expired".to_owned())),
        }
    }

    async fn complete(
        &self,
        lease_id: LeaseId,
        _request: &RetryRequest<CompleteRequest>,
    ) -> Result<CompleteOutcome, VoomError> {
        self.complete_calls.fetch_add(1, Ordering::SeqCst);
        self.complete_started.notify_waiters();
        if let Some(gate) = self.complete_gate.lock().await.clone() {
            gate.notified().await;
        }
        if self.lose_lease_on_complete.load(Ordering::SeqCst) {
            return Err(VoomError::NotFound("lease".to_owned()));
        }
        if self.reject_complete.load(Ordering::SeqCst) {
            return Err(VoomError::Conflict(
                "remote complete rejected: artifact access validation missing".to_owned(),
            ));
        }
        Ok(CompleteOutcome {
            lease_id,
            ticket_id: TicketId(13),
            worker_id: WorkerId(14),
            artifact_access_plan: access_plan(),
        })
    }

    async fn fail(
        &self,
        lease_id: LeaseId,
        request: &RetryRequest<FailRequest>,
    ) -> Result<FailOutcome, VoomError> {
        let body: JsonValue = serde_json::from_slice(request.body()).unwrap();
        let class = body["class"].as_str().and_then(FailureClass::from_wire_str);
        if let Some(class) = class {
            self.failures.lock().await.push(class);
        }
        if let Some(reason) = body["reason"].as_str() {
            self.failure_reasons.lock().await.push(reason.to_owned());
        }
        self.fail_started_count.fetch_add(1, Ordering::SeqCst);
        self.fail_started.notify_waiters();
        if let Some(gate) = self.fail_gate.lock().await.clone() {
            gate.notified().await;
        }
        self.events.lock().await.push("fail-ack".to_owned());
        Ok(FailOutcome {
            lease_id,
            ticket_id: TicketId(13),
            worker_id: WorkerId(14),
            artifact_access_plan: access_plan(),
        })
    }

    async fn commit_open(
        &self,
        _request: &RetryRequest<CommitOpenRequest>,
    ) -> Result<CommitOpenOutcome, VoomError> {
        Ok(CommitOpenOutcome { intents: vec![] })
    }

    async fn authorize_commit_intent(
        &self,
        intent_id: ArtifactCommitIntentId,
        _request: &RetryRequest<CommitAuthorizeRequest>,
    ) -> Result<CommitAuthorizeOutcome, VoomError> {
        Err(VoomError::NotFound(format!("commit intent {intent_id}")))
    }

    async fn report_commit_applying(
        &self,
        intent_id: ArtifactCommitIntentId,
        _request: &RetryRequest<CommitApplyingRequest>,
    ) -> Result<CommitApplyingOutcome, VoomError> {
        Ok(CommitApplyingOutcome { intent_id })
    }

    async fn report_commit_outcome(
        &self,
        intent_id: ArtifactCommitIntentId,
        _request: &RetryRequest<CommitOutcomeRequest>,
    ) -> Result<CommitReceiptOutcome, VoomError> {
        Ok(CommitReceiptOutcome {
            intent_id,
            kind: "applied".to_owned(),
        })
    }

    async fn complete_commit_intent(
        &self,
        intent_id: ArtifactCommitIntentId,
        _request: &RetryRequest<CommitCompleteRequest>,
    ) -> Result<CommitCompleteOutcome, VoomError> {
        Ok(CommitCompleteOutcome {
            intent_id,
            commit_record_id: ArtifactCommitRecordId(1),
            result_file_version_id: None,
            result_file_location_id: None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum WorkerMode {
    Silent,
    Error,
    PendingDispatch,
}

#[derive(Debug)]
pub(super) struct FakeWorker {
    pub(super) mode: WorkerMode,
    pub(super) dispatches: AtomicUsize,
    pub(super) dispatched: Notify,
    pub(super) dispatch_dropped: AtomicBool,
}

impl FakeWorker {
    pub(super) fn new(mode: WorkerMode) -> Self {
        Self {
            mode,
            dispatches: AtomicUsize::new(0),
            dispatched: Notify::new(),
            dispatch_dropped: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl ClientHandle for FakeWorker {
    async fn handshake(&self, offered: u32) -> Result<HandshakeResponse, ProtocolError> {
        Ok(HandshakeResponse { agreed: offered })
    }

    async fn identity(
        &self,
        credentials: &WorkerCredentials,
    ) -> Result<WorkerIdentityResponse, ProtocolError> {
        Ok(WorkerIdentityResponse {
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
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        self.dispatched.notify_waiters();
        let (mut writer, reader) = tokio::io::duplex(4096);
        match self.mode {
            WorkerMode::PendingDispatch => {
                let _guard = DispatchDropGuard(&self.dispatch_dropped);
                return std::future::pending().await;
            }
            WorkerMode::Silent => {
                tokio::spawn(async move {
                    std::future::pending::<()>().await;
                    drop(writer);
                });
            }
            WorkerMode::Error => {
                tokio::spawn(async move {
                    let frame = ProgressFrame::Error {
                        lease_id: request.lease_id,
                        seq: 0,
                        emitted_at: OffsetDateTime::UNIX_EPOCH,
                        class: FailureClass::WorkerCrash,
                        code: voom_core::ErrorCode::Internal,
                        message: "scripted worker error".to_owned(),
                        payload: None,
                    };
                    let mut bytes = serde_json::to_vec(&frame).unwrap();
                    bytes.push(b'\n');
                    let _ = writer.write_all(&bytes).await;
                });
            }
        }
        let reader: Pin<Box<dyn AsyncRead + Send + Unpin>> = Box::pin(reader);
        Ok(DispatchStream {
            response: OperationResponse {
                lease_id: request.lease_id,
                accepted_at: OffsetDateTime::UNIX_EPOCH,
            },
            frames: NdjsonReader::new(reader, request.lease_id),
        })
    }
}

/// A child client that records the operation request it was handed.
#[derive(Debug)]
pub(super) struct CapturingWorker {
    pub(super) request: Mutex<Option<OperationRequest>>,
    pub(super) key: Mutex<Option<String>>,
}

impl CapturingWorker {
    pub(super) fn new() -> Self {
        Self {
            request: Mutex::new(None),
            key: Mutex::new(None),
        }
    }
}

#[async_trait]
impl ClientHandle for CapturingWorker {
    async fn handshake(&self, offered: u32) -> Result<HandshakeResponse, ProtocolError> {
        Ok(HandshakeResponse { agreed: offered })
    }

    async fn identity(
        &self,
        credentials: &WorkerCredentials,
    ) -> Result<WorkerIdentityResponse, ProtocolError> {
        Ok(WorkerIdentityResponse {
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
    ) -> Result<DispatchStream, ProtocolError> {
        *self.key.lock().await = Some(idempotency_key.to_owned());
        *self.request.lock().await = Some(request.clone());
        let report = voom_worker_protocol::ToolRunReport::Ended(voom_worker_protocol::ToolRunEnd {
            run_id: "captured".to_owned(),
            duration_ms: 1,
            exit_code: Some(0),
            signal: None,
            failure: None,
            log_tail: String::new(),
        });
        let run = voom_worker_protocol::tool_run_frame(request.lease_id, 0, report);
        let result = ProgressFrame::Result {
            lease_id: request.lease_id,
            seq: 1,
            emitted_at: OffsetDateTime::UNIX_EPOCH,
            payload: serde_json::json!({"ok": true, "validated": true}),
        };
        let (mut writer, reader) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            for frame in [run, result] {
                let mut bytes = serde_json::to_vec(&frame).unwrap();
                bytes.push(b'\n');
                let _ = writer.write_all(&bytes).await;
            }
        });
        let reader: Pin<Box<dyn AsyncRead + Send + Unpin>> = Box::pin(reader);
        Ok(DispatchStream {
            response: OperationResponse {
                lease_id: request.lease_id,
                accepted_at: OffsetDateTime::UNIX_EPOCH,
            },
            frames: NdjsonReader::new(reader, request.lease_id),
        })
    }
}
