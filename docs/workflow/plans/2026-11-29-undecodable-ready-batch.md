# Undecodable ready-batch settlement (#957) — implementation plan

Goal: the workflow executor fails each undecodable ready ticket through #956's lease-free writer
and keeps dispatching its siblings, instead of aborting the run.

Architecture: the change stays inside `crates/voom-control-plane/src/workflow/execution/executor/`.
- The ready read stops decoding and skips held node-local tickets.
- The dispatch loop pages past pages that only handed work to owner nodes.
- `try_spawn_dispatch` settles a decode failure through `ControlPlane::fail_undecodable_workflow_ticket`.
- The conclusion and cancelled-drain paths stop losing information.

Spec: `docs/workflow/specs/2026-11-29-undecodable-ready-batch-design.md`.

Tech stack: Rust 2024, tokio, sqlx/SQLite. Tests go in the sibling `mod_test.rs` (ADR 0004).

Expected implementation size: 330–450 changed lines (M) — about 70 production lines across
`expansion.rs`, `spawn.rs`, `mod.rs` and `errors.rs`, about 300 test lines in `mod_test.rs`, and
about 15 lines in `docs/release-process.md`.

## Global Constraints

- Every repository read returns `Result`. Workspace lints deny `unwrap`/`expect`/`panic` in
  production code; tests may use them.
- Don't open new transactions here. The #956 writer owns its own `begin_read_then_write`.
- Never pair `tokio::time::pause` with the `SqlitePool` fixture. Use real time with timeouts.
- Preserve the domain newtypes `TicketId`, `JobId` and `OperationKind`.
- Guardrails: `just fmt-check`, `just lint`, `cargo test -p voom-control-plane executor::`, then
  `just ci` once on the final head.

## File map

| File | Today | After |
|---|---|---|
| `executor/expansion.rs` | decodes the ready page and fails the run on the first decode error | reads `batch + held` rows, drops held ids, truncates, no decode |
| `executor/mod.rs` | the dispatch loop stops on a no-progress page; the cancelled drain drops a fatal error | pages on new held work; the cancelled drain keeps a fatal error |
| `executor/spawn.rs` | `parse_payload(&ticket)?` aborts the pass | the decode failure goes to `settle_undecodable_ticket` |
| `executor/errors.rs` | a decode failure on the first failed ticket is `Internal` | a contained malformed ticket reports `MalformedTicketPayload` |
| `executor/mod_test.rs` | `malformed_ready_ticket_payload_reports_read_error` pins the abort | replaced by the regressions below |
| `docs/release-process.md` | describes the run abort | describes the per-ticket failure |

No callers outside the executor change. `ready_workflow_tickets` and `try_spawn_dispatch` are
`pub(super)`.

## Task 1 — Settle undecodable tickets per ticket

Files: `expansion.rs`, `spawn.rs`, `errors.rs`, `mod.rs` (call sites), `mod_test.rs`.

Interfaces:
- `WorkflowExecutor::try_spawn_dispatch(&self, state: &mut RunLoopState, invocation:
  &RunInvocation<'_>, ticket: Ticket, accelerator_runtimes: &mut Option<WorkerRuntimeRegistry>)
  -> Result<SpawnOutcome, VoomError>`. The `invocation` parameter is new; update the two existing
  test callers (`mod_test.rs` near lines 4044 and 4322) to build a
  `RunInvocation { job_id, workflow_id: &workflow_id, plan: &fixture.plan, failure_mode:
  RunFailureMode::ContinueIndependent }`.
- It consumes `ControlPlane::fail_undecodable_workflow_ticket(job_id, &str, TicketId,
  OffsetDateTime) -> Result<UndecodableTicketOutcome, VoomError>`. This is
  `crate::cases::execution::undecodable_tickets` and exists on main at 562d1718.

Verification:
- Mixed batch: Mode: focused-test.
  - Contract: the malformed row fails alone and the chain siblings expand and succeed.
  - Test: `undecodable_ticket_in_mixed_batch_fails_alone_under_continue_independent`.
  - Red: today the run fails `Internal` with "payload decode".
  - Green: `cargo test -p voom-control-plane undecodable_ticket_in_mixed_batch`.
- Held-first: Mode: focused-test.
  - Contract: in both modes, an in-flight sibling completes and expands. Under `AbortJob` this
    happens through the drain, before the job fails.
  - Test: `undecodable_ticket_with_held_sibling_keeps_sibling_and_child_in_both_modes`.
  - Red: today the error code is `Internal`.
  - Green: `cargo test -p voom-control-plane undecodable_ticket_with_held_sibling`.
- All-bad: Mode: focused-test.
  - Contract: a batch of only undecodable tickets terminates in both modes.
  - Test: `all_undecodable_batch_terminates_in_both_modes`. It replaces
    `malformed_ready_ticket_payload_reports_read_error`.
  - Red: today the code is `Internal`, not `MalformedTicketPayload`.
- Cancellation: Mode: focused-test.
  - Contract: a cancellation committed before the write leaves the row untouched.
  - Test: `cancellation_before_undecodable_record_preserves_ticket`.
  - Red: today the run ends `Internal` and never reaches the hold.
- Fail-loud: Mode: focused-test.
  - Contract: a concluded lease on an undecodable ready row is a fatal database error, and a
    differently-classed failed row that does not decode is still `Internal`.
  - Tests: `undecodable_ready_ticket_with_concluded_lease_is_fatal` and
    `failed_undecodable_ticket_of_another_class_is_internal`.
  - Red: the first fails today because the error is `Internal`, not `Database`. The second
    guards against over-tolerance, so verify it bites by removing the class check.

Steps:

1. Generalize the seed helper in `mod_test.rs`. Rename `seed_malformed_ready_workflow_ticket` to
   `seed_malformed_ready_ticket(&self, job_id: JobId, invocation_id: &str, priority: i64) ->
   Ticket`:
   - Build `workflow_id` as `format!("workflow-{}-{invocation_id}", job_id.0)`.
   - Pass `priority` to `NewTicket`.
   - Return `self.cp.tickets.get(ticket.id).await.unwrap().unwrap()` after the payload update.
   - The rest of the body is unchanged: a payload that keeps `workflow_id`, `plan_id` and
     `node_id` but drops every other field.
2. Write the tests, all `#[tokio::test]` on the `ExecutorFixture`:
   - Mixed batch.
     - Fixture: `without_workers(0)`, a `register_worker("hash", HashFile, 4, Success)`, and
       `policy_chain_plan(vec![policy_hash_node("policy-node_a", &[]),
       policy_hash_node("policy-node_b", &["policy-node_a"])])`. The `policy-node_` prefix is what
       `is_policy_workflow_node_id` matches, as in `expand_successful_ticket_handles_policy_node_ids`.
     - Seed the malformed row with `invocation_id = "mixed"` and priority 0.
     - Run `submit_and_run_invocation_in_job(job_id, "mixed", plan, ContinueIndependent)` inside
       `tokio::time::timeout(10s)`.
     - Assert:
       - `error.disposition == WorkflowFailureDisposition::IsolatedTicket`.
       - `error.source.error_code() == ErrorCode::MalformedTicketPayload`.
       - `!error.job_failed`.
       - The malformed row's state is `"failed"`.
       - `fixture.first_ticket_failed_class() == "malformed_ticket_payload"`.
       - Zero leases for the malformed row.
       - Exactly one `terminal_failure` issue: `crate::cases::terminal_failure_issues`.
       - Two `succeeded` HashFile tickets.
   - Held-first, one test looping over both modes with a fresh fixture each time. Same fixture as
     the mixed batch, with two differences:
     - Register the hash worker with `FakeBehavior` slow enough to stay in flight. Reuse the
       existing `Success` with `base_duration_ms: 10`. The row is seeded at priority `-1`, so the
       root sibling orders first and is already spawned when the malformed row is settled.
     - Assert in both modes:
       - Code `MalformedTicketPayload`.
       - The root `a` ticket is `succeeded`, and a ticket for node `b` exists, so its expansion
         ran.
       - The malformed row is `failed`.
     - Under `AbortJob`, also assert `error.job_failed`. Under `ContinueIndependent`, assert
       `!error.job_failed` and that `b` is `succeeded`.
   - All-bad.
     - Plan `independent_hash_plan(0)`. Seed the row at priority 0. Loop over both modes, with a
       fresh fixture and job each iteration.
     - `AbortJob`: assert code `MalformedTicketPayload` and `job_failed`.
     - `ContinueIndependent`: assert `IsolatedTicket` disposition and `!job_failed`.
     - In both modes, the row is `failed` and the run returns inside `timeout(10s)`.
   - Cancellation. Copy `cancellation_between_selection_and_record_preserves_ticket_history`, with
     these changes:
     - Plan `independent_hash_plan(0)`, and no workers.
     - Seed the malformed row.
     - Hold through `options.pre_lease_record_sync`.
     - Assert:
       - Code `UserCancellation`, `!job_failed`, job `"cancelled"`.
       - The row is still `ready` with `attempt == 0`.
       - Its events are exactly `["ticket.created", "ticket.ready"]`.
   - Concluded lease. Same as all-bad, mode `AbortJob`, with one addition: after seeding, register
     a HashFile worker and insert a lease row on the malformed ticket.
     - Use `INSERT INTO leases (ticket_id, worker_id, state, acquired_at, expires_at,
       last_heartbeat_at, ttl_seconds, release_reason, released_at) VALUES (?, ?, 'released',
       '1970-01-01T00:00:00Z', '1970-01-01T00:01:00Z', '1970-01-01T00:00:00Z', 60, 'released',
       '1970-01-01T00:00:30Z')`. This mirrors `undecodable_tickets_test.rs::insert_success_lease`.
     - Assert the code is `ErrorCode::DbUnreachable` (what `VoomError::Database` maps to,
       `voom-core/src/error.rs`) and the row is still `ready`.
   - Another class.
     - Seed the row, force `UPDATE tickets SET state = 'failed'`, then append a
       `ticket.failed_terminal` event with class `WorkerCrash` through
       `cp.events.append(EventEnvelope::new(..))`. Copy the shape from
       `undecodable_tickets_test.rs::append`.
     - Call `executor.first_failed_ticket_error(job_id, &workflow_id)` and assert `Err` with code
       `Internal`.
3. Run `cargo test -p voom-control-plane undecodable` and `cargo test -p voom-control-plane
   all_undecodable`. Expect each failure described above.
4. Implement `expansion.rs`. Replace the body after the store call: delete the decode loop and its
   comment, and drop the now-unused `WorkflowTicketPayload` import if nothing else uses it. Task 2
   changes the signature; Task 1 keeps `(job_id, workflow_id)`.
5. Implement `spawn.rs`:

```rust
use crate::cases::execution::undecodable_tickets::UndecodableTicketOutcome;
// in try_spawn_dispatch:
let mut workflow_payload = match parse_payload(&ticket) {
    Ok(payload) => payload,
    Err(decode) => {
        return self
            .settle_undecodable_ticket(state, invocation, ticket.id, &decode)
            .await;
    }
};
// new method on WorkflowExecutor:
/// Fail an undecodable ready ticket terminally without a lease (#956,
/// ADR 0149) so the rest of its batch keeps dispatching (#957).
async fn settle_undecodable_ticket(
    &self,
    state: &mut RunLoopState,
    invocation: &RunInvocation<'_>,
    ticket_id: TicketId,
    decode: &VoomError,
) -> Result<SpawnOutcome, VoomError> {
    #[cfg(test)]
    if let Some(sync) = &self.options.pre_lease_record_sync {
        sync.observed.notify_one();
        sync.resume.notified().await;
    }
    let outcome = self
        .control_plane
        .fail_undecodable_workflow_ticket(
            invocation.job_id,
            invocation.workflow_id,
            ticket_id,
            self.control_plane.clock().now(),
        )
        .await?;
    match outcome {
        UndecodableTicketOutcome::JobCancelled { .. } => return Ok(SpawnOutcome::JobCancelled),
        UndecodableTicketOutcome::Failed { .. } => state.summary.failure_count += 1,
        UndecodableTicketOutcome::AlreadyFailed { .. } => {}
    }
    // Node-local settlement re-reads terminal media rows by their stored
    // operation and decodes them; this row is already folded into the run.
    state.node_local_settled.insert(ticket_id);
    Ok(SpawnOutcome::PreLeaseTerminal(VoomError::MalformedTicketPayload(
        format!("workflow ticket {ticket_id}: {decode}"),
    )))
}
```

6. Implement `mod.rs`. Pass `invocation` to `try_spawn_dispatch`. In
   `finish_cancelled_after_drain`, change the message to "workflow {} cancelled before a pre-lease
   ticket failure was recorded". Task 3 changes the rest of that function.
7. Implement `errors.rs::first_failed_ticket_error`:

```rust
let ticket_id = ticket.id;
let workflow_payload = match WorkflowTicketPayload::parse_ticket(ticket.kind.as_str(), ticket.payload) {
    Ok(payload) => payload,
    Err(e) => {
        // #957: a ticket the executor contained through the lease-free
        // writer fails without decoding; any other such row is corrupt.
        if self.ticket_failure_class(ticket_id).await? == Some(FailureClass::MalformedTicketPayload) {
            return Ok(Some(VoomError::MalformedTicketPayload(format!(
                "workflow ticket {ticket_id} failed"
            ))));
        }
        return Err(VoomError::Internal(format!(
            "workflow failed ticket {ticket_id} payload decode: {e}"
        )));
    }
};
```

8. Run the focused commands from step 3, all green. Run `just fmt-check` and `just lint`, then
   commit as `feat(control-plane): settle undecodable ready tickets per ticket`.

Acceptance: the five Verification entries are green, and no `parse_payload` error in
`try_spawn_dispatch` reaches the run as `Internal`.

## Task 2 — Held tickets cannot hide a ticket behind a full page

Files: `expansion.rs`, `mod.rs`, `mod_test.rs`.

Interfaces: `ready_workflow_tickets(&self, job_id: JobId, workflow_id: &str, held:
&HashMap<TicketId, OperationKind>) -> Result<Vec<Ticket>, VoomError>`. Every existing test caller
passes `&HashMap::new()`: today they are `mod_test.rs` lines 67, 3411 and 4294. Re-grep
`ready_workflow_tickets(` before committing.

Verification:
- Mode: focused-test.
  - Contract: with `ready_batch_size = 1` and a held node-local ticket ordered first, one
    `dispatch_ready_tickets` call fails the malformed row, returns, and leaves the node-local
    ticket in `node_local_outstanding`.
  - Test: `held_node_local_page_cannot_hide_an_undecodable_ticket`.
  - Red: today the row stays `ready`.
  - Green: `cargo test -p voom-control-plane held_node_local_page`.

Steps:

1. Add a helper `seed_node_local_ready_ticket(&self, job_id, workflow_id: &str, priority: i64) ->
   TicketId`. Its body is the ticket construction from
   `envelope_bearing_media_tickets_route_to_owner_node_execution`, with the `workflow_id` and
   `priority` parameters.
2. Write the test:
   - Fixture `without_workers(0)`. `workflow_id = format!("workflow-{}-hidden", job_id.0)`.
   - Seed the node-local ticket at priority 1 and the malformed row (`"hidden"`) at priority 0.
   - Set the options' `queue.ready_batch_size = 1`.
   - Build `RunInvocation { job_id, workflow_id: &workflow_id, plan: &fixture.plan, failure_mode:
     ContinueIndependent }` and call `executor.dispatch_ready_tickets(&mut state, &invocation)`
     inside `timeout(5s)`.
   - Assert:
     - The malformed row is `failed`.
     - `state.node_local_outstanding` contains the node-local id.
     - `state.isolated_error` has code `MalformedTicketPayload`.
3. Run it and expect red.
4. Implement `expansion.rs`:

```rust
pub(super) async fn ready_workflow_tickets(
    &self,
    job_id: JobId,
    workflow_id: &str,
    held: &HashMap<TicketId, OperationKind>,
) -> Result<Vec<Ticket>, VoomError> {
    // Tickets handed to their storage owner (ADR 0075) stay `ready` while
    // the agent works; reading past them keeps a page of held work from
    // hiding the rows behind it (#957).
    let page = self.options.queue.ready_batch_size;
    let held_count = u32::try_from(held.len()).unwrap_or(u32::MAX);
    let mut tickets = self
        .control_plane
        .tickets
        .ready_workflow_tickets(
            job_id,
            workflow_id,
            self.control_plane.clock().now(),
            page.saturating_add(held_count),
        )
        .await?;
    tickets.retain(|ticket| !held.contains_key(&ticket.id));
    tickets.truncate(usize::try_from(page).unwrap_or(usize::MAX));
    Ok(tickets)
}
```

5. Implement `mod.rs::dispatch_ready_tickets`:
   - Pass `&state.node_local_outstanding`.
   - Add `let mut batch_held_new_work = false;` and set it in the `NodeLocalDispatched` arm.
     Append to that arm's comment: "a page that only holds work still pages on, because the next
     read skips it."
   - Change the exit to `if state.has_fatal_error() || !(batch_made_progress ||
     batch_held_new_work) { break; }`.
6. Run green. Run `just lint`, then commit as `fix(control-plane): page past held node-local
   tickets in the ready read`.

Acceptance: the test is green, and the existing node-local tests
(`cargo test -p voom-control-plane owner_node`, `envelope`) stay green.

## Task 3 — A drain-time fatal error survives cancellation

Files: `mod.rs`, `mod_test.rs`.

Verification:
- Mode: focused-test.
  - Contract: `finish_cancelled_after_drain` returns the fatal error recorded while draining,
    with `Fatal` disposition, and does not fail the job.
  - Test: `fatal_drain_error_survives_cancellation`.
  - Red: today the source is `UserCancellation`.
  - Green: `cargo test -p voom-control-plane fatal_drain_error_survives`.

Steps:

1. Write the test, modeled on `drain_infrastructure_failure_supersedes_retained_ticket_error`:
   - Spawn `successful_dispatch_outcome()` with no registered identity.
   - Call `state.finish_cancelled_after_drain(&executor, &invocation, Instant::now())`.
   - Assert:
     - Code `Internal`, and the message contains "without a dispatch identity".
     - `error.disposition == WorkflowFailureDisposition::Fatal`.
     - `!error.job_failed`.
2. Run it and expect red.
3. Implement:

```rust
self.drain_active(executor, &drain_invocation).await;
let fatal = self.take_fatal_error();
let drain_failed = fatal.is_some();
let source = fatal.unwrap_or_else(|| {
    VoomError::UserCancellation(format!(
        "workflow {} cancelled before a pre-lease ticket failure was recorded",
        invocation.job_id
    ))
});
let mut error = self
    .finish_isolated_failure(&executor.control_plane, invocation.job_id, source, started)
    .await;
if drain_failed {
    error.disposition = WorkflowFailureDisposition::Fatal;
}
error
```

4. Run green, plus `cargo test -p voom-control-plane cancellation_between_selection`. Commit as
   `fix(control-plane): keep a drain-time fatal error when a job is cancelled`.

## Task 4 — Release guidance

File: `docs/release-process.md`. The paragraphs "What skipping the drain actually looks like" and
"The signal is therefore a failed run…", and the #484 rights-table drain list ("Until #486
lands…").

Verification:
- Mode: task-test-not-applicable.
  - Surface: operator prose.
  - Reason: no executable consumer reads it. Tasks 1–3 test the behaviour it describes.

Steps:

1. Replace those two paragraphs. The new text says:
   - The undrained ticket fails on its own, without a lease, as a `malformed_ticket_payload`
     `terminal_failure` issue. It names the ticket and the decode error.
   - Its well-formed siblings keep running under the run's failure mode. Under an `Abort`
     strategy, the job still fails once in-flight work drains.
   - The ticket's own work, and the expansion children it would have produced, are lost.
   - The drain therefore stays required, and the window should be sized so that no ticket is
     missed.
2. Remove the "#486 tracks…" sentence. In the rights-table list:
   - Drop "Until #486 lands,".
   - Replace the bullet "The executor aborts the row's workflow run." with "The executor fails the
     row alone, and its work and expansion children are lost."
   - Keep the remote-acquire and owner-local bullets.
3. Check `rg -n '#486|aborts the' docs/release-process.md`. Expect no line that describes the
   executor abort.
4. Run `just fmt-check`, then commit as `docs(release): describe per-ticket failure of an
   undrained ticket`.

## Deferrals

None.
