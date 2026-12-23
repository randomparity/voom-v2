//! Workflow failure classification and retry scheduling, plus the
//! `WorkflowRunError` surface and small sqlite/time conversion helpers shared
//! across the executor's children.

use std::time::Duration;

use time::OffsetDateTime;
use voom_core::{FailureClass, JobId, TicketId, VoomError};
use voom_events::Event;
use voom_worker_protocol::bounded_error_diagnostic;

use crate::ControlPlane;
use crate::workflow::execution::dispatch::voom_error_for_failure_class;
use crate::workflow::execution::executor::WorkflowExecutor;
use crate::workflow::plan::ticket_payload::WorkflowTicketPayload;
use crate::workflow::summary::WorkflowRunSummary;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkflowFailureDisposition {
    IsolatedTicket,
    Fatal,
}

#[derive(Debug)]
pub struct WorkflowRunError {
    pub summary: WorkflowRunSummary,
    pub source: VoomError,
    pub(crate) job_failed: bool,
    pub(crate) disposition: WorkflowFailureDisposition,
    pub(crate) dispatch_started: bool,
}

/// The class and reason recorded by a ticket's latest failure event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordedTicketFailure {
    pub(super) class: FailureClass,
    pub(super) reason: String,
}

impl WorkflowExecutor {
    pub(super) async fn first_failed_ticket_error(
        &self,
        job_id: JobId,
        workflow_id: &str,
    ) -> Result<Option<VoomError>, VoomError> {
        let Some(ticket) = self
            .control_plane
            .tickets()
            .first_failed_workflow_ticket(job_id, workflow_id)
            .await?
        else {
            return Ok(None);
        };
        let ticket_id = ticket.id;
        let workflow_payload =
            match WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload) {
                Ok(payload) => payload,
                Err(e) => {
                    // #957: a ticket the executor contained through the
                    // lease-free writer fails without decoding; any other
                    // failed row that does not decode is corrupt.
                    let recorded = self
                        .control_plane
                        .recorded_ticket_failure(ticket_id)
                        .await?;
                    if recorded.as_ref().map(|failure| failure.class)
                        == Some(FailureClass::MalformedTicketPayload)
                    {
                        let subject = format!("workflow ticket {ticket_id} failed");
                        return Ok(Some(recorded_failure_error(&subject, recorded).1));
                    }
                    return Err(VoomError::Internal(format!(
                        "workflow failed ticket {ticket_id} payload decode: {e}"
                    )));
                }
            };
        let recorded = self
            .control_plane
            .recorded_ticket_failure(ticket_id)
            .await?;
        let (_, source) = recorded_failure_error(
            &format!("workflow ticket {} failed", workflow_payload.node_id),
            recorded,
        );
        Ok(Some(source))
    }

    pub(super) async fn ticket_failure_class(
        &self,
        ticket_id: TicketId,
    ) -> Result<Option<FailureClass>, VoomError> {
        Ok(self
            .control_plane
            .recorded_ticket_failure(ticket_id)
            .await?
            .map(|failure| failure.class))
    }

    pub(super) async fn retry_delay(
        &self,
        job_id: JobId,
        workflow_id: &str,
        now: OffsetDateTime,
    ) -> Result<Option<Duration>, VoomError> {
        let Some(next_eligible) = self
            .control_plane
            .tickets()
            .retry_eligible_at(job_id, workflow_id, now)
            .await?
        else {
            return Ok(None);
        };
        let wait = next_eligible - now;
        Duration::try_from(wait)
            .map(Some)
            .map_err(|e| VoomError::Internal(format!("workflow retry delay for {job_id}: {e}")))
    }
}

impl ControlPlane {
    pub(super) async fn recorded_ticket_failure(
        &self,
        ticket_id: TicketId,
    ) -> Result<Option<RecordedTicketFailure>, VoomError> {
        let Some(event) = self.events().latest_ticket_failure(ticket_id).await? else {
            return Ok(None);
        };
        match event.payload {
            Event::TicketFailedTerminal(payload) => Ok(Some(RecordedTicketFailure {
                class: payload.class,
                reason: payload.reason,
            })),
            Event::TicketFailedRetriable(payload) => Ok(Some(RecordedTicketFailure {
                class: payload.class,
                reason: payload.reason,
            })),
            other => Err(VoomError::Internal(format!(
                "latest failure event for {ticket_id} had unexpected kind {:?}",
                other.kind()
            ))),
        }
    }

    /// The error of a failed ticket that an earlier attempt of the run recorded.
    pub(in crate::workflow) async fn earlier_ticket_error(
        &self,
        ticket_id: TicketId,
    ) -> Result<VoomError, VoomError> {
        let recorded = self.recorded_ticket_failure(ticket_id).await?;
        Ok(recorded_failure_error(&format!("workflow ticket {ticket_id} failed"), recorded).1)
    }
}

/// The class and error for a failed ticket this run did not see fail. The reason comes
/// from a worker or node, so it is bounded like other worker diagnostics (ADR 0128).
pub(super) fn recorded_failure_error(
    subject: &str,
    recorded: Option<RecordedTicketFailure>,
) -> (FailureClass, VoomError) {
    match recorded {
        Some(RecordedTicketFailure { class, reason }) => {
            let reason = bounded_error_diagnostic(&reason);
            let source = voom_error_for_failure_class(class, format!("{subject}: {reason}"));
            (class, source)
        }
        None => (
            FailureClass::VerificationFailure,
            VoomError::Internal(format!("{subject} with no recorded failure")),
        ),
    }
}

pub(super) fn selector_failure_class(source: &VoomError) -> Result<FailureClass, VoomError> {
    match source {
        VoomError::NoEligibleWorker(_) => Ok(FailureClass::NoEligibleWorker),
        VoomError::AmbiguousWorkerSelection(_) => Ok(FailureClass::AmbiguousWorkerSelection),
        other => Err(VoomError::Internal(format!(
            "selector returned unsupported workflow error: {other}"
        ))),
    }
}
