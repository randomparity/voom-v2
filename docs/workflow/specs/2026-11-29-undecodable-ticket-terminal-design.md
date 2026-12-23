# Fail an undecodable ready workflow ticket without a lease (#956)

Issue: #956 (sub-issue of #486). Decision record: [ADR 0149](../../adr/0149-lease-free-undecodable-ticket-failure.md).

## Problem

The workflow executor reads each ready batch through `ready_workflow_tickets`
(`crates/voom-control-plane/src/workflow/execution/executor/expansion.rs`) and decodes every row
with `WorkflowTicketPayload::parse_ticket`. A row that does not decode can never lease, so it can
never fail through a lease and stays `ready` forever. That is why the executor aborts the whole
run on the first undecodable row instead of skipping it. The only lease-free failure writer,
`record_pre_lease_ticket_failure`, serves scheduler selection failures and has no class for a
malformed payload.

This change adds the missing capability: a control-plane writer that fails one undecodable ready
workflow ticket terminally, without a lease. The executor does not call it yet; #957 does.

## Design

### Taxonomy (`voom-core`)

- `FailureClass::MalformedTicketPayload`, wire string `malformed_ticket_payload`, retry class
  `NonRetriable` (the stored input is wrong; retrying the same row cannot succeed).
- `ErrorCode::MalformedTicketPayload` (`MALFORMED_TICKET_PAYLOAD`) mapped 1:1 both ways, and
  `VoomError::MalformedTicketPayload(String)` (`malformed ticket payload: {0}`).
- Exhaustive consumers gain one arm each: `voom-api` health response, `voom-cli` health hint,
  the `voom-conformance` registry (`SyntheticFrame`), and `voom_error_for_failure_class` in
  `workflow/execution/dispatch.rs` (exhaustive per ADR 0146).

### Store reads (`voom-store`)

- `SqliteLeaseRepo::concluded_lease_for_ticket_in_tx(tx, ticket_id) ->
  Result<Option<(LeaseId, ReleaseReason)>, VoomError>`: the lowest-id lease whose
  `release_reason` is `released` (success) or `failed_terminal`.
- `SqliteIssueRepo::terminal_failure_provenance_in_tx(tx, ticket_id) ->
  Result<Option<TerminalFailureProvenance>, VoomError>`, where
  `TerminalFailureProvenance { issue_id: IssueId, lease_id: Option<LeaseId> }`. It finds the
  ticket's `terminal_failure` issue by its dedupe key and reads its links. Exactly one `ticket`
  link naming this ticket, at most one `lease` link, and no other link type are valid; anything
  else is a database error.
- `SqliteEventRepo::latest_ticket_failure_in_tx(tx, ticket_id)`: the existing
  `latest_ticket_failure` query run in the caller's transaction (the pool form shares it).
- The transition reuses `transition_ready_before_lease_failure_in_tx` with
  `PreLeaseFailureTransition::Terminal`. It already guards `state = 'ready'`, the prior attempt
  and eligibility. No new store transition and no schema change.

### Writer (`voom-control-plane`, `cases/execution/undecodable_tickets.rs`)

```rust
pub enum UndecodableTicketOutcome {
    Failed { ticket: Ticket, issue_id: IssueId },
    AlreadyFailed { ticket: Ticket, issue_id: IssueId },
    JobCancelled { ticket: Ticket },
}

pub async fn fail_undecodable_workflow_ticket(
    &self, job_id: JobId, workflow_id: &str, ticket_id: TicketId, now: OffsetDateTime,
) -> Result<UndecodableTicketOutcome, VoomError>
```

Everything runs in one `begin_read_then_write` transaction, in this order:

1. Read the ticket; missing is `NotFound`.
2. Scope: `ticket.job_id == Some(job_id)` and the payload's string `workflow_id` equals
   `workflow_id`, which is the `ready_workflow_tickets` predicate. Otherwise `Conflict`.
3. Decode with `WorkflowTicketPayload::parse_ticket`. A payload that decodes is `Conflict`; the
   writer never trusts the caller's claim. The decode error text becomes the failure detail.
4. `ready`:
   1. A held lease is `Conflict`. `next_eligible_at > now` is `Conflict`.
   2. A concluded lease (success or terminal) is a database error, because a ready row cannot
      carry one.
   3. `ticket_job_cancelled_in_tx` true returns `JobCancelled` with nothing written (#937).
   4. Otherwise, run the existing pre-lease helpers with `terminal = true`:
      `transition_pre_lease_failure_ticket` (`attempt + 1`, `Terminal`) and
      `emit_pre_lease_failure_event`. That opens the ticket-only ADR 0018 issue and appends
      `ticket.failed_terminal` with the class and the reason
      `workflow ticket payload could not be decoded before lease acquisition: <detail>`. Commit
      and return `Failed`.
5. `failed` (a replay, for example a second executor pass):
   1. Read the latest ticket failure event. None is a database error. A retriable event is a
      database error. A terminal event with another class is `Conflict`.
   2. Read the terminal-issue provenance. Each of these is a database error: a missing event
      `issue_id`, a missing issue, an issue id mismatch, a lease link, or a concluded lease.
   3. Otherwise return `AlreadyFailed`. Nothing is written.
6. Any other state is `Conflict`.

The outcome is re-exported beside `PreLeaseFailureOutcome` from `voom_control_plane::execution`.

## Failure model

1. Actors and deployments
   - The bundled workflow executor, through #957, on a local SQLite control plane.
   - Two executor passes or processes over the same job, serialized by the writer reservation.
   - Test code calling the writer directly.
2. Invariants and assets at stake
   - A ticket well-formed to the running binary is never failed. Step 3 re-decodes inside the
     transaction.
   - A ticket is never failed while leased or before it is eligible.
   - A cancelled job's ticket keeps its history.
   - The ticket transition, the issue and the event commit together or not at all.
   - `MALFORMED_TICKET_PAYLOAD` and `malformed_ticket_payload` become public and persisted
     contracts.
   - Corrupt storage reports as `VoomError::Database`, never as absence or `Conflict`.
3. Accepted failure classes
   - An older binary that reads an event carrying the new class fails to decode it. This is
     bounded by the additive-only, binary-before-DB contract (ADR 0013); the project is
     pre-release.
   - A decode failure caused by payload version skew is indistinguishable from corruption and
     becomes terminal once #957 adopts the writer. This is bounded by the release-process rule
     that a rollback across a payload change restores the pre-upgrade snapshot (ADR 0013).
   - A failed ticket whose failure predates terminal events reports as corruption on replay.
     It is not reachable: every current `failed` writer emits `ticket.failed_terminal`
     (`cases/execution/leases.rs`, `tickets.rs`).
   - The decode detail is stored verbatim in the issue body and event reason. It comes from the
     operator's own database, and the existing decode errors already echo it.
4. Covered elsewhere
   - Executor skip, settlement and paging (#957).
   - Remote selection and offset eligibility (#938, done).
   - The MalformedMedia frame mapping (#935, done).
   - Payloads without a usable `workflow_id` are out of scope; step 2 refuses them.
   - Genuine database write failures propagate unchanged (retained behavior).

## Success

- Writer outcomes: a mixed scenario fails only the undecodable ticket, and a decodable sibling
  stays `ready`.
- It opens exactly one `terminal_failure` issue linked to the ticket only.
- It appends one `ticket.failed_terminal` event with class `MalformedTicketPayload`.
- It creates zero leases.
- Replay returns `AlreadyFailed` and writes nothing.
- Cancellation first returns `JobCancelled` with the row unchanged.
- Each named refusal and corruption case returns the stated error class without mutation.
- Taxonomy: every `ALL` list, wire string, error code and exhaustive consumer covers the new
  class, and the conformance registry validates.

## Validation

Unit tests in sibling `_test.rs` files:

- The core taxonomy round-trips.
- The three store reads, including corrupt link sets.
- The writer: success, replay and cancellation first, plus each refusal and corruption branch
  that steps 1–6 name.

Then `just ci`.
