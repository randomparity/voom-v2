# Plan — fail an undecodable ready workflow ticket without a lease (#956)

**Goal:** add `ControlPlane::fail_undecodable_workflow_ticket`, the lease-free terminal writer
specified in [the design](../specs/2026-11-29-undecodable-ticket-terminal-design.md) and
[ADR 0149](../../adr/0149-lease-free-undecodable-ticket-failure.md).

**Architecture:** the change has three layers.
- `voom-core` gains one failure class, plus its error code and error value.
- `voom-store` gains three transaction-scoped reads: concluded lease, terminal-issue provenance,
  and latest ticket failure event.
- A new `voom-control-plane` case module holds the writer. It composes those reads with the
  existing pre-lease terminal transition, the ADR 0018 issue opener and `ticket_job_cancelled_in_tx`.

**Tech stack:** Rust, tokio, sqlx/SQLite.

Expected implementation size: 230–330 changed lines (M) — the file map below: about 60 for
taxonomy, 70 for store reads and 120 for the writer, excluding tests.

## Global Constraints

- Unit tests go in sibling `<source>_test.rs` files linked with `#[path]`
  (`just check-test-layout`).
- Open transactions only through the `voom_store::tx` helpers. The writer uses
  `begin_read_then_write`, because it reads before it writes (ADR 0083).
- Values read from SQLite are untrusted: malformed or contradictory rows are
  `VoomError::Database`, never absence or `Conflict`.
- Clippy is pedantic with `panic`, `unwrap` and `expect` denied outside tests; lines are 100
  columns.
- No migration, no new dependency, and no change to existing public error-code strings.

## File map

| File | Change |
|---|---|
| `crates/voom-core/src/taxonomy/failure.rs` (+`_test`) | new class, `ALL`, wire string, retry, code maps |
| `crates/voom-core/src/error.rs` (+`_test`) | `ErrorCode` + `VoomError` variant |
| `crates/voom-api/src/lib.rs`, `crates/voom-cli/src/commands/system/health.rs` | one arm each |
| `crates/voom-conformance/src/failure_taxonomy.rs` | registry entry |
| `crates/voom-control-plane/src/workflow/execution/dispatch.rs` | one arm |
| `crates/voom-store/src/repo/execution/leases.rs` (+`_test`) | `concluded_lease_for_ticket_in_tx` |
| `crates/voom-store/src/repo/issues.rs` (+`_test`) | `TerminalFailureProvenance` read |
| `crates/voom-store/src/repo/audit/events.rs` (+`_test`) | `latest_ticket_failure_in_tx` |
| `crates/voom-control-plane/src/cases/execution/undecodable_tickets.rs` (+`_test`), `mod.rs` | writer |
| `crates/voom-control-plane/src/lib.rs`, `tests/capability_api.rs` | re-export + nameable check (the test is the re-export's proof; precedent `PreLeaseFailureOutcome`) |

## Task 1 — Taxonomy: `MalformedTicketPayload`

**Interfaces.**
- Produces `FailureClass::MalformedTicketPayload`, `ErrorCode::MalformedTicketPayload` and
  `VoomError::MalformedTicketPayload(String)`.
- Later tasks use the class only.

**Verification.**
- Contract: the class round-trips through its wire string and error code, and is non-retriable.
  - Mode: focused-test.
  - Test: `failure_test.rs::malformed_ticket_payload_is_non_retriable_and_round_trips`.
  - Red: compile error (no variant).
  - Green: `cargo test -p voom-core malformed_ticket_payload`.
- Contract: the conformance registry still validates.
  - Mode: focused-test.
  - Test: the existing `failure_taxonomy_test` registry-complete case.
  - Red: `Missing { [MalformedTicketPayload] }` once the class exists without an entry.
  - Green: `cargo test -p voom-conformance failure_taxonomy`.

Steps:

1. Add the test to `crates/voom-core/src/taxonomy/failure_test.rs`, and raise
   `all_contains_every_failure_class_once` to `24` with a `contains` line:

   ```rust
   #[test]
   fn malformed_ticket_payload_is_non_retriable_and_round_trips() {
       let class = FailureClass::MalformedTicketPayload;
       assert_eq!(class.as_str(), "malformed_ticket_payload");
       assert_eq!(FailureClass::from_wire_str("malformed_ticket_payload"), Some(class));
       assert_eq!(class.retry_class(), FailureRetryClass::NonRetriable);
       assert_eq!(class.into_error_code(), ErrorCode::MalformedTicketPayload);
       assert_eq!(FailureClass::from_error_code(ErrorCode::MalformedTicketPayload), Some(class));
       assert_eq!(ErrorCode::MalformedTicketPayload.as_str(), "MALFORMED_TICKET_PAYLOAD");
       assert_eq!(
           VoomError::MalformedTicketPayload("x".into()).error_code(),
           ErrorCode::MalformedTicketPayload
       );
   }
   ```

   (Import `crate::VoomError` in the test if it is not already in scope.) Run it and expect a
   compile failure.
2. Add the variant after `MalformedMedia` in `failure.rs`, in the enum (with a comment: a
   stored ticket payload the control plane cannot decode), in `ALL`, in `as_str`
   (`"malformed_ticket_payload"`), in the `NonRetriable` arm of `retry_class`, and in both code
   maps. Update the module comment's count to "seven non-retriable … twenty-four in total".
3. In `error.rs`, add `ErrorCode::MalformedTicketPayload` after `MalformedMedia` in the enum,
   `ALL` and `as_str` (`"MALFORMED_TICKET_PAYLOAD"`). Add
   `#[error("malformed ticket payload: {0}")] MalformedTicketPayload(String)` to `VoomError`
   and its `error_code` arm.
4. Add `| ErrorCode::MalformedTicketPayload` next to `ErrorCode::MalformedMedia` in
   `voom-api/src/lib.rs` and `voom-cli/src/commands/system/health.rs`. Add
   `C::MalformedTicketPayload => VoomError::MalformedTicketPayload(message),` to
   `voom_error_for_failure_class` in `dispatch.rs`. Add
   `entry("failure_taxonomy_malformed_ticket_payload", FailureClass::MalformedTicketPayload,
   PlannedCoverageSource::SyntheticFrame)` after the malformed-media entry in the conformance
   registry.
5. Run `cargo test -p voom-core taxonomy` and `cargo test -p voom-conformance` and expect both
   to pass. Run `cargo check --workspace --all-targets` and expect no non-exhaustive-match
   error. Commit.

## Task 2 — Store reads

**Interfaces.** This task produces three reads, all on the caller's transaction:

```rust
// leases.rs, impl SqliteLeaseRepo
pub async fn concluded_lease_for_ticket_in_tx(&self, tx: &mut Transaction<'_, Sqlite>,
    ticket_id: TicketId) -> Result<Option<(LeaseId, ReleaseReason)>, VoomError>;
// issues.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalFailureProvenance { pub issue_id: IssueId, pub lease_id: Option<LeaseId> }
pub async fn terminal_failure_provenance_in_tx(&self, tx: &mut Transaction<'_, Sqlite>,
    ticket_id: TicketId) -> Result<Option<TerminalFailureProvenance>, VoomError>;
// events.rs, impl SqliteEventRepo
pub async fn latest_ticket_failure_in_tx(&self, tx: &mut Transaction<'_, Sqlite>,
    ticket_id: TicketId) -> Result<Option<EventEnvelope>, VoomError>;
```

**Verification.**
- Contract: a concluded lease is found and other release reasons are ignored.
  - Mode: focused-test.
  - Test: `leases_test.rs::concluded_lease_reports_success_or_terminal_history_only`.
  - Red: compile error.
  - Green: `cargo test -p voom-store concluded_lease`.
- Contract: the provenance read accepts a ticket-only or ticket+lease link set. It returns `None`
  without an issue, and reports a database error for an extra ticket link, a foreign ticket
  link or an unknown link type.
  - Mode: focused-test.
  - Test: `issues_test.rs::terminal_failure_provenance_*`.
  - Red: compile error.
  - Green: `cargo test -p voom-store terminal_failure_provenance`.
- Contract: the in-transaction event read sees an uncommitted append in the same transaction.
  - Mode: focused-test.
  - Test: `events_test.rs::latest_ticket_failure_in_tx_reads_the_callers_transaction`.
  - Red: compile error.
  - Green: `cargo test -p voom-store latest_ticket_failure`.

Steps:

1. Write the three tests.
   - Leases: seed a ticket and worker with the existing `leases_test.rs` helpers. Insert rows
     with raw SQL that cover `failed_retriable`, `issuer_lost`, `force_released`, then
     `released`. Expect `Some((id_of_released, ReleaseReason::Released))`. Expect `None` when
     only the first three exist.
   - Issues: open one issue with `open_terminal_failure_in_tx`, with and without `lease_id`,
     and assert the provenance. Then insert one extra `ticket` link (target `99`) or one
     `worker` link with raw SQL and assert `VoomError::Database`.
   - Events: in one `pool.begin()` test transaction, append a `TicketFailedTerminal` with
     `append_in_tx`, then read it with `latest_ticket_failure_in_tx` before commit.
2. Implement `concluded_lease_for_ticket_in_tx`:

   ```rust
   let row: Option<(i64, String)> = sqlx::query_as(
       "SELECT id, release_reason FROM leases WHERE ticket_id = ? \
        AND release_reason IN ('released', 'failed_terminal') ORDER BY id LIMIT 1",
   )
   .bind(i64_from_u64(ticket_id.0, concat!(module_path!(), ": ticket_id"))?)
   .fetch_optional(&mut **tx).await
   .map_err(|e| VoomError::database_context("concluded lease for ticket", e))?;
   row.map(|(id, reason)| Ok((LeaseId(u64_from_i64(id, "leases.id")?), ReleaseReason::parse(&reason)?)))
       .transpose()
   ```

3. Implement `terminal_failure_provenance_in_tx`. Use `select_terminal_failure_id(tx,
   &terminal_failure_dedupe_key(ticket_id))`, returning `None` when absent. Then
   `SELECT link_type, target_type, target_id FROM issue_links WHERE issue_id = ? ORDER BY id`.
   For each row, treat `link_type != target_type` as a database error. Collect `ticket` targets
   and `lease` targets, and treat any other type as a database error. Require exactly one
   ticket target equal to `ticket_id` and at most one lease target; otherwise return
   `VoomError::database("terminal_failure issue {id} for ticket {t} has links …")`. Convert
   ids with `u64_from_i64`.
4. In `events.rs`, move the body of `latest_ticket_failure` into
   `async fn latest_ticket_failure_with<'e, E: sqlx::SqliteExecutor<'e>>(executor: E,
   ticket_id: TicketId)`. Make `latest_ticket_failure` pass `&self.pool`, and make the new
   `latest_ticket_failure_in_tx` pass `&mut **tx`.
5. Run the three focused commands and expect them to pass. Commit.

## Task 3 — Writer

**Interfaces.**
- Consumes Task 1's class and Task 2's three reads.
- Consumes the existing private helpers in `cases/execution/tickets.rs`, widened to
  `pub(super)`: `transition_pre_lease_failure_ticket(tx, &Ticket, next_attempt: u32,
  terminal: bool, now) -> Result<Ticket>`, `emit_pre_lease_failure_event(tx, &Ticket,
  terminal: bool, reason: &str, FailureClass, now) -> Result<Option<IssueId>>` (changed from
  `Result<()>` to return the opened issue id) and
  `require_no_held_lease(tx, TicketId)`. It also consumes `ticket_job_cancelled_in_tx`,
  `SqliteLeaseRepo::has_held_for_ticket_in_tx`, `WorkflowTicketPayload::parse_ticket`,
  `append_event` and `commit_tx`.
- Produces `UndecodableTicketOutcome` and `fail_undecodable_workflow_ticket` (signatures in the
  design). Both are re-exported in `lib.rs` `pub mod execution`. #957 relies on them.

**Verification.** Each entry is a focused test in `undecodable_tickets_test.rs`. The green
command is `cargo test -p voom-control-plane undecodable`.
- Contract: success.
  - Test: `fails_an_undecodable_ticket_terminally_without_a_lease`.
  - Asserts: `Failed`, state `failed`, `attempt == 1`, zero leases, one terminal event whose
    class is `MalformedTicketPayload` and whose `issue_id` matches, and issue links
    `[("ticket", id)]`. A decodable sibling in the same job and workflow stays `ready`.
  - Red: compile error.
- Contract: replay.
  - Test: `replay_returns_already_failed_and_writes_nothing`.
  - Asserts: `AlreadyFailed` with the same `issue_id`, and event and issue counts unchanged.
- Contract: cancellation first.
  - Test: `cancelled_job_leaves_the_ticket_unchanged`.
  - Asserts: `JobCancelled`, state `ready`, `attempt == 0`, no events and no issues.
- Contract: the writer refuses without mutation.
  - Test: `refuses_without_mutation`.
  - Cases: a decodable payload, the wrong job, the wrong `workflow_id`, a held lease,
    `now < next_eligible_at` and a `pending` ticket each return `Conflict`.
  - Asserts: the ticket row is unchanged.
- Contract: a ready ticket with contradictory history is corruption.
  - Test: `ready_ticket_with_concluded_lease_is_database_error`.
  - Setup: insert a `released`/`released` lease row with raw SQL.
  - Asserts: `VoomError::Database` and the row is unchanged.
- Contract: a failed ticket with bad evidence is corruption. The events table is append-only
  (trigger `events_no_delete`), so every case seeds state with raw SQL or `append_in_tx`
  instead of deleting events.
  - Test: `failed_ticket_without_contained_evidence_is_database_error`. Each case below must
    return `Database`:
    - The ticket was moved to `failed` with a raw `UPDATE` and has no failure event.
    - The latest failure event is retriable.
    - The terminal event of this class has `issue_id: None`.
    - The terminal event names an issue that does not exist.
    - The event's issue id differs from the provenance issue id.
    - After a successful call, a lease link is inserted on the issue.
    - After a successful call, a `released`/`released` lease row is inserted.
  - Test: `failed_by_another_class_is_conflict`. A ticket failed with
    `AmbiguousWorkerSelection` through `record_pre_lease_ticket_failure` must return
    `Conflict`.
  - Test: `missing_ticket_is_not_found`.

Steps:

1. Write `undecodable_tickets_test.rs`.
   - The helper `undecodable_ticket(cp)` opens a job and creates a ticket of kind
     `synthetic.workflow.operation.transcode_audio` with `job_id` and payload
     `{"workflow_id": "wf"}`. That payload fails `parse_ticket` on missing fields. The ticket
     uses `max_attempts: 3`, is marked ready at `T0`, and is returned.
   - The decodable variant sets the payload to `WorkflowTicketPayload::new_for_test("wf", "plan",
     "audio", "file-000", OperationKind::TranscodeAudio, json!({"operation": "transcode_audio",
     "path": "/library/file-000.mkv"})).to_ticket_payload().unwrap()`.
   - Reuse the `cases::{cp, issue_link_targets, terminal_failure_issues}` helpers and the
     event-list pattern from `tickets_test.rs`.
2. In `tickets.rs`, make `require_no_held_lease`, `transition_pre_lease_failure_ticket` and
   `emit_pre_lease_failure_event` `pub(super)`.
3. Create `undecodable_tickets.rs`. `fail_undecodable_workflow_ticket` opens
   `begin_read_then_write(&self.pool, "tickets: fail_undecodable_workflow_ticket")`. It loads
   the ticket (`NotFound`), checks scope (`Conflict`) and decodes (`Conflict` if `Ok`). It then
   matches on state: `Ready` goes to `fail_ready_in_tx`, `Failed` goes to
   `verify_contained_in_tx`, and anything else is `Conflict`.
   - `fail_ready_in_tx` runs these steps in order:
     1. `require_no_held_lease`.
     2. The eligibility check (`Conflict`).
     3. `reject_concluded_lease` (`Database`).
     4. `ticket_job_cancelled_in_tx`, which returns `JobCancelled`.
     5. `attempt.checked_add(1)` (`Internal` on overflow).
     6. `transition_pre_lease_failure_ticket(tx, &ticket, next_attempt, true, now)`.
     7. `emit_pre_lease_failure_event(tx, &failed, true, &reason, MalformedTicketPayload, now)`,
        which now returns the `Option<IssueId>` it opened (`Some` on the terminal branch, so
        `None` here is `Internal`). The existing caller ignores it.
     8. `commit_tx`, which returns `Failed`.
   - `verify_contained_in_tx` reads the latest failure event and applies the design's replay
     rules (step 5). It then calls `reject_concluded_lease` and returns `AlreadyFailed`.
   - Register `pub(crate) mod undecodable_tickets;` in `cases/execution/mod.rs`. Add
     `pub use crate::cases::execution::undecodable_tickets::UndecodableTicketOutcome;` to
     `lib.rs`, and `assert_nameable::<UndecodableTicketOutcome>()` to
     `tests/capability_api.rs`.
4. Run `cargo test -p voom-control-plane undecodable` and expect all eight tests to pass. Run
   `just lint` and expect it to pass. Commit.
5. Final gate: run `just ci` and expect exit 0.

Rollback: revert the three task commits. The change has no persisted state beyond rows that
tests create.
