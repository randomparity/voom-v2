# ADR 0146 — Carry malformed media as a control-plane error value

## Status

Accepted

## Context

ADR 0024 added the permanent `FailureClass::MalformedMedia` and its 1:1 `ErrorCode::MalformedMedia`
(`MALFORMED_MEDIA`). It also decided that no `VoomError::MalformedMedia` variant is added, because
the class "only ever travels on the worker `ProgressFrame::Error` (class + code), never as a
control-plane error value."

That premise does not hold. The workflow executor converts every terminal `ProgressFrame::Error`
into a `VoomError` and returns it to the workflow caller as `WorkflowRunError::source`
(`voom_error_for_failure_class` in `workflow/execution/dispatch.rs`). With no variant to map to,
a `MalformedMedia` frame falls through to `VoomError::Internal`, so the caller sees `INTERNAL`
and a message prefixed `unsupported worker failure code`. Issue #935 reports this.

## Decision

Add `VoomError::MalformedMedia(String)`, displayed as `malformed media: {0}`, whose
`error_code()` is `ErrorCode::MalformedMedia`. The workflow terminal-frame conversion maps a
`MalformedMedia` frame to it, carrying the worker's message unchanged.

The conversion matches on `FailureClass` exhaustively rather than on the derived `ErrorCode`
with a catch-all `Internal` arm. Every failure class then has a compile-checked control-plane
error, and a future class cannot silently degrade to `INTERNAL`.

This amends only ADR 0024 Decision §1's "No `VoomError::MalformedMedia` variant is added"
paragraph. The class, its non-retriable partition, its wire string, and the worker-side
classification are unchanged.

## Consequences

- Workflow callers receive `MALFORMED_MEDIA` for a terminal malformed-media frame. The code
  string already existed as public contract (ADR 0024); no existing code string changes.
- The lease failure reason recorded for such a frame becomes `malformed media: <message>`
  instead of `internal error: unsupported worker failure code MalformedMedia: <message>`.
  The persisted failure class was already `MalformedMedia`.
- `VoomError` gains a variant. Its only exhaustive match is `VoomError::error_code`; other
  matches use catch-all arms and keep their current fallbacks.
- `ProgressTimeout` keeps mapping to `VoomError::WorkerTimeout`, matching its wire alias.

## Considered & rejected

- **Add only a `MalformedMedia` arm to the existing `ErrorCode` match.** judgment: fixes this
  class but keeps the catch-all that hid the gap, so the next class added without an arm
  regresses the same way.
- **Return a generic `VoomError::Internal` carrying the original code.** verified:
  `VoomError::code()` derives the code from the variant (`crates/voom-core/src/error.rs`,
  `error_code` match), so `Internal` always reports `INTERNAL`; the caller still loses the code.
- **Do nothing; callers read the persisted failure class.** judgment: the workflow API's error
  value is the caller contract, and requiring a second store read to learn the real code keeps
  the reported defect.
