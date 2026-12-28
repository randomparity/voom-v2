use std::sync::Arc;
use std::time::Duration;

use super::control_plane::classify_control_plane_error;
use super::coordinator::CoordinatorContext;
use super::heartbeat::{lease_heartbeat_loop, lease_heartbeat_request};
use super::schedule::{duration_millis_u32, duration_seconds_i64, new_key};
use super::shutdown::{LeaseCancellation, RuntimeFatal, ShutdownKind};
use crate::client::{
    AcquireOutcome, AcquireRequest, CompleteRequest, FailRequest, LeaseDispatch, RetryRequest,
    production_request_budget,
};
use crate::config::WorkerConfig;
use crate::tool_runs::ToolRunScope;
use rand::rngs::StdRng;
use serde_json::{Value as JsonValue, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::Instant;
use voom_core::{FailureClass, OperationKind, VoomError};
use voom_worker_protocol::{
    ClientHandle, NdjsonOutcome, OperationRequest, ProgressFrame, ProtocolError, WorkerCredentials,
};

pub(super) const VALIDATION_ATTEMPTS: u32 = 3;

pub(super) enum Acquired {
    Idle,
    Lease(Box<HeldLeaseGuard>),
    Terminal,
}

/// Holds one worker permit until the lease reaches acknowledged terminal state.
#[derive(Debug)]
pub struct HeldLeaseGuard {
    pub(super) dispatch: LeaseDispatch,
    pub(super) _permit: OwnedSemaphorePermit,
}

pub(super) async fn acquire_one(
    context: &CoordinatorContext,
    permits: Arc<Semaphore>,
) -> Result<Acquired, RuntimeFatal> {
    let permit = permits
        .acquire_owned()
        .await
        .map_err(|_| RuntimeFatal::Internal("worker permit semaphore closed".to_owned()))?;
    let request = RetryRequest::new(
        new_key("acquire"),
        &AcquireRequest {
            node_id: context.node_id,
            worker_id: context.worker_id(),
            incarnation_id: context.incarnation_id,
            lease_ttl_seconds: duration_seconds_i64(context.lease_ttl),
        },
    )
    .map_err(RuntimeFatal::ControlPlane)?;
    let outcome = context
        .client
        .acquire(&request)
        .await
        .map_err(classify_control_plane_error)?;
    let AcquireOutcome::Leased(dispatch) = outcome else {
        return Ok(Acquired::Idle);
    };
    if dispatch.worker_id != context.worker_id() {
        return Err(RuntimeFatal::Internal(format!(
            "acquire returned worker {:?} for requested {:?}",
            dispatch.worker_id,
            context.worker_id()
        )));
    }
    match validate_lease(context, &dispatch).await? {
        ValidationOutcome::Fresh => Ok(Acquired::Lease(Box::new(HeldLeaseGuard {
            dispatch,
            _permit: permit,
        }))),
        ValidationOutcome::Terminal => Ok(Acquired::Terminal),
    }
}

pub(super) enum ValidationOutcome {
    Fresh,
    Terminal,
}

pub(super) async fn validate_lease(
    context: &CoordinatorContext,
    dispatch: &LeaseDispatch,
) -> Result<ValidationOutcome, RuntimeFatal> {
    let granted_ttl = granted_lease_ttl(dispatch.lease_ttl_seconds);
    let freshness = granted_ttl / 2;
    for _ in 0..VALIDATION_ATTEMPTS {
        let started = Instant::now();
        let request = lease_heartbeat_request(context, new_key("validate"), granted_ttl)
            .map_err(RuntimeFatal::ControlPlane)?;
        let result = tokio::time::timeout(
            freshness,
            context.client.lease_heartbeat(dispatch.lease_id, &request),
        )
        .await;
        match result {
            Ok(Ok(_)) if is_validation_fresh(started.elapsed(), granted_ttl) => {
                return Ok(ValidationOutcome::Fresh);
            }
            Ok(Ok(_)) | Err(_) => {}
            Ok(Err(VoomError::Conflict(_) | VoomError::NotFound(_))) => {
                return Ok(ValidationOutcome::Terminal);
            }
            Ok(Err(error)) => return Err(classify_control_plane_error(error)),
        }
    }
    // Every attempt either timed out or came back too stale to trust. Give the lease back
    // rather than renewing it forever while holding a worker permit.
    Ok(ValidationOutcome::Terminal)
}

pub(super) async fn run_lease(
    lease: HeldLeaseGuard,
    child: Arc<dyn ClientHandle>,
    credentials: WorkerCredentials,
    context: CoordinatorContext,
    mut worker_cancel: watch::Receiver<LeaseCancellation>,
    mut shutdown: watch::Receiver<ShutdownKind>,
    schedule_rng: StdRng,
) {
    let lease_id = lease.dispatch.lease_id;
    let (heartbeat_stop_tx, heartbeat_stop_rx) = watch::channel(false);
    let (lease_fence_tx, mut lease_fence_rx) = mpsc::channel(1);
    let heartbeat_context = context.clone();
    let heartbeat = tokio::spawn(async move {
        lease_heartbeat_loop(
            heartbeat_context,
            lease_id,
            lease.dispatch.heartbeat_after_seconds,
            lease.dispatch.lease_ttl_seconds,
            heartbeat_stop_rx,
            lease_fence_tx,
            schedule_rng,
        )
        .await;
    });

    let outcome = tokio::select! {
        outcome = dispatch_outcome(&lease.dispatch, Arc::clone(&child), &credentials, &context) => outcome,
        changed = worker_cancel.changed() => cancellation_outcome(&changed, *worker_cancel.borrow()),
        changed = shutdown.changed() => shutdown_outcome(&changed, *shutdown.borrow()),
        Some(()) = lease_fence_rx.recv() => LeaseOutcome::Fenced,
    };
    if matches!(&outcome, LeaseOutcome::Failure(..)) {
        // No completion was sent, so no commit names the output. Remove it while
        // the lease is still held: after the report a retry may use the same path.
        crate::media::remove_worker_outputs(&lease.dispatch, &context.storage_roots).await;
    }
    let settled = if matches!(&outcome, LeaseOutcome::Complete(_)) {
        tokio::select! {
            result = settle_lease(&context, &lease.dispatch, outcome) => result,
            changed = worker_cancel.changed() => {
                let cancellation = *worker_cancel.borrow();
                settle_lease(&context, &lease.dispatch, cancellation_outcome(&changed, cancellation)).await
            },
            changed = shutdown.changed() => {
                let kind = *shutdown.borrow();
                settle_lease(&context, &lease.dispatch, shutdown_outcome(&changed, kind)).await
            },
            Some(()) = lease_fence_rx.recv() => settle_lease(&context, &lease.dispatch, LeaseOutcome::Fenced).await,
        }
    } else {
        settle_lease(&context, &lease.dispatch, outcome).await
    };
    let _ = heartbeat_stop_tx.send(true);
    heartbeat.abort();
    match settled {
        Ok(Settlement::Completed) => {
            crate::media::remove_worker_outputs(&lease.dispatch, &context.storage_roots).await;
        }
        Ok(Settlement::Ended) => {}
        Err(error) => {
            let _ = context.fatal_tx.send(error);
        }
    }
}

/// Routes one leased operation: `scan_library` drives the durable scan-session
/// pump against the shared child-endpoint registry; byte-touching media
/// operations run through the node-local media executor (ADR 0075 design C3);
/// everything else keeps the plain single-child dispatch.
pub(super) async fn dispatch_outcome(
    dispatch: &LeaseDispatch,
    child: Arc<dyn ClientHandle>,
    credentials: &WorkerCredentials,
    context: &CoordinatorContext,
) -> LeaseOutcome {
    if dispatch.operation == OperationKind::ScanLibrary.as_str() {
        return scan_library_outcome(dispatch, child, credentials, context).await;
    }
    if crate::media::is_media_dispatch_operation(&dispatch.operation) {
        return crate::media::media_outcome(
            dispatch,
            child,
            credentials,
            context,
            &context.storage_roots,
            &context.endpoints,
        )
        .await;
    }
    dispatch_to_child(dispatch, child.as_ref(), credentials, context).await
}

pub(super) async fn scan_library_outcome(
    dispatch: &LeaseDispatch,
    child: Arc<dyn ClientHandle>,
    credentials: &WorkerCredentials,
    context: &CoordinatorContext,
) -> LeaseOutcome {
    let Some(scan_client) = context.scan_client.as_deref() else {
        return LeaseOutcome::Failure(
            FailureClass::MalformedWorkerResult,
            "scan_library lease dispatched without an HTTP control-plane transport".to_owned(),
            json!({}),
        );
    };
    crate::scan_session::pump_scan_session(
        dispatch,
        child,
        credentials,
        &context.endpoints,
        scan_client,
        &crate::scan_session::ScanPumpContext {
            node_id: context.node_id.0,
            incarnation_id: context.incarnation_id,
            lease_id: dispatch.lease_id,
            lease_ttl_ms: duration_millis_u32(context.lease_ttl),
            progress_timeout: context.progress_timeout,
            storage_roots: context.storage_roots.clone(),
            probe_hash_reuse: context.probe_hash_reuse,
            tool_runs: context.tool_runs.clone(),
        },
    )
    .await
}

pub(super) async fn dispatch_to_child(
    dispatch: &LeaseDispatch,
    child: &dyn ClientHandle,
    credentials: &WorkerCredentials,
    context: &CoordinatorContext,
) -> LeaseOutcome {
    let Some(operation) = OperationKind::from_wire(&dispatch.operation) else {
        return LeaseOutcome::Failure(
            FailureClass::MalformedWorkerResult,
            format!("unknown operation {:?}", dispatch.operation),
            json!({}),
        );
    };
    let payload = match augment_payload(dispatch, &context.worker) {
        Ok(payload) => payload,
        Err(message) => {
            return LeaseOutcome::Failure(FailureClass::MalformedWorkerResult, message, json!({}));
        }
    };
    let request = OperationRequest {
        operation,
        lease_id: dispatch.lease_id,
        payload,
        heartbeat_deadline_ms: duration_millis_u32(context.lease_ttl),
        progress_idle_deadline_ms: duration_millis_u32(context.progress_timeout),
    };
    let stream = match open_worker_stream(dispatch, child, credentials, context, request).await {
        Ok(stream) => stream,
        Err(outcome) => return outcome,
    };
    let tool_runs = context
        .tool_runs
        .clone()
        .scope(credentials.worker_id, Some(dispatch.lease_id));
    consume_progress_stream(stream, context.progress_timeout, &tool_runs).await
}

pub(crate) async fn open_worker_stream(
    dispatch: &LeaseDispatch,
    child: &dyn ClientHandle,
    credentials: &WorkerCredentials,
    context: &CoordinatorContext,
    request: OperationRequest,
) -> Result<voom_worker_protocol::NdjsonStream, LeaseOutcome> {
    let key = voom_worker_protocol::owner_dispatch_idempotency_key(
        context.incarnation_id,
        dispatch.lease_id,
    );
    open_worker_stream_with_key(&key, child, credentials, context, request).await
}

pub(crate) async fn open_worker_stream_with_key(
    idempotency_key: &str,
    child: &dyn ClientHandle,
    credentials: &WorkerCredentials,
    context: &CoordinatorContext,
    request: OperationRequest,
) -> Result<voom_worker_protocol::NdjsonStream, LeaseOutcome> {
    let dispatch_stream = tokio::time::timeout(
        context.progress_timeout,
        child.dispatch(credentials, idempotency_key, request),
    )
    .await;
    match dispatch_stream {
        Ok(Ok(stream)) => Ok(stream.frames),
        Ok(Err(error)) => Err(LeaseOutcome::Failure(
            stream_failure_class(&error),
            format!("worker dispatch failed: {error}"),
            json!({}),
        )),
        Err(_) => Err(progress_timeout_outcome(context.progress_timeout)),
    }
}

/// A worker that went away crashed, one that never answered timed out, and one that answered
/// against the protocol sent a bad result.
pub(crate) const fn stream_failure_class(error: &ProtocolError) -> FailureClass {
    match error {
        ProtocolError::ConnectionLost { .. } => FailureClass::WorkerCrash,
        ProtocolError::Timeout { .. } => FailureClass::WorkerTimeout,
        _ => FailureClass::MalformedWorkerResult,
    }
}

pub(crate) async fn consume_progress_stream(
    mut stream: voom_worker_protocol::NdjsonStream,
    progress_timeout: Duration,
    tool_runs: &ToolRunScope,
) -> LeaseOutcome {
    loop {
        let frame = tokio::time::timeout(progress_timeout, stream.next_frame()).await;
        match frame {
            Err(_) => return progress_timeout_outcome(progress_timeout),
            Ok(Err(error)) => {
                return LeaseOutcome::Failure(
                    stream_failure_class(&error),
                    format!("worker progress stream failed: {error}"),
                    json!({}),
                );
            }
            Ok(Ok(NdjsonOutcome::StreamEnd)) => {
                return LeaseOutcome::Failure(
                    FailureClass::WorkerCrash,
                    "worker progress stream ended before a terminal frame".to_owned(),
                    json!({}),
                );
            }
            Ok(Ok(NdjsonOutcome::Frame(ProgressFrame::Progress { .. }))) => {}
            Ok(Ok(NdjsonOutcome::Frame(ProgressFrame::ToolRun { report, .. }))) => {
                tool_runs.report(report);
            }
            Ok(Ok(NdjsonOutcome::Frame(_))) => {
                return LeaseOutcome::Failure(
                    FailureClass::MalformedWorkerResult,
                    "worker emitted a terminal frame as non-terminal progress".to_owned(),
                    json!({}),
                );
            }
            Ok(Ok(NdjsonOutcome::Terminated(ProgressFrame::Result { payload, .. }))) => {
                if payload.is_object() {
                    return LeaseOutcome::Complete(payload);
                }
                return LeaseOutcome::Failure(
                    FailureClass::MalformedWorkerResult,
                    "worker result payload must be an object".to_owned(),
                    json!({"payload": payload}),
                );
            }
            Ok(Ok(NdjsonOutcome::Terminated(ProgressFrame::Error {
                class,
                message,
                payload,
                ..
            }))) => {
                return LeaseOutcome::Failure(class, message, payload.unwrap_or_else(|| json!({})));
            }
            Ok(Ok(NdjsonOutcome::Terminated(
                ProgressFrame::Progress { .. } | ProgressFrame::ToolRun { .. },
            ))) => {
                return LeaseOutcome::Failure(
                    FailureClass::MalformedWorkerResult,
                    "worker terminated with a progress frame".to_owned(),
                    json!({}),
                );
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum LeaseOutcome {
    Complete(JsonValue),
    Failure(FailureClass, String, JsonValue),
    Fenced,
}

/// How the control plane answered a lease's terminal report.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Settlement {
    /// It accepted the completion. For a workflow media mutation this answer is
    /// sent only after the commit of every output is recorded.
    Completed,
    /// The lease ended any other way, or its result is unknown.
    Ended,
}

pub(super) async fn settle_lease(
    context: &CoordinatorContext,
    dispatch: &LeaseDispatch,
    outcome: LeaseOutcome,
) -> Result<Settlement, RuntimeFatal> {
    if !matches!(outcome, LeaseOutcome::Fenced) {
        // A completion is refused while the control plane has no record of the encode.
        context.tool_runs.flush(production_request_budget()).await;
    }
    match outcome {
        LeaseOutcome::Complete(result) => {
            let request = RetryRequest::new(
                new_key("complete"),
                &CompleteRequest {
                    node_id: context.node_id,
                    worker_id: context.worker_id(),
                    incarnation_id: context.incarnation_id,
                    result,
                },
            )
            .map_err(RuntimeFatal::ControlPlane)?;
            match context.client.complete(dispatch.lease_id, &request).await {
                Ok(_) => Ok(Settlement::Completed),
                Err(VoomError::NotFound(_)) => Ok(Settlement::Ended),
                Err(VoomError::Conflict(message)) => {
                    settle_failure(
                        context,
                        dispatch,
                        FailureClass::MalformedWorkerResult,
                        format!("control plane rejected the worker completion: {message}"),
                        json!({"complete_rejection": message}),
                    )
                    .await
                }
                Err(error) => Err(classify_control_plane_error(error)),
            }
        }
        LeaseOutcome::Failure(class, reason, evidence) => {
            settle_failure(context, dispatch, class, reason, evidence).await
        }
        LeaseOutcome::Fenced => {
            tracing::warn!(
                event = "lease_local_fence",
                lease_id = %dispatch.lease_id,
                ticket_id = %dispatch.ticket_id,
                recovery_pending = true,
                "lease fenced locally; remote recovery pending"
            );
            Ok(Settlement::Ended)
        }
    }
}

pub(super) async fn settle_failure(
    context: &CoordinatorContext,
    dispatch: &LeaseDispatch,
    class: FailureClass,
    reason: String,
    evidence: JsonValue,
) -> Result<Settlement, RuntimeFatal> {
    let request = RetryRequest::new(
        new_key("fail"),
        &FailRequest {
            node_id: context.node_id,
            worker_id: context.worker_id(),
            incarnation_id: context.incarnation_id,
            reason,
            class,
            evidence,
        },
    )
    .map_err(RuntimeFatal::ControlPlane)?;
    let result = context
        .client
        .fail(dispatch.lease_id, &request)
        .await
        .map(|_| ());
    match result {
        Ok(()) | Err(VoomError::Conflict(_) | VoomError::NotFound(_)) => Ok(Settlement::Ended),
        Err(error) => Err(classify_control_plane_error(error)),
    }
}

pub(super) fn cancellation_outcome(
    changed: &Result<(), watch::error::RecvError>,
    cancellation: LeaseCancellation,
) -> LeaseOutcome {
    if changed.is_err() || cancellation == LeaseCancellation::Fenced {
        LeaseOutcome::Fenced
    } else {
        match cancellation {
            LeaseCancellation::Crash => LeaseOutcome::Failure(
                FailureClass::WorkerCrash,
                "child process exited while the lease was held".to_owned(),
                json!({}),
            ),
            LeaseCancellation::User => LeaseOutcome::Failure(
                FailureClass::UserCancellation,
                "node-agent shutdown cancelled the lease".to_owned(),
                json!({}),
            ),
            LeaseCancellation::Running | LeaseCancellation::Fenced => LeaseOutcome::Fenced,
        }
    }
}

pub(super) fn shutdown_outcome(
    changed: &Result<(), watch::error::RecvError>,
    shutdown: ShutdownKind,
) -> LeaseOutcome {
    if changed.is_ok() && shutdown == ShutdownKind::User {
        LeaseOutcome::Failure(
            FailureClass::UserCancellation,
            "node-agent shutdown cancelled the lease".to_owned(),
            json!({}),
        )
    } else {
        LeaseOutcome::Fenced
    }
}

pub(super) fn progress_timeout_outcome(timeout: Duration) -> LeaseOutcome {
    LeaseOutcome::Failure(
        FailureClass::ProgressTimeout,
        format!("worker emitted no valid progress for {timeout:?}"),
        json!({}),
    )
}

pub(super) fn augment_payload(
    dispatch: &LeaseDispatch,
    worker: &WorkerConfig,
) -> Result<JsonValue, String> {
    let JsonValue::Object(mut payload) = dispatch.dispatch_payload.clone() else {
        return Err("dispatch payload must be an object".to_owned());
    };
    payload.insert(
        "artifact_access_plan".to_owned(),
        serde_json::to_value(&dispatch.artifact_access_plan)
            .map_err(|error| format!("encode artifact access plan: {error}"))?,
    );
    payload.insert(
        "advertised_artifact_access".to_owned(),
        serde_json::to_value(&worker.artifact_access)
            .map_err(|error| format!("encode advertised artifact access: {error}"))?,
    );
    Ok(JsonValue::Object(payload))
}

pub(super) fn is_validation_fresh(elapsed: Duration, ttl: Duration) -> bool {
    elapsed < ttl / 2
}

pub(super) fn granted_lease_ttl(lease_ttl_seconds: i64) -> Duration {
    Duration::from_secs(u64::try_from(lease_ttl_seconds).unwrap_or(1).max(1))
}

#[cfg(test)]
#[path = "lease_test.rs"]
mod tests;
