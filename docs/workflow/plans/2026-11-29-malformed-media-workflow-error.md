# Plan — Preserve MALFORMED_MEDIA on workflow worker error frames (#935)

Goal: a terminal `MalformedMedia` error frame reaches the workflow caller as `MALFORMED_MEDIA`
with the worker's message. Architecture: a new `VoomError` variant in `voom-core` and an
exhaustive `FailureClass` match in the control-plane frame conversion. Spec:
[design](../specs/2026-11-29-malformed-media-workflow-error-design.md). Stack: Rust, tokio, sqlx.

Expected implementation size: 75–100 changed lines (S) — two production edits (~35) and three
tests (~55) from the file map.

## Global Constraints

- Error `code` strings are public contract: add, never rename (AGENTS.md).
- Unit tests live in sibling `<source>_test.rs` files linked by `#[path]` (ADR 0004).
- Never pair tokio paused time with a real `SqlitePool` (ADR 0012).
- Guardrails: focused `cargo test -p <crate> <name>`, `just fmt-check`, `just lint`,
  `just source-checks`; one final `just ci`.

## File map

- `crates/voom-core/src/error.rs` — variant and `error_code` arm (S3).
- `crates/voom-core/src/error_test.rs` — S3 test.
- `crates/voom-control-plane/src/workflow/execution/dispatch.rs` — exhaustive conversion and
  `#[path]` test module (S1, S4); its only caller `handle_terminal_frame` needs no migration.
- `crates/voom-control-plane/src/workflow/execution/dispatch_test.rs` — new; S4 test.
- `crates/voom-control-plane/src/workflow/execution/executor/mod_test.rs` — S1/S2 test.

## Task 1 — Variant, conversion, and regressions

**Interfaces.** Consumes `FailureClass::ALL: &'static [FailureClass]` and
`FailureClass::into_error_code(self) -> ErrorCode` (`crates/voom-core/src/taxonomy/failure.rs`);
from `executor/mod_test.rs`: `ExecutorFixture::with_ready_tickets(usize)`,
`create_heartbeat_test_lease(WorkerId) -> (TicketId, LeaseId)`, `worker_id()`,
`held_lease_count() -> i64`, `ticket_state(TicketId) -> String`,
`executor_with_options(WorkflowExecutorOptions) -> WorkflowExecutor`, `T0`; and
`WorkflowExecutor::ticket_failure_class(TicketId)` (`executor/errors.rs`). Produces
`VoomError::MalformedMedia(String)`.

**Verification.**

- S3 `focused-test`: `malformed_media_error_code_string`; red: no variant `MalformedMedia`;
  green: `cargo test -p voom-core malformed_media_error_code_string`.
- S4 `focused-test`: `every_failure_class_maps_to_its_error_code`; red: `MalformedMedia` gives
  `Internal`; green: `cargo test -p voom-control-plane every_failure_class_maps_to_its_error_code`.
- S1/S2 `focused-test`: `malformed_media_error_frame_preserves_code_and_message`; red:
  `left: "INTERNAL"`; green: `cargo test -p voom-control-plane malformed_media_error_frame`.

### Steps

1. In `error_test.rs`, after `ambiguous_worker_selection_error_code_string`, add the test below;
   run the S3 command and expect a compile error naming `MalformedMedia`.

   ```rust
   #[test]
   fn malformed_media_error_code_string() {
       let e = VoomError::MalformedMedia("moov atom not found".to_owned());
       assert_eq!(e.code(), "MALFORMED_MEDIA");
       assert_eq!(e.error_code(), ErrorCode::MalformedMedia);
       assert_eq!(e.to_string(), "malformed media: moov atom not found");
   }
   ```

2. In `error.rs`, after `MalformedWorkerResult(String),` add
   `#[error("malformed media: {0}")] MalformedMedia(String),` (attribute on its own line) and,
   in `error_code`, `Self::MalformedMedia(_) => ErrorCode::MalformedMedia,`. S3 passes.
3. Create `dispatch_test.rs` and link it from the bottom of `dispatch.rs` with
   `#[cfg(test)] #[path = "dispatch_test.rs"] mod tests;`. Run S4; expect red.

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

4. Replace `voom_error_for_failure_class` with the exhaustive match; drop `ErrorCode` from the
   `voom_core` import if it becomes unused. S4 passes.

   ```rust
   fn voom_error_for_failure_class(class: FailureClass, message: String) -> VoomError {
       use FailureClass as C;
       match class {
           C::WorkerTimeout | C::ProgressTimeout => VoomError::WorkerTimeout(message),
           C::WorkerCrash => VoomError::WorkerCrash(message),
           C::NoEligibleWorker => VoomError::NoEligibleWorker(message),
           C::ArtifactUnavailable => VoomError::ArtifactUnavailable(message),
           C::ArtifactChecksumMismatch => VoomError::ArtifactChecksumMismatch(message),
           C::ExternalSystemUnavailable => VoomError::ExternalSystemUnavailable(message),
           C::ExternalSystemRateLimited => VoomError::ExternalSystemRateLimited(message),
           C::VerificationFailure => VoomError::VerificationFailure(message),
           C::BackupFailure => VoomError::BackupFailure(message),
           C::CommitFailure => VoomError::CommitFailure(message),
           C::PolicyParseError => VoomError::PolicyParseError(message),
           C::PolicyValidationError => VoomError::PolicyValidationError(message),
           C::MissingCapability => VoomError::MissingCapability(message),
           C::MalformedWorkerResult => VoomError::MalformedWorkerResult(message),
           C::UserCancellation => VoomError::UserCancellation(message),
           C::MalformedMedia => VoomError::MalformedMedia(message),
           C::StaleIdentityEvidence => VoomError::StaleIdentityEvidence(message),
           C::ClosureResolutionIncomplete => VoomError::ClosureResolutionIncomplete(message),
           C::BlockedByActiveUseLease => VoomError::BlockedByUseLease(message),
           C::ApprovalRequired => VoomError::ApprovalRequired(message),
           C::PriorityPolicyConflict => VoomError::PriorityPolicyConflict(message),
           C::AmbiguousWorkerSelection => VoomError::AmbiguousWorkerSelection(message),
       }
   }
   ```

5. In `executor/mod_test.rs`, after `heartbeat_cancellation_preserves_partial_frame`, add the
   test below. Prove it bites: map `C::MalformedMedia` to `VoomError::Internal(message)`, run,
   see `left: "INTERNAL"`, revert, run green.

   ```rust
   /// Corrupt input must reach the workflow caller as MALFORMED_MEDIA with the
   /// worker's diagnostic, not INTERNAL (#935, ADR 0146).
   #[tokio::test]
   async fn malformed_media_error_frame_preserves_code_and_message() {
       let fixture = ExecutorFixture::with_ready_tickets(0).await;
       let (ticket_id, lease_id) = fixture.create_heartbeat_test_lease(fixture.worker_id()).await;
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
           response: OperationResponse { lease_id, accepted_at: T0 },
           frames: NdjsonReader::new(
               Box::pin(input) as Pin<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
               lease_id,
           ),
       };
       let options = WorkflowExecutorOptions::for_tests();
       let error = crate::workflow::execution::dispatch::consume_dispatch_stream(
           &fixture.cp,
           lease_id,
           OperationKind::HashFile,
           dispatch,
           options.dispatch_options().stream_options(),
       )
       .await
       .unwrap_err();

       assert_eq!(error.code(), "MALFORMED_MEDIA");
       assert_eq!(error.to_string(), "malformed media: Invalid data found when processing input");
       assert_eq!(fixture.held_lease_count().await, 0);
       assert_eq!(fixture.ticket_state(ticket_id).await, "failed");
       let executor = fixture.executor_with_options(options);
       let class = executor.ticket_failure_class(ticket_id).await.unwrap();
       assert_eq!(class, Some(FailureClass::MalformedMedia));
   }
   ```

6. Run `just fmt` then `just fmt-check`, `just lint`, `just source-checks` (all exit 0) and
   commit `fix(control-plane): preserve MALFORMED_MEDIA from worker error frames`.

**Acceptance.** S1–S4 green; no existing test edited; `rg -n "unsupported worker failure code"
crates` finds nothing. **Rollback.** Revert the commit; no persisted shape changes.
