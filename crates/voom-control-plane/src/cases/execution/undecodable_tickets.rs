//! Lease-free terminal failure for an undecodable ready workflow ticket
//! (#956, ADR 0149). A row whose payload `WorkflowTicketPayload` rejects can
//! never lease, so no lease-based path can ever take it out of `ready`.

use time::OffsetDateTime;
use voom_core::{FailureClass, IssueId, JobId, TicketId, VoomError};
use voom_events::Event;
use voom_store::StorePool;
use voom_store::repo::execution::tickets::{Ticket, TicketState};
use voom_store::tx::begin_read_then_write;

use crate::ControlPlane;
use crate::workflow::WorkflowTicketPayload;

use super::commit_tx;

const CLASS: FailureClass = FailureClass::MalformedTicketPayload;

/// What `fail_undecodable_workflow_ticket` did with an undecodable ticket.
#[derive(Debug, Clone)]
pub enum UndecodableTicketOutcome {
    /// This call failed the ticket terminally and opened `issue_id`.
    Failed { ticket: Ticket, issue_id: IssueId },
    /// An earlier call already failed it; its lease-free provenance was
    /// verified and nothing was written.
    AlreadyFailed { ticket: Ticket, issue_id: IssueId },
    /// The ticket's parent job was already cancelled, so nothing was written;
    /// `ticket` is the unchanged row.
    JobCancelled { ticket: Ticket },
}

impl ControlPlane {
    /// Fail one ready ticket of `job_id`'s workflow `workflow_id` whose
    /// payload does not decode, without a lease: the row moves to `failed`
    /// with [`FailureClass::MalformedTicketPayload`], a ticket-only
    /// `terminal_failure` issue and one `ticket.failed_terminal` event, in
    /// one transaction. The payload is re-decoded here, so a ticket that
    /// decodes is refused whatever the caller believes.
    ///
    /// # Errors
    /// Returns `NotFound` for a missing ticket. Returns `Conflict` when the
    /// ticket is outside that job and workflow, decodes, is not ready or
    /// failed, holds a lease, is not yet eligible, or already failed with
    /// another class. Returns a database error when its lease, event or
    /// issue history contradicts its state, and propagates database and
    /// event-append errors.
    pub async fn fail_undecodable_workflow_ticket(
        &self,
        job_id: JobId,
        workflow_id: &str,
        ticket_id: TicketId,
        now: OffsetDateTime,
    ) -> Result<UndecodableTicketOutcome, VoomError> {
        // Every read below precedes the failure write (ADR 0083).
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "tickets: fail_undecodable_workflow_ticket",
        )
        .await?;
        let ticket = self
            .tickets
            .get_in_tx(&mut tx, ticket_id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("ticket {ticket_id}")))?;
        require_workflow_scope(&ticket, job_id, workflow_id)?;
        let detail =
            match WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload.clone())
            {
                Ok(_) => {
                    return Err(VoomError::Conflict(format!(
                        "undecodable-ticket failure rejected: ticket {ticket_id} payload decodes"
                    )));
                }
                Err(error) => error.to_string(),
            };
        let outcome = match ticket.state {
            TicketState::Ready => self.fail_ready_in_tx(&mut tx, ticket, &detail, now).await?,
            TicketState::Failed => self.verify_contained_in_tx(&mut tx, ticket).await?,
            other => {
                return Err(VoomError::Conflict(format!(
                    "undecodable-ticket failure rejected: ticket {ticket_id} is {other:?}"
                )));
            }
        };
        if matches!(outcome, UndecodableTicketOutcome::Failed { .. }) {
            commit_tx(tx).await?;
        }
        Ok(outcome)
    }

    async fn fail_ready_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        ticket: Ticket,
        detail: &str,
        now: OffsetDateTime,
    ) -> Result<UndecodableTicketOutcome, VoomError> {
        self.require_no_held_lease(tx, ticket.id).await?;
        if ticket.next_eligible_at > now {
            return Err(VoomError::Conflict(format!(
                "undecodable-ticket failure rejected: ticket {} is not eligible until {}",
                ticket.id, ticket.next_eligible_at
            )));
        }
        self.reject_concluded_lease(tx, &ticket).await?;
        if self.ticket_job_cancelled_in_tx(tx, &ticket).await? {
            return Ok(UndecodableTicketOutcome::JobCancelled { ticket });
        }
        let next_attempt = ticket.attempt.checked_add(1).ok_or_else(|| {
            VoomError::Internal(format!(
                "undecodable-ticket failure: ticket {} attempt overflow",
                ticket.id
            ))
        })?;
        let reason = format!(
            "workflow ticket payload could not be decoded before lease acquisition: {detail}"
        );
        let failed = self
            .transition_pre_lease_failure_ticket(tx, &ticket, next_attempt, true, now)
            .await?;
        let issue_id = self
            .emit_pre_lease_failure_event(tx, &failed, true, &reason, CLASS, now)
            .await?
            .ok_or_else(|| {
                VoomError::Internal(format!(
                    "undecodable-ticket failure: ticket {} opened no terminal issue",
                    failed.id
                ))
            })?;
        Ok(UndecodableTicketOutcome::Failed {
            ticket: failed,
            issue_id,
        })
    }

    /// Prove a `failed` ticket was failed by this writer: its latest failure
    /// event is a terminal one of this class, naming the ticket-only issue
    /// that its provenance read returns, and no lease ever concluded it.
    async fn verify_contained_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        ticket: Ticket,
    ) -> Result<UndecodableTicketOutcome, VoomError> {
        let ticket_id = ticket.id;
        let corrupt =
            |what: String| VoomError::database(format!("failed ticket {ticket_id} {what}"));
        let event = self
            .events
            .latest_ticket_failure_in_tx(tx, ticket_id)
            .await?
            .ok_or_else(|| corrupt("has no ticket failure event".to_owned()))?;
        let payload = match event.payload {
            Event::TicketFailedTerminal(payload) => payload,
            other => {
                return Err(corrupt(format!(
                    "has latest failure event {:?}",
                    other.kind()
                )));
            }
        };
        if payload.class != CLASS {
            return Err(VoomError::Conflict(format!(
                "undecodable-ticket failure rejected: ticket {ticket_id} already failed as {:?}",
                payload.class
            )));
        }
        let event_issue = payload
            .issue_id
            .ok_or_else(|| corrupt("has a terminal event without an issue".to_owned()))?;
        let provenance = self
            .issues
            .terminal_failure_provenance_in_tx(tx, ticket_id)
            .await?
            .ok_or_else(|| corrupt(format!("has no terminal_failure issue {event_issue}")))?;
        if provenance.issue_id != event_issue || provenance.lease_id.is_some() {
            return Err(corrupt(format!(
                "event names issue {event_issue} but its terminal issue is {provenance:?}"
            )));
        }
        self.reject_concluded_lease(tx, &ticket).await?;
        Ok(UndecodableTicketOutcome::AlreadyFailed {
            ticket,
            issue_id: event_issue,
        })
    }

    async fn reject_concluded_lease(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        ticket: &Ticket,
    ) -> Result<(), VoomError> {
        match self
            .leases
            .concluded_lease_for_ticket_in_tx(tx, ticket.id)
            .await?
        {
            Some((lease_id, reason)) => Err(VoomError::database(format!(
                "ticket {} is {:?} but lease {lease_id} concluded it as {}",
                ticket.id,
                ticket.state,
                reason.as_str()
            ))),
            None => Ok(()),
        }
    }
}

fn require_workflow_scope(
    ticket: &Ticket,
    job_id: JobId,
    workflow_id: &str,
) -> Result<(), VoomError> {
    let payload_workflow = ticket
        .payload
        .get("workflow_id")
        .and_then(serde_json::Value::as_str);
    if ticket.job_id == Some(job_id) && payload_workflow == Some(workflow_id) {
        return Ok(());
    }
    Err(VoomError::Conflict(format!(
        "undecodable-ticket failure rejected: ticket {} is not in job {job_id} workflow \
         `{workflow_id}`",
        ticket.id
    )))
}

#[cfg(test)]
#[path = "undecodable_tickets_test.rs"]
mod tests;
