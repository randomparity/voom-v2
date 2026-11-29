# Preserve MALFORMED_MEDIA on workflow worker error frames (#935)

Decision: [ADR 0146](../../adr/0146-malformed-media-control-plane-error.md), amending ADR 0024 §1.

## Problem

`voom_error_for_failure_class` (`crates/voom-control-plane/src/workflow/execution/dispatch.rs`)
matches `class.into_error_code()` and has no `MalformedMedia` arm, so a terminal
`MalformedMedia` error frame becomes `VoomError::Internal("unsupported worker failure code …")`.
`consume_dispatch_stream` returns that value and the executor surfaces it as
`WorkflowRunError::source`; the caller sees `INTERNAL`.

## Design

1. `voom-core`: add `VoomError::MalformedMedia(String)`, `#[error("malformed media: {0}")]`,
   with `error_code()` → `ErrorCode::MalformedMedia`.
2. `voom-control-plane`: make `voom_error_for_failure_class` an exhaustive `match class` over
   `FailureClass` with no catch-all. Each class maps to the variant its `into_error_code()`
   names (so `ProgressTimeout` → `WorkerTimeout`, `BlockedByActiveUseLease` →
   `BlockedByUseLease`), unchanged for every existing class; `MalformedMedia` →
   `MalformedMedia`. The message passes through unchanged.

The lease is still failed with the frame's class; the class stays non-retriable (ADR 0024). No
ownership transition: `handle_terminal_frame` remains the only caller, and the removed catch-all
is the only obsolete path.

## Success

- S1: `consume_dispatch_stream` reading a terminal `MalformedMedia` error frame returns an error
  with `code()` `MALFORMED_MEDIA` and `Display` `malformed media: <worker message>`.
- S2: That lease is released, its ticket is `failed`, and the recorded class is `MalformedMedia`.
- S3: `VoomError::MalformedMedia(_).code()` is `MALFORMED_MEDIA`; existing variants' codes and
  `Display` strings are unchanged.
- S4: For each class in `FailureClass::ALL` (23), the conversion's `error_code()` equals
  `class.into_error_code()`, and none is `Internal`.

## Failure model

1. Actors and deployments
   - Workflow executor reading NDJSON frames from a registered worker; local operator and CI.
2. Invariants and assets at stake
   - Public error `code` strings: additive only (AGENTS.md).
   - `MalformedMedia` persisted class and retry partition (unchanged).
3. Accepted failure classes
   - Lease failure-reason wording changes for this class; it is diagnostic text, not contract.
   - A frame whose `code` disagrees with its `class` is converted by `class`, as today.
4. Covered elsewhere
   - Undecodable workflow tickets: #486. Scan-session malformed-media path: excluded, no owner.
   - Node-local media tickets settled by an owner agent do not use this conversion.

## Validation

- S1, S2: `focused-test` `malformed_media_error_frame_preserves_code_and_message`
  (`executor/mod_test.rs`); red: code `INTERNAL`.
- S3: `focused-test` `malformed_media_error_code_string` (`voom-core` `error_test.rs`); red:
  no such variant.
- S4: `focused-test` `every_failure_class_maps_to_its_error_code` (new `dispatch_test.rs`);
  red: `MalformedMedia` yields `Internal`.
