# Cancelled-job guard for pre-lease selection failures (issue #937)

## Problem

The executor selects a worker for a ready ticket (`select_least_loaded_worker`, a pure
function over candidate rows) and, when selection fails with `NoEligibleWorker` or
`AmbiguousWorkerSelection`, records the failure through
`ControlPlane::record_pre_lease_ticket_failure`. That writer opens a `BEGIN IMMEDIATE`
transaction, validates the ticket (ready, no held lease, eligible), consumes an attempt,
transitions the ticket to retry-scheduled or `failed`, opens a terminal-failure issue when
terminal, and emits `ticket.failed_retriable` or `ticket.failed_terminal`. It never reads
the parent job. When `cancel_job` commits between selection and recording, the writer
still rewrites the ticket's history after the cancellation.

## Scope

1. **Guard helper.** `ControlPlane::ticket_job_cancelled_in_tx(tx, &Ticket) -> Result<bool>`
   in `cases/execution/tickets.rs`: `false` for a job-less ticket; otherwise reads the job in
   the caller's transaction through a new `SqliteJobRepo::get_in_tx` and returns whether its
   state is `Cancelled`. A ticket whose `job_id` names no job row is corrupt storage
   (`tickets.job_id` is a foreign key) and returns `VoomError::Database`. The helper is
   `pub(crate)` so a later sibling writer (#956) can call it; nothing is built for that writer.
2. **Writer.** `record_pre_lease_ticket_failure` keeps its existing validation order (class,
   ticket read, held lease, ready, eligibility — each rejection unchanged) and then calls the
   guard. A cancelled job ends the transaction without any write and returns
   `PreLeaseFailureOutcome::JobCancelled { ticket }` (the unchanged row). Otherwise it records
   exactly as today and returns `PreLeaseFailureOutcome::Recorded { ticket, terminal }`.
   The guard runs inside the existing `begin_read_then_write` transaction (ADR 0083): the
   write lock is held from `BEGIN`, so `cancel_job` (a write transaction) either committed
   before and is observed, or waits and commits after the failure is recorded. The latter
   order is a legitimate history (failure before cancellation) and is out of this issue.
3. **Public type.** `PreLeaseFailureOutcome` becomes a two-variant enum (replacing the
   `{ ticket, terminal }` struct; pre-release, no compatibility path). It stays re-exported at
   `voom_control_plane::execution::PreLeaseFailureOutcome`; `tests/capability_api.rs` keeps
   asserting it is nameable.
4. **Caller.** `try_spawn_dispatch` maps `JobCancelled` to a new
   `SpawnOutcome::JobCancelled` without touching `failure_count`. `dispatch_ready_tickets`
   stops dispatching on it and sets `DispatchReadyOutcome::job_cancelled`. `drive_run` checks
   that flag right after dispatch and ends the run through a new
   `RunLoopState::finish_cancelled_after_drain`: drain in-flight dispatches under
   `ContinueIndependent` (they finish on their own leases; nothing is cancelled), then
   `finish_isolated_failure` with `VoomError::UserCancellation` — the same error class and
   `IsolatedTicket` disposition the existing capacity, accelerator and external-lease waits use
   when they observe a cancelled job. The job stays `cancelled`; `fail_job` is not called.
   The drain is new relative to those waits (which return and drop the join set, aborting any
   in-flight dispatch task mid-lease): it is chosen because the charter excludes cancelling
   in-flight leased work, so that work finishes and settles its own lease. Consequence: the
   cancelled run returns only after its in-flight dispatches end (bounded by their lease TTL
   and dispatch timing).
5. **Test seam.** A `#[cfg(test)]` option `pre_lease_record_sync:
   Option<CapacityDeferredTestSync>` holds `try_spawn_dispatch` once between the selection
   failure and the record call, so a test commits the cancellation in exactly that window.

Alternatives considered (no ADR: the run exit follows the existing cancellation precedent and
the guard follows ADR 0083): keep the struct and add a `cancelled: bool` field — rejected,
`terminal` and the returned ticket would be meaningless when nothing was recorded; return a
`Conflict` error — rejected, the caller would treat a user cancellation as a fatal run error and
`fail_job` would then conflict on the cancelled job; treat `JobCancelled` as no progress and let
the loop's waits notice — rejected, an idle `Ready` state re-enters dispatch immediately and
would select, guard and repeat without waiting.

## Failure model

1. Actors and deployments: a local operator running `voom` workflows against one SQLite
   database; a concurrent `cancel_job` caller (CLI/API) on the same database.
2. Invariants and assets: the ticket's durable history (state, attempt, `next_eligible_at`,
   events, terminal-failure issues) after cancellation; the job's `cancelled` state; the
   `PreLeaseFailureOutcome` public type.
3. Accepted failure classes:
   - Cancellation committing after the failure transaction: the recorded failure precedes the
     cancellation in history, which is correct ordering.
   - A fatal error recorded by a dispatch drained during the cancelled exit is not the run's
     reported source; its ticket events already record it durably.
   - Jobs in `succeeded`/`failed` state are not guarded; the run loop does not dispatch for
     them and the charter only names cancellation.
4. Covered elsewhere: malformed/undecodable ticket cancellation guard → #956/#957 (from #486);
   cancelling in-flight leased work → not owned (excluded).

## Success

- Cancelled-first, for each of the two pre-lease classes: ticket state, attempt and
  `next_eligible_at` unchanged; zero `ticket.failed_retriable`/`ticket.failed_terminal`
  events and zero terminal-failure issues; outcome is `JobCancelled`.
- Open job and job-less ticket: the existing retry/terminal tests pass with `Recorded`.
- Executor regression with the seam: cancel between selection and recording → run returns
  `UserCancellation`, `job_failed == false`, job `cancelled`, `failure_count == 0`, ticket
  `ready` at attempt 0, and that ticket's ordered event kinds are exactly
  [`ticket.created`, `ticket.ready`]. A sibling ticket already in flight when the guard fires
  is drained to `succeeded` with no held lease left.

## Validation

| Contract | Mode | Evidence |
|---|---|---|
| `SqliteJobRepo::get_in_tx` | focused-test | `jobs_test.rs::get_in_tx_observes_state_inside_the_transaction` |
| guard + writer, cancelled | focused-test | `tickets_test.rs::pre_lease_failure_after_job_cancellation_preserves_ticket_history` |
| guard, open job | focused-test | `tickets_test.rs::pre_lease_failure_for_an_open_job_still_records` |
| caller + run exit + drain | focused-test | `mod_test.rs::cancellation_between_selection_and_record_preserves_ticket_history` |
| public type nameable | focused-test | existing `tests/capability_api.rs` |
