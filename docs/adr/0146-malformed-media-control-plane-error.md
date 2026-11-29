# ADR 0146 — Carry malformed media as a control-plane error value

## Status

Accepted

## Context

ADR 0024 added `FailureClass::MalformedMedia` and `ErrorCode::MalformedMedia`
(`MALFORMED_MEDIA`), and added no `VoomError` variant because the class "only ever travels on
the worker `ProgressFrame::Error` … never as a control-plane error value." That premise does not
hold: the workflow executor converts each terminal error frame into a `VoomError`
(`voom_error_for_failure_class`, `workflow/execution/dispatch.rs`) and returns it to the caller
as `WorkflowRunError::source`. A `MalformedMedia` frame falls through that conversion's
catch-all to `VoomError::Internal`, so the caller sees `INTERNAL` (#935).

## Decision

Add `VoomError::MalformedMedia(String)` (`malformed media: {0}`, code `MALFORMED_MEDIA`). The
frame conversion matches exhaustively on `FailureClass`, with no catch-all, so every class has
a compile-checked error value and the worker's message passes through unchanged.

This amends only ADR 0024 Decision §1's "No `VoomError::MalformedMedia` variant is added"
paragraph; the class, its retry partition, wire string and worker classification are unchanged.

## Consequences

- Callers receive `MALFORMED_MEDIA`, an existing public code; no code string changes.
- The lease failure reason for such a frame reads `malformed media: <message>`; the persisted
  class was already `MalformedMedia`.
- Readers of the returned error: CLI envelopes (`voom policy compliance`) emit
  `MALFORMED_MEDIA`; the API route keeps HTTP 500; the executor's fallback class
  (`failure_class_for_error`) becomes `MalformedMedia` instead of `WorkerCrash`.
- `VoomError::error_code` is the only exhaustive `VoomError` match: an exhaustive match
  elsewhere must name `VoomError::WorkerRetired`, and `rg -n "VoomError::WorkerRetired\b"
  crates` finds it only in tests (0182ec65). Others keep their catch-alls, including
  `policy_verify::verification_error`, which still maps unlisted codes to `VERIFICATION_FAILURE`.
- The exhaustive `FailureClass` match is deliberate: the catch-all is what hid this gap.

## Considered & rejected

- **Add one `MalformedMedia` arm to the existing `ErrorCode` match.** judgment: keeps the
  catch-all that hid this gap, so the next unmapped class regresses the same way.
- **Return `VoomError::Internal` carrying the original code.** verified: `VoomError::code()`
  derives the code from the variant (`error_code` in `crates/voom-core/src/error.rs` at
  0182ec65), so `Internal` always reports `INTERNAL`.
- **Do nothing; callers read the persisted failure class.** judgment: the returned error is the
  caller contract; a second store read to learn the code keeps the defect.
