# Plan — Preserve MALFORMED_MEDIA on workflow worker error frames (#935)

Goal: a terminal `MalformedMedia` worker error frame reaches the workflow caller as
`MALFORMED_MEDIA` with the worker's message.

Architecture: add `VoomError::MalformedMedia` in `voom-core`, and make the control-plane
frame conversion an exhaustive match on `FailureClass` so no class falls through to
`Internal`. Spec: [design](../specs/2026-11-29-malformed-media-workflow-error-design.md);
decision: [ADR 0146](../../adr/0146-malformed-media-control-plane-error.md).

Tech stack: Rust workspace, tokio, sqlx/SQLite tests, `just` guardrails.

Expected implementation size: 70–100 changed lines (S) — two production edits (~35 lines) and
three focused tests (~55 lines) from the file map below.

## Global Constraints

- Error `code` strings are public contract: add, never rename (AGENTS.md).
- Unit tests live in sibling `<source>_test.rs` files linked with `#[path]` (ADR 0004).
- Never pair tokio paused time with a real `SqlitePool` (ADR 0012).
- Workspace lints deny `unwrap`/`expect`/`panic` in production code; tests may use them as the
  surrounding test files do.
- Guardrails: `just fmt-check`, `just lint`, `just source-checks`; focused
  `cargo test -p <crate> <name>`; one final `just ci`.

## File map

| File | Change | Owns after |
|---|---|---|
| `crates/voom-core/src/error.rs` | add variant + `error_code` arm | core error vocabulary (S3) |
| `crates/voom-core/src/error_test.rs` | add S3 test | — |
| `crates/voom-control-plane/src/workflow/execution/dispatch.rs` | rewrite `voom_error_for_failure_class`; add `#[path]` test module | frame-class to error conversion (S1, S4) |
| `crates/voom-control-plane/src/workflow/execution/dispatch_test.rs` | new; S4 test | — |
| `crates/voom-control-plane/src/workflow/execution/executor/mod_test.rs` | add S1/S2 test | — |

No caller migration: `handle_terminal_frame` is the conversion's only caller. The removed
`other => VoomError::Internal` arm is the obsolete path.

## Task 1 — Core variant and workflow conversion

Fits: the whole change; one reviewable unit.

**Interfaces.** Consumes `FailureClass` (`voom_core::taxonomy::failure`, `pub const ALL:
&'static [Self]`, `pub const fn into_error_code(self) -> ErrorCode`). Produces
`VoomError::MalformedMedia(String)` and the private
`fn voom_error_for_failure_class(class: FailureClass, message: String) -> VoomError`.
Existing test helpers used unchanged: `ExecutorFixture::with_ready_tickets(usize)`,
`create_heartbeat_test_lease(&self, WorkerId) -> (TicketId, LeaseId)`, `worker_id()`,
`held_lease_count()`, `ticket_state(TicketId) -> String`,
`executor_with_options(WorkflowExecutorOptions)`, `WorkflowExecutor::ticket_failure_class`,
and `crate::workflow::execution::dispatch::consume_dispatch_stream` (all in
`executor/mod_test.rs` / `executor/errors.rs` / `dispatch.rs`).

**Verification.**

- S3 — `Mode: focused-test`. `malformed_media_error_code_string` in
  `crates/voom-core/src/error_test.rs`. Red: compile error, no variant
  `MalformedMedia` on `VoomError`. Green: `cargo test -p voom-core malformed_media_error_code_string`.
- S4 — `Mode: focused-test`. `every_failure_class_maps_to_its_error_code` in
  `dispatch_test.rs`. Red: assertion fails for `MalformedMedia` (got `Internal`). Green:
  `cargo test -p voom-control-plane every_failure_class_maps_to_its_error_code`.
- S1/S2 — `Mode: focused-test`. `malformed_media_error_frame_preserves_code_and_message` in
  `executor/mod_test.rs`. Red: `left: "INTERNAL"` vs `right: "MALFORMED_MEDIA"`. Green:
  `cargo test -p voom-control-plane malformed_media_error_frame_preserves_code_and_message`.

### Steps

1. Add to `crates/voom-core/src/error_test.rs`, directly after
   `ambiguous_worker_selection_error_code_string`:

   ```rust
   #[test]
   fn malformed_media_error_code_string() {
       let e = VoomError::MalformedMedia("moov atom not found".to_owned());
       assert_eq!(e.code(), "MALFORMED_MEDIA");
       assert_eq!(e.error_code(), ErrorCode::MalformedMedia);
       assert_eq!(e.to_string(), "malformed media: moov atom not found");
   }
   ```

   Run `cargo test -p voom-core malformed_media_error_code_string`; expect a compile error
   naming `MalformedMedia`.
2. In `crates/voom-core/src/error.rs`, after the `MalformedWorkerResult(String)` variant add:

   ```rust
   #[error("malformed media: {0}")]
   MalformedMedia(String),
   ```

   and in `error_code` after `Self::MalformedWorkerResult(_) => ErrorCode::MalformedWorkerResult,`:

   ```rust
   Self::MalformedMedia(_) => ErrorCode::MalformedMedia,
   ```

   Re-run the step 1 command; expect `1 passed`.
3. Create `crates/voom-control-plane/src/workflow/execution/dispatch_test.rs`:

   ```rust
   use super::*;

   #[test]
   fn every_failure_class_maps_to_its_error_code() {
       for &class in FailureClass::ALL {
           let error = voom_error_for_failure_class(class, "worker said no".to_owned());
           assert_eq!(error.error_code(), class.into_error_code(), "{class:?}");
           assert!(error.to_string().ends_with("worker said no"), "{class:?}: {error}");
       }
   }
   ```

   and at the bottom of `dispatch.rs`:

   ```rust
   #[cfg(test)]
   #[path = "dispatch_test.rs"]
   mod tests;
   ```

   Run the S4 command; expect failure at `MalformedMedia` with left `Internal`.
4. Replace `voom_error_for_failure_class` in `dispatch.rs` with:

   ```rust
   fn voom_error_for_failure_class(class: FailureClass, message: String) -> VoomError {
       match class {
           FailureClass::WorkerTimeout | FailureClass::ProgressTimeout => {
               VoomError::WorkerTimeout(message)
           }
           FailureClass::WorkerCrash => VoomError::WorkerCrash(message),
           FailureClass::NoEligibleWorker => VoomError::NoEligibleWorker(message),
           FailureClass::ArtifactUnavailable => VoomError::ArtifactUnavailable(message),
           FailureClass::ArtifactChecksumMismatch => VoomError::ArtifactChecksumMismatch(message),
           FailureClass::ExternalSystemUnavailable => VoomError::ExternalSystemUnavailable(message),
           FailureClass::ExternalSystemRateLimited => VoomError::ExternalSystemRateLimited(message),
           FailureClass::VerificationFailure => VoomError::VerificationFailure(message),
           FailureClass::BackupFailure => VoomError::BackupFailure(message),
           FailureClass::CommitFailure => VoomError::CommitFailure(message),
           FailureClass::PolicyParseError => VoomError::PolicyParseError(message),
           FailureClass::PolicyValidationError => VoomError::PolicyValidationError(message),
           FailureClass::MissingCapability => VoomError::MissingCapability(message),
           FailureClass::MalformedWorkerResult => VoomError::MalformedWorkerResult(message),
           FailureClass::UserCancellation => VoomError::UserCancellation(message),
           FailureClass::MalformedMedia => VoomError::MalformedMedia(message),
           FailureClass::StaleIdentityEvidence => VoomError::StaleIdentityEvidence(message),
           FailureClass::ClosureResolutionIncomplete => {
               VoomError::ClosureResolutionIncomplete(message)
           }
           FailureClass::BlockedByActiveUseLease => VoomError::BlockedByUseLease(message),
           FailureClass::ApprovalRequired => VoomError::ApprovalRequired(message),
           FailureClass::PriorityPolicyConflict => VoomError::PriorityPolicyConflict(message),
           FailureClass::AmbiguousWorkerSelection => VoomError::AmbiguousWorkerSelection(message),
       }
   }
   ```

   If `ErrorCode` is no longer used in `dispatch.rs`, drop it from the `voom_core` import.
   Re-run the S4 command; expect `1 passed`.
5. Add to `executor/mod_test.rs` after `heartbeat_cancellation_preserves_partial_frame`:

   ```rust
   /// A worker that rejects corrupt input must reach the workflow caller as
   /// MALFORMED_MEDIA with its diagnostic, not as INTERNAL (#935, ADR 0146).
   #[tokio::test]
   async fn malformed_media_error_frame_preserves_code_and_message() {
       let fixture = ExecutorFixture::with_ready_tickets(0).await;
       let (ticket_id, lease_id) = fixture
           .create_heartbeat_test_lease(fixture.worker_id())
           .await;
       let frame = ProgressFrame::Error {
           lease_id,
           seq: 0,
           emitted_at: T0,
           class: FailureClass::MalformedMedia,
           code: ErrorCode::MalformedMedia,
           message: "Invalid data found when processing input".to_owned(),
           payload: None,
       };
       let mut bytes = serde_json::to_vec(&frame).unwrap();
       bytes.push(b'\n');
       let (input, mut output) = tokio::io::duplex(4096);
       output.write_all(&bytes).await.unwrap();
       output.shutdown().await.unwrap();
       let dispatch = DispatchStream {
           response: OperationResponse {
               lease_id,
               accepted_at: T0,
           },
           frames: NdjsonReader::new(
               Box::pin(input) as Pin<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
               lease_id,
           ),
       };

       let error = crate::workflow::execution::dispatch::consume_dispatch_stream(
           &fixture.cp,
           lease_id,
           OperationKind::HashFile,
           dispatch,
           WorkflowExecutorOptions::for_tests()
               .dispatch_options()
               .stream_options(),
       )
       .await
       .unwrap_err();

       assert_eq!(error.code(), "MALFORMED_MEDIA");
       assert_eq!(
           error.to_string(),
           "malformed media: Invalid data found when processing input"
       );
       assert_eq!(fixture.held_lease_count().await, 0);
       assert_eq!(fixture.ticket_state(ticket_id).await, "failed");
       let executor = fixture.executor_with_options(WorkflowExecutorOptions::for_tests());
       assert_eq!(
           executor.ticket_failure_class(ticket_id).await.unwrap(),
           Some(FailureClass::MalformedMedia)
       );
   }
   ```

   Verify red by temporarily restoring the old `other => VoomError::Internal` behaviour for
   `MalformedMedia` (map it to `VoomError::Internal(message)`), run the S1/S2 command and
   observe `left: "INTERNAL"`; revert, re-run, expect `1 passed`.
6. Run `just fmt-check`, `just lint`, `just source-checks`; all exit 0. Commit:
   `fix(control-plane): preserve MALFORMED_MEDIA from worker error frames`.

**Acceptance.** S1–S4 tests pass; no existing test changes; `rg -n "unsupported worker
failure code" crates` returns nothing.

**Rollback.** Revert the commit; no persisted shape changes.
