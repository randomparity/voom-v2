# ADR 0149 — Fail an undecodable ready workflow ticket without a lease

## Status

Accepted

## Context

A ready workflow ticket whose payload `WorkflowTicketPayload::parse_ticket` rejects never leases,
so no lease-based failure path can terminate it. The executor therefore aborts the whole run on
it (#486). The one lease-free failure writer, `record_pre_lease_ticket_failure`, accepts only the
scheduler selection classes. #956 needs a writer that fails such a row terminally and records it
under ADR 0018. #957 will call that writer from the ready batch.

## Decision

1. Add `FailureClass::MalformedTicketPayload` (`malformed_ticket_payload`, non-retriable), with
   `ErrorCode::MalformedTicketPayload` (`MALFORMED_TICKET_PAYLOAD`) mapped 1:1 both ways, and
   `VoomError::MalformedTicketPayload`. This keeps every class compile-checked through the
   exhaustive frame conversion that ADR 0146 requires.
2. Add `ControlPlane::fail_undecodable_workflow_ticket(job_id, workflow_id, ticket_id, now)`.
   Inside one `BEGIN IMMEDIATE` transaction it does the following:
   - It re-checks the ready-batch scope and re-decodes the payload, so it refuses a ticket that
     decodes.
   - It honors the #937 cancelled-job guard.
   - It reuses the existing guarded pre-lease `Terminal` transition.
   - It opens the ticket-only ADR 0018 issue and event.
3. A call on a ticket that is already `failed` is a verified replay, `AlreadyFailed`, and writes
   nothing. The replay requires a terminal event of this class and a ticket-only issue with a
   matching id. It also requires that no success or terminal lease exists. A missing event or
   issue, or contradictory lease history, is `VoomError::Database`; a terminal failure of
   another class is `Conflict`.

## Consequences

- `MALFORMED_TICKET_PAYLOAD` and `malformed_ticket_payload` are new public and persisted
  values. They are additive. An older binary cannot decode an event that carries the class
  (ADR 0013 ordering).
- Exhaustive `ErrorCode` matches in `voom-api` and `voom-cli` health, and the conformance
  registry, each gain one entry.
- The writer depends on the workflow payload decoder. It is workflow-specific by design, and its
  scope check refuses other tickets.
- A decode failure caused by payload version skew (a rollback without restoring the pre-upgrade
  snapshot, which `docs/release-process.md` forbids) cannot be told apart from corruption. Once
  #957 adopts the writer, it becomes a terminal failure instead of an aborted run.
- The executor behavior is unchanged until #957 adopts the writer.

## Considered & rejected

- **Reuse `MalformedWorkerResult`.** verified: its doc comment in
  `crates/voom-core/src/taxonomy/failure.rs` (6cc64910) defines it as a worker's own result
  being malformed, so the issue and event would blame a worker that never ran.
- **Widen `record_pre_lease_ticket_failure` to accept the class.** judgment: that generic
  selection-failure writer would have to grow the workflow re-decode, the scope check, the
  verified replay and the concluded-lease check, none of which apply to selection failures. The
  new writer instead reuses its private transition and emit helpers, so the terminal write
  sequence exists once.
- **Classify as `Internal`.** verified: `FailureClass` has no `Internal` member
  (`crates/voom-core/src/taxonomy/failure.rs`, 6cc64910).
- **Trust the caller's decode error.** judgment: it would let any caller terminally fail a
  well-formed ticket, and the re-decode costs one in-memory parse.
- **`Conflict` on an already-failed ticket.** judgment: a second executor pass would then have
  to special-case a conflict that is in fact success. The verified replay also gives the
  corruption checks a reader.
- **Add a dedicated store transition.** verified: `transition_ready_before_lease_failure_in_tx`
  (`crates/voom-store/src/repo/execution/tickets.rs`, 6cc64910) already moves a ready, eligible
  ticket to `failed` under an attempt compare-and-set.
- **Do nothing.** judgment: #957 cannot skip an undecodable row without a terminal transition,
  because the row stays `ready` and the run loop spins (#486).
