# Settle undecodable tickets in a ready batch (#957)

Issue: #957 (sub-issue of #486). Builds on #956 and
[ADR 0149](../../adr/0149-lease-free-undecodable-ticket-failure.md); no new ADR.

## Problem

`WorkflowExecutor::ready_workflow_tickets` (`executor/expansion.rs`) decodes every ticket of a
ready page and returns `Internal` on the first failure; `dispatch_ready_tickets` (`executor/mod.rs`)
records that as the run's fatal error. One undecodable ticket therefore fails the whole run, and
its well-formed siblings never dispatch. #956 added `ControlPlane::fail_undecodable_workflow_ticket`,
which moves such a row from `ready` to `failed` without a lease. The executor does not call it yet.

A second defect hides the bad row. The ready read returns at most `ready_batch_size` eligible
rows. Node-local media tickets (ADR 0075) stay `ready` while their owner's agent works, and the
loop stops after a page that makes no progress. A full page of held node-local work therefore
keeps the executor from ever reading a row behind it. A namespaced media row that does not decode
fails every remote acquire (`legacy_workflow_media_ticket` reports it as a database error). The
agents then cannot take the held work, so nothing moves.

## Design

1. **Ready read** (`expansion.rs`). `ready_workflow_tickets(job_id, workflow_id, held)` takes the
   run's `node_local_outstanding` map. It asks the store for `ready_batch_size + held.len()`
   rows (saturating at `u32::MAX`). It drops every id in `held`, then truncates to
   `ready_batch_size`. It no longer decodes. A held ticket was already handed to its owner, and
   re-reading it only re-inserts the same map entry, so skipping it changes no outcome.
2. **Paging** (`mod.rs::dispatch_ready_tickets`). A page continues the loop when it made progress
   (as today) or when it handed at least one new ticket to an owner node (`NodeLocalDispatched`).
   Otherwise the loop stops. Each continued page either takes an eligible row out of `ready` or
   grows the held set, and the held set is bounded by the workflow's tickets. Paging is therefore
   finite.
3. **Per-ticket settlement** (`spawn.rs`). `try_spawn_dispatch` gains the `RunInvocation`. When
   `parse_payload` fails it calls `fail_undecodable_workflow_ticket(job_id, workflow_id, ticket.id,
   now)`:
   - `Failed`: increment `summary.failure_count`. Return
     `PreLeaseTerminal(VoomError::MalformedTicketPayload("workflow ticket <id>: <decode error>"))`.
   - `AlreadyFailed` (another pass failed it first): return the same `PreLeaseTerminal`, without
     counting it.
   - `JobCancelled`: return `SpawnOutcome::JobCancelled` (the #937 path).
   - `Err`: propagate. The loop records it as fatal, as it records every `try_spawn_dispatch`
     error. That includes the writer's `Conflict`: the row changed under another writer between
     the read and the write, which no named deployment produces, so it stays fail-loud rather
     than being re-read.

   On `Failed` and `AlreadyFailed`, insert the id into `node_local_settled` so that node-local
   settlement never decodes the row. Otherwise a media-operation row would reach
   `terminal_workflow_media_tickets`, and `parse_payload` would fail there. `PreLeaseTerminal`
   follows the run's failure mode, exactly as a terminal selection failure does:
   - `ContinueIndependent` keeps an isolated error and dispatches the siblings.
   - `AbortJob` records a fatal error. The run drains its in-flight dispatches, expanding the ones
     that succeed (`fail_after_drain`), then fails the job.

   The #937 test hold `pre_lease_record_sync` also fires before this write.
4. **Conclusion** (`errors.rs::first_failed_ticket_error`). Today it decodes the first failed
   ticket and errors when the decode fails. When the decode fails and the ticket's latest failure
   class is `MalformedTicketPayload`, it now returns
   `MalformedTicketPayload("workflow ticket <id> failed")`. Any other failed row that does not
   decode keeps today's `Internal` error.
5. **Cancelled drain** (`mod.rs::finish_cancelled_after_drain`). If draining recorded a fatal
   error, the run returns that error with `WorkflowFailureDisposition::Fatal` and the job stays
   cancelled. Otherwise it returns `UserCancellation` as before, and the message names "a pre-lease
   ticket failure" so it covers both callers.
6. **Release guidance** (`docs/release-process.md`). This covers "What skipping the drain
   actually looks like" and the #484 rights-table drain list ("Until #486 lands…", whose first
   bullet says the executor aborts the run). The remote-acquire and owner-local bullets stay.
   An undrained ticket now fails alone, with a `malformed_ticket_payload` `terminal_failure` issue.
   Its siblings still run, but the ticket's own work and its expansion children are lost, so the
   drain stays required.

## Failure model

1. Actors and deployments
   - The bundled workflow executor on a local SQLite control plane, with node agents pulling
     ADR 0075 media work.
2. Invariants and assets at stake
   - A decodable ticket is never failed. The writer re-decodes it.
   - A ticket's failure is counted once per run.
   - Cancellation wins over an unrecorded failure (#937).
   - A drain-time fatal error is never replaced by a cancellation.
3. Accepted failure classes
   - A loop pass reads up to `held.len() + ready_batch_size` rows, where it read
     `ready_batch_size` before. This is bounded by the workflow's ready tickets. The remote
     acquire path already reads all ready rows on every pull.
   - Payload version skew becomes a per-ticket terminal failure (ADR 0149 consequence). Guidance
     item 6 keeps the drain required.
   - A malformed failed row from a *previous* invocation that is not in this run's settled set
     still fails node-local settlement loudly. Invocation ids are unique per phase
     (`coordinator/mod.rs`), and no deployment runs two executors over one workflow, so the case
     is not reachable. `AlreadyFailed` is mapped for the same reason: it is defensive, not a
     modeled actor.
4. Covered elsewhere
   - The writer's guards, replay checks and contradictory-history (concluded lease) detection:
     #956 / ADR 0149. The executor propagates the writer's database errors, so a history that
     would need a retry after a terminal lease stays fail-loud.
   - Remote selection and offset eligibility: #938. MalformedMedia frame mapping: #935.
   - Payloads without a usable `workflow_id`: out of scope. The ready query never returns them.

## Success

Executor regressions, each in `executor/mod_test.rs`:

- **Mixed batch, `ContinueIndependent`.** The malformed row ends `failed` with class
  `malformed_ticket_payload`, one `terminal_failure` issue and zero leases. Both chain siblings
  (root and its expansion child) succeed. The run ends `IsolatedTicket` with code
  `MALFORMED_TICKET_PAYLOAD`, and the job is not failed.
- **Held-first, both modes.** A sibling already in flight when the malformed row is settled
  succeeds and its expansion child is created. Under `AbortJob` the job then fails with
  `MALFORMED_TICKET_PAYLOAD`. Under `ContinueIndependent` the child also succeeds.
- A backed-off sibling is not special-cased. Under `ContinueIndependent` the isolated error does
  not stop the loop: `wait_or_fail_idle` sleeps on `retry_delay` until the sibling is eligible.
  Under `AbortJob` it is abandoned exactly as for any other terminal ticket failure. No new test
  is added; that path is unchanged.
- **All-undecodable batch.** It terminates in both modes, inside a timeout.
- **Hidden ticket.** With `ready_batch_size = 1` and a held node-local ticket ordered first, one
  `dispatch_ready_tickets` call fails the malformed row and returns.
- **Cancellation.** A job cancelled before the write leaves the malformed row `ready` at attempt 0
  with no failure event, and the run ends as `UserCancellation`.
- **Drain fatal under cancellation.** A fatal error recorded while draining is the returned source,
  with `Fatal` disposition.
- **Fail-loud.** An undecodable ready row carrying a concluded lease makes the pass fatal with a
  database error. A failed row that does not decode and carries another class still yields
  `Internal`.

## Validation

Focused `cargo test -p voom-control-plane executor::` for each case above, then `just ci`.
