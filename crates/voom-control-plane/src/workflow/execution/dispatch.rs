use std::pin::Pin;
use std::time::Duration;

#[cfg(test)]
use serde_json::Value;
use tokio::time::Instant;
use voom_core::{FailureClass, LeaseId, TicketId, VoomError, WorkerId};
use voom_store::repo::execution::leases::LeaseState;
use voom_store::repo::execution::tickets::Ticket;
use voom_worker_protocol::{
    DispatchStream, NdjsonOutcome, OperationKind, OperationRequest, ProgressFrame, ProtocolError,
};

#[cfg(test)]
use super::executor::WorkflowChaosOptions;
use super::executor::{WorkflowDispatchOptions, WorkflowStreamOptions, WorkflowTimingOptions};
use super::leases::{
    fail_if_watchdog_elapsed, fail_lease_and_return, fail_lease_with_retry,
    failure_class_for_error, heartbeat_workflow_lease, next_watchdog_deadline,
    release_lease_with_retry,
};
use super::operation_adapters::{TicketDispatchContext, dispatch_control_plane_ticket};
use super::runtime::WorkerRuntime;
use crate::ControlPlane;
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;

#[derive(Debug)]
pub(super) struct DispatchOutcome {
    pub(super) ticket_id: TicketId,
    pub(super) worker_id: WorkerId,
    pub(super) operation: OperationKind,
    pub(super) terminal: DispatchTerminal,
}

#[derive(Debug)]
pub(super) enum DispatchTerminal {
    Success,
    Failure { source: VoomError },
}

pub(super) async fn dispatch_ticket(
    control: ControlPlane,
    worker_id: WorkerId,
    runtime: Option<WorkerRuntime>,
    ticket: Ticket,
    workflow_payload: WorkflowTicketPayload,
    lease_id: LeaseId,
    options: WorkflowDispatchOptions,
) -> DispatchOutcome {
    let operation = workflow_payload.operation;
    let terminal = match dispatch_ticket_inner(
        &control,
        runtime.as_ref(),
        worker_id,
        &ticket,
        &workflow_payload,
        lease_id,
        options,
    )
    .await
    {
        Ok(()) => DispatchTerminal::Success,
        Err(source) => {
            end_held_lease(&control, lease_id, &source).await;
            DispatchTerminal::Failure { source }
        }
    };
    DispatchOutcome {
        ticket_id: ticket.id,
        worker_id,
        operation,
        terminal,
    }
}

/// Fail the lease with the error that ended its dispatch, unless it already ended.
/// Left held, it would run out later and be reported as a worker crash.
async fn end_held_lease(control: &ControlPlane, lease_id: LeaseId, source: &VoomError) {
    let ended = async {
        let lease = control.leases().get(lease_id).await?;
        if lease.is_some_and(|lease| lease.state == LeaseState::Held) {
            fail_lease_with_retry(
                control,
                lease_id,
                source.to_string(),
                failure_class_for_error(source),
            )
            .await?;
        }
        Ok::<(), VoomError>(())
    }
    .await;
    if let Err(error) = ended {
        tracing::warn!(%lease_id, %error, %source, "failed to end the lease of a failed dispatch");
    }
}

async fn dispatch_ticket_inner(
    control: &ControlPlane,
    runtime: Option<&WorkerRuntime>,
    worker_id: WorkerId,
    ticket: &Ticket,
    workflow_payload: &WorkflowTicketPayload,
    lease_id: LeaseId,
    options: WorkflowDispatchOptions,
) -> Result<(), VoomError> {
    #[cfg(test)]
    let mut payload = workflow_payload.rendered_payload.clone();
    #[cfg(not(test))]
    let payload = workflow_payload.rendered_payload.clone();
    #[cfg(test)]
    apply_chaos_payload_override(&mut payload, workflow_payload.operation, &options.chaos)?;
    if let Some(result) = dispatch_control_plane_ticket(TicketDispatchContext {
        control,
        worker_id,
        ticket,
        operation: workflow_payload.operation,
        lease_id,
        payload: &payload,
        options: &options,
    })
    .await
    {
        return result;
    }
    let runtime = runtime
        .ok_or_else(|| VoomError::Config(format!("missing runtime for worker {worker_id}")))?;
    let request = OperationRequest {
        operation: workflow_payload.operation,
        lease_id,
        payload,
        heartbeat_deadline_ms: duration_millis_u32(options.timing.heartbeat_timeout),
        progress_idle_deadline_ms: duration_millis_u32(options.timing.progress_idle_timeout),
    };
    let idempotency_key = format!("ticket-{}-lease-{}", ticket.id.0, lease_id.0);
    let dispatch_timeout = no_response_timeout(&options.timing);
    let dispatch = tokio::time::timeout(
        dispatch_timeout,
        runtime
            .client
            .dispatch(&runtime.credentials, &idempotency_key, request),
    )
    .await
    .map_err(|_| {
        VoomError::WorkerTimeout(format!(
            "dispatch response timeout for lease {lease_id} after {dispatch_timeout:?}"
        ))
    })
    .and_then(|result| result.map_err(|err| map_dispatch_setup_protocol_error(&err)));
    let dispatch = match dispatch {
        Ok(dispatch) => dispatch,
        Err(source) => {
            return fail_lease_and_return(
                control,
                lease_id,
                failure_class_for_error(&source),
                source,
            )
            .await;
        }
    };
    if dispatch.response.lease_id != lease_id {
        return fail_lease_and_return(
            control,
            lease_id,
            FailureClass::MalformedWorkerResult,
            VoomError::MalformedWorkerResult(format!(
                "worker accepted lease {:?} for expected {:?}",
                dispatch.response.lease_id, lease_id
            )),
        )
        .await;
    }
    let stream_options = options.stream_options();
    consume_dispatch_stream(
        control,
        lease_id,
        workflow_payload.operation,
        dispatch,
        stream_options,
    )
    .await
}

pub(super) async fn consume_dispatch_stream(
    control: &ControlPlane,
    lease_id: LeaseId,
    operation: OperationKind,
    mut dispatch: DispatchStream,
    options: WorkflowStreamOptions,
) -> Result<(), VoomError> {
    #[cfg(not(test))]
    let _ = operation;
    let stream_started = Instant::now();
    let mut last_progress = stream_started;
    let mut last_heartbeat = stream_started;
    let mut heartbeat = tokio::time::interval(options.timing.heartbeat_interval);
    loop {
        let (watchdog_deadline, _) =
            next_watchdog_deadline(last_heartbeat, last_progress, &options.timing);
        let watchdog_deadline = sleep_until(watchdog_deadline);
        tokio::pin!(watchdog_deadline);
        #[cfg(test)]
        let heartbeat_tick = async {
            if options.chaos.suppresses_heartbeats_for(operation) {
                std::future::pending().await
            } else {
                heartbeat.tick().await
            }
        };
        #[cfg(not(test))]
        let heartbeat_tick = heartbeat.tick();
        tokio::select! {
            biased;
            frame = dispatch.frames.next_frame() => {
                match frame {
                    Ok(NdjsonOutcome::Frame(frame)) => {
                        validate_frame_lease(&frame, lease_id)?;
                        fail_if_watchdog_elapsed(
                            control, lease_id, last_heartbeat, last_progress, &options.timing,
                        )
                        .await?;
                        last_progress = Instant::now();
                        #[cfg(test)]
                        if options.chaos.suppresses_heartbeats_for(operation) {
                            continue;
                        }
                        heartbeat_workflow_lease(
                            control, lease_id, &mut last_heartbeat, &options.timing,
                        )
                        .await?;
                    }
                    Ok(NdjsonOutcome::Terminated(frame)) => {
                        validate_frame_lease(&frame, lease_id)?;
                        fail_if_watchdog_elapsed(
                            control, lease_id, last_heartbeat, last_progress, &options.timing,
                        )
                        .await?;
                        return handle_terminal_frame(control, lease_id, frame).await;
                    }
                    Ok(NdjsonOutcome::StreamEnd) => {
                        return fail_lease_and_return(
                            control,
                            lease_id,
                            FailureClass::WorkerCrash,
                            VoomError::WorkerCrash(format!("worker stream closed before terminal frame for lease {lease_id}")),
                        ).await;
                    }
                    Err(err) => {
                        return fail_lease_and_return(
                            control,
                            lease_id,
                            FailureClass::MalformedWorkerResult,
                            map_protocol_error(&err),
                        ).await;
                    }
                }
            }
            () = &mut watchdog_deadline => {
                return fail_if_watchdog_elapsed(
                    control, lease_id, last_heartbeat, last_progress, &options.timing,
                ).await;
            }
            _ = heartbeat_tick => {
                heartbeat_workflow_lease(
                    control, lease_id, &mut last_heartbeat, &options.timing,
                )
                .await?;
            }
        }
    }
}

async fn handle_terminal_frame(
    control: &ControlPlane,
    lease_id: LeaseId,
    frame: ProgressFrame,
) -> Result<(), VoomError> {
    match frame {
        ProgressFrame::Result { payload, .. } => {
            if !payload.is_object() {
                return fail_lease_and_return(
                    control,
                    lease_id,
                    FailureClass::MalformedWorkerResult,
                    VoomError::MalformedWorkerResult(format!(
                        "result payload for lease {lease_id} must be an object"
                    )),
                )
                .await;
            }
            release_lease_with_retry(control, lease_id, payload).await?;
            Ok(())
        }
        ProgressFrame::Error { class, message, .. } => {
            let source = voom_error_for_failure_class(class, message);
            fail_lease_and_return(control, lease_id, class, source).await
        }
        ProgressFrame::Progress { .. } | ProgressFrame::ToolRun { .. } => Err(VoomError::Internal(
            "progress frame cannot be terminal".to_owned(),
        )),
    }
}

fn map_protocol_error(err: &ProtocolError) -> VoomError {
    match err {
        ProtocolError::MalformedFrame { detail } => {
            VoomError::MalformedWorkerResult(detail.clone())
        }
        ProtocolError::WrongLeaseId { .. }
        | ProtocolError::OutOfOrderFrame { .. }
        | ProtocolError::UnexpectedFrameAfterTerminal
        | ProtocolError::InvalidPayload { .. } => VoomError::MalformedWorkerResult(err.to_string()),
        _ => VoomError::WorkerCrash(err.to_string()),
    }
}

fn map_dispatch_setup_protocol_error(err: &ProtocolError) -> VoomError {
    match err {
        ProtocolError::MalformedFrame { detail }
            if detail.contains("missing response/body separator")
                || detail.contains("response read") =>
        {
            VoomError::WorkerCrash(err.to_string())
        }
        ProtocolError::InvalidPayload { detail }
            if detail.contains("request:") || detail.contains("body:") =>
        {
            VoomError::WorkerCrash(err.to_string())
        }
        _ => map_protocol_error(err),
    }
}

pub(super) fn voom_error_for_failure_class(class: FailureClass, message: String) -> VoomError {
    use FailureClass as C;
    match class {
        C::WorkerTimeout | C::ProgressTimeout => VoomError::WorkerTimeout(message),
        C::WorkerCrash => VoomError::WorkerCrash(message),
        C::NoEligibleWorker => VoomError::NoEligibleWorker(message),
        C::ArtifactUnavailable => VoomError::ArtifactUnavailable(message),
        C::ArtifactChecksumMismatch => VoomError::ArtifactChecksumMismatch(message),
        C::ExternalSystemUnavailable => VoomError::ExternalSystemUnavailable(message),
        C::ExternalSystemRateLimited => VoomError::ExternalSystemRateLimited(message),
        C::VerificationFailure => VoomError::VerificationFailure(message),
        C::BackupFailure => VoomError::BackupFailure(message),
        C::CommitFailure => VoomError::CommitFailure(message),
        C::PolicyParseError => VoomError::PolicyParseError(message),
        C::PolicyValidationError => VoomError::PolicyValidationError(message),
        C::MissingCapability => VoomError::MissingCapability(message),
        C::MalformedWorkerResult => VoomError::MalformedWorkerResult(message),
        C::UserCancellation => VoomError::UserCancellation(message),
        C::MalformedMedia => VoomError::MalformedMedia(message),
        C::MalformedTicketPayload => VoomError::MalformedTicketPayload(message),
        C::WorkerConfigInvalid => VoomError::WorkerConfigInvalid(message),
        C::StaleIdentityEvidence => VoomError::StaleIdentityEvidence(message),
        C::ClosureResolutionIncomplete => VoomError::ClosureResolutionIncomplete(message),
        C::BlockedByActiveUseLease => VoomError::BlockedByUseLease(message),
        C::ApprovalRequired => VoomError::ApprovalRequired(message),
        C::PriorityPolicyConflict => VoomError::PriorityPolicyConflict(message),
        C::AmbiguousWorkerSelection => VoomError::AmbiguousWorkerSelection(message),
    }
}

#[cfg(test)]
fn apply_chaos_payload_override(
    payload: &mut Value,
    operation: OperationKind,
    chaos: &WorkflowChaosOptions,
) -> Result<(), VoomError> {
    let Some(mode) = chaos.payload_mode_for(operation) else {
        return Ok(());
    };
    let Some(object) = payload.as_object_mut() else {
        return Err(VoomError::Config(format!(
            "workflow chaos payload for {operation:?} must be an object"
        )));
    };
    object.insert("mode".to_owned(), Value::String(mode.to_owned()));
    Ok(())
}

fn no_response_timeout(timing: &WorkflowTimingOptions) -> Duration {
    timing
        .heartbeat_timeout
        .min(timing.progress_idle_timeout)
        .max(Duration::from_millis(1))
}

fn validate_frame_lease(frame: &ProgressFrame, lease_id: LeaseId) -> Result<(), VoomError> {
    if frame.lease_id() == lease_id {
        Ok(())
    } else {
        Err(VoomError::MalformedWorkerResult(format!(
            "wrong lease id in frame: expected {lease_id}, got {}",
            frame.lease_id()
        )))
    }
}

fn duration_millis_u32(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

fn sleep_until(deadline: Instant) -> Pin<Box<tokio::time::Sleep>> {
    Box::pin(tokio::time::sleep_until(deadline))
}

#[cfg(test)]
#[path = "dispatch_test.rs"]
mod tests;
