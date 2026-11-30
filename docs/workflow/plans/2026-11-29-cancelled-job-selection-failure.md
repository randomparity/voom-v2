# Plan — cancelled-job guard for pre-lease selection failures (issue #937)

Goal: a pre-lease selection failure recorded after its job's cancellation writes nothing and
ends the workflow run as a user cancellation.
Architecture: an in-transaction job-state guard inside `record_pre_lease_ticket_failure`, a
two-variant `PreLeaseFailureOutcome`, and a new `SpawnOutcome::JobCancelled` that `drive_run`
turns into a drained `UserCancellation` exit. Spec:
`docs/workflow/specs/2026-11-29-cancelled-job-selection-failure-design.md`.
Tech stack: Rust, tokio, sqlx/SQLite.

Expected implementation size: 180–240 changed lines (M) — three tasks below: ~15 store, ~90
writer/tests, ~110 executor/tests.

## Global Constraints

- Open transactions only through `voom_store::tx` helpers; the guard reuses the writer's
  existing `begin_read_then_write` transaction (ADR 0083/0086).
- Unit tests live in sibling `<source>_test.rs` files; DB tests run on real time (no
  `tokio::time::pause`).
- Values read from SQLite are untrusted: a missing job row is `VoomError::Database`.
- No schema change, no ADR, no migration.
- Guardrails: `cargo test -p <crate> <name>`, `just fmt-check`, `just lint`,
  `just source-checks`, final `just ci`.

## File map

| File | Change |
|---|---|
| `crates/voom-store/src/repo/execution/jobs.rs` (+ `_test.rs`) | add `get_in_tx` |
| `crates/voom-control-plane/src/cases/execution/tickets.rs` (+ `_test.rs`) | enum outcome, guard helper, writer guard |
| `crates/voom-control-plane/src/workflow/execution/executor/spawn.rs` | `SpawnOutcome::JobCancelled`, outcome mapping, test seam |
| `crates/voom-control-plane/src/workflow/execution/executor/mod.rs` (+ `mod_test.rs`) | seam option, `job_cancelled` flag, cancelled exit |

`lib.rs` and `tests/capability_api.rs` need no edit: the re-export names the type, not its
shape.

## Task 1 — `SqliteJobRepo::get_in_tx`

Interfaces: produces `pub async fn get_in_tx(&self, tx: &mut sqlx::Transaction<'_,
sqlx::Sqlite>, id: JobId) -> Result<Option<Job>, VoomError>`.

Verification: `focused-test` — `jobs_test.rs::get_in_tx_observes_state_inside_the_transaction`;
red: compile error (no `get_in_tx`); green: `cargo test -p voom-store get_in_tx_observes`.

1. Test (append to `jobs_test.rs`):
   ```rust
   #[tokio::test]
   async fn get_in_tx_observes_state_inside_the_transaction() {
       let (pool, _tmp) = pool().await;
       let repo = SqliteJobRepo::new(pool.clone());
       let job = repo.create(sample_new_job()).await.unwrap();
       let mut tx = crate::tx::begin_write_first(&pool, "jobs_test: get_in_tx").await.unwrap();
       repo.cancel_in_tx(&mut tx, job.id, OffsetDateTime::UNIX_EPOCH).await.unwrap();
       let seen = repo.get_in_tx(&mut tx, job.id).await.unwrap().expect("present");
       assert_eq!(seen.state, JobState::Cancelled, "the read must see its own transaction");
       assert!(repo.get_in_tx(&mut tx, JobId(job.id.0 + 1)).await.unwrap().is_none());
   }
   ```
2. Implement after `get` in `jobs.rs`, same SELECT, executing on `&mut **tx`, context
   `"jobs get_in_tx"`, mapping with `row_to_job`.

## Task 2 — guard and enum outcome in the writer

Interfaces: consumes Task 1. Produces
`pub enum PreLeaseFailureOutcome { Recorded { ticket: Ticket, terminal: bool }, JobCancelled { ticket: Ticket } }`
and `pub(crate) async fn ticket_job_cancelled_in_tx(&self, tx, ticket: &Ticket) -> Result<bool, VoomError>`.

Verification:
- `focused-test` — `pre_lease_failure_after_job_cancellation_preserves_ticket_history`: for
  both `NoEligibleWorker` and `AmbiguousWorkerSelection`, open a job (`cp.open_job`), create a
  ticket with that `job_id` and `max_attempts: 3`, mark ready, `cp.cancel_job`, record at
  `T0 + 5s`; assert `JobCancelled`, stored ticket `Ready`/attempt 0/`next_eligible_at` equal
  to before, `TicketFailedRetriable`/`TicketFailedTerminal` counts 0,
  `terminal_failure_issues` empty. Red: the writer records (attempt 1). Green:
  `cargo test -p voom-control-plane pre_lease_failure_after_job_cancellation`.
- `focused-test` — `pre_lease_failure_for_an_open_job_still_records`: same setup without the
  cancel → `Recorded { terminal: false, .. }`, attempt 1, one retriable event. Green:
  `cargo test -p voom-control-plane pre_lease_failure_for_an_open_job`.
- Existing pre-lease tests are migrated to match `Recorded` through a test helper
  `fn recorded(outcome: PreLeaseFailureOutcome) -> (Ticket, bool)` that panics on
  `JobCancelled`.

Ordering note: the crate's test target compiles only once `spawn.rs` stops reading
`outcome.terminal`, so this task also applies the `spawn.rs` mapping from Task 3 step 2
(the `SpawnOutcome::JobCancelled` variant and its `dispatch_ready_tickets` arm in `mod.rs`,
which only sets the flag). Red is observed as the cancelled test failing after the enum and
mapping compile but before the guard is inserted (step 4).

Steps:
1. Write both tests and the helper; migrate existing `outcome.ticket`/`outcome.terminal` uses.
   Add `JobState` to the `voom_store::repo::execution::jobs` imports in `tickets.rs`.
2. Replace the struct with the enum, documenting each variant.
3. Add the helper:
   ```rust
   /// Whether `ticket`'s parent job is durably cancelled, read in the caller's
   /// transaction so the answer holds until that transaction ends. A job-less
   /// ticket has no job to cancel.
   pub(crate) async fn ticket_job_cancelled_in_tx(
       &self,
       tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
       ticket: &Ticket,
   ) -> Result<bool, VoomError> {
       let Some(job_id) = ticket.job_id else {
           return Ok(false);
       };
       let job = self.jobs.get_in_tx(tx, job_id).await?.ok_or_else(|| {
           VoomError::database(format!("ticket {} references missing job {job_id}", ticket.id))
       })?;
       Ok(job.state == JobState::Cancelled)
   }
   ```
4. In the writer, after the eligibility check:
   ```rust
   if self.ticket_job_cancelled_in_tx(&mut tx, &ticket).await? {
       return Ok(PreLeaseFailureOutcome::JobCancelled { ticket });
   }
   ```
   and return `PreLeaseFailureOutcome::Recorded { ticket, terminal }` at the end. Update the
   doc comment. Confirm green, run `just lint`.

## Task 3 — executor mapping and cancelled exit

Interfaces: consumes Task 2's enum. Produces `SpawnOutcome::JobCancelled`,
`DispatchReadyOutcome::job_cancelled: bool`, `RunLoopState::finish_cancelled_after_drain`,
and `WorkflowExecutorOptions::pre_lease_record_sync: Option<CapacityDeferredTestSync>`
(test-only, `None` in `for_tests`).

Verification: `focused-test` —
`mod_test.rs::cancellation_between_selection_and_record_preserves_ticket_history`:
`ExecutorFixture::without_workers(0)` with a plan of two `simple_operation_node`s —
`hash-active` (`HashFile`) then `identify-unserved` (`IdentifyMedia`),
`max_in_flight_dispatches: 4` — and one `HashFile` worker (`FakeBehavior::Success`, capacity
1) so the hash ticket is in flight when the identify ticket fails selection. Set
`pre_lease_record_sync`, spawn
`submit_and_run_invocation_in_job(job_id, "selection-cancel", plan, AbortJob)` for a job from
`open_workflow_job`, await `observed` (5 s timeout), `cancel_job`, notify `resume`; assert
error code `UserCancellation`, `!job_failed`, `summary.failure_count == 0`, job `cancelled`,
`event_count("job.failed")` 0; the identify ticket `ready` with attempt 0 and its ordered
event kinds (`SELECT kind FROM events WHERE subject_type='ticket' AND subject_id=? ORDER BY
event_id`) exactly `["ticket.created", "ticket.ready"]`; the hash ticket `succeeded` (drained) and
`held_lease_count() == 0`. Red (after Task 2, before step 3 below): the run never returns
because the flag is ignored and dispatch re-enters; bound the await with a 10 s timeout so
red is a timeout panic. Green:
`cargo test -p voom-control-plane cancellation_between_selection_and_record`.

Steps:
1. Write the test; add the option field (`#[cfg(test)]`, `None` in `for_tests`). Confirm red.
2. `spawn.rs`: add the `SpawnOutcome::JobCancelled` variant with a doc line. Before the
   record call:
   ```rust
   #[cfg(test)]
   if let Some(sync) = &self.options.pre_lease_record_sync {
       sync.observed.notify_one();
       sync.resume.notified().await;
   }
   ```
   then map:
   ```rust
   let PreLeaseFailureOutcome::Recorded { terminal, .. } = outcome else {
       return Ok(SpawnOutcome::JobCancelled);
   };
   state.summary.failure_count += u64::from(terminal);
   if terminal { return Ok(SpawnOutcome::PreLeaseTerminal(source)); }
   return Ok(SpawnOutcome::PreLeaseRetriable);
   ```
3. `mod.rs`: add `job_cancelled: bool` to `DispatchReadyOutcome`; in `dispatch_ready_tickets`
   `Ok(SpawnOutcome::JobCancelled) => { outcome.job_cancelled = true; return outcome; }`; in
   `drive_run`, immediately after `dispatch_ready_tickets`:
   ```rust
   if dispatch.job_cancelled {
       return Err(state.finish_cancelled_after_drain(self, invocation, started).await);
   }
   ```
   and on `RunLoopState`:
   ```rust
   async fn finish_cancelled_after_drain(
       &mut self,
       executor: &WorkflowExecutor,
       invocation: &RunInvocation<'_>,
       started: Instant,
   ) -> WorkflowRunError {
       let drain_invocation = RunInvocation {
           failure_mode: RunFailureMode::ContinueIndependent,
           ..*invocation
       };
       self.drain_active(executor, &drain_invocation).await;
       let source = VoomError::UserCancellation(format!(
           "workflow {} cancelled before a scheduler selection failure was recorded",
           invocation.job_id
       ));
       self.finish_isolated_failure(&executor.control_plane, invocation.job_id, source, started)
           .await
   }
   ```
4. Confirm green; run the existing pre-lease executor tests
   (`cargo test -p voom-control-plane no_eligible_worker`), `just fmt-check`, `just lint`,
   `just source-checks`.
