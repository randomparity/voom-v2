# Preserve MALFORMED_MEDIA on workflow worker error frames (#935)

Decision record: [ADR 0146](../../adr/0146-malformed-media-control-plane-error.md), amending
ADR 0024 Decision §1.

## Problem

A workflow worker that rejects corrupt input sends a terminal `ProgressFrame::Error` with
`class: MalformedMedia`. `voom_error_for_failure_class`
(`crates/voom-control-plane/src/workflow/execution/dispatch.rs`) matches on
`class.into_error_code()` and has no `MalformedMedia` arm, so the frame becomes
`VoomError::Internal("unsupported worker failure code MalformedMedia: …")`. That value is what
`consume_dispatch_stream` returns and what the executor surfaces as `WorkflowRunError::source`.
The caller sees `INTERNAL` instead of `MALFORMED_MEDIA`.

## Design

1. `voom-core`: add `VoomError::MalformedMedia(String)` with
   `#[error("malformed media: {0}")]`, placed after `MalformedWorkerResult`, and the arm
   `Self::MalformedMedia(_) => ErrorCode::MalformedMedia` in `VoomError::error_code`.
2. `voom-control-plane`: rewrite `voom_error_for_failure_class(class, message)` as an
   exhaustive `match class` over `FailureClass`, removing the `other => VoomError::Internal`
   arm. Each class maps to the variant its `into_error_code()` already names, so every
   existing class keeps its current error value:
   `WorkerTimeout | ProgressTimeout → WorkerTimeout`, `BlockedByActiveUseLease →
   BlockedByUseLease`, every other class to the same-named variant, and the new
   `MalformedMedia → MalformedMedia`. The message passes through unchanged.

Nothing else changes: the lease is still failed with the frame's class through
`fail_lease_and_return`, and the class remains non-retriable (ADR 0024).

No ownership transition is needed: the conversion stays in `dispatch.rs`, its only caller is
`handle_terminal_frame`, and no obsolete path remains once the catch-all is removed.

## Success

- S1: A terminal `MalformedMedia` error frame read by `consume_dispatch_stream` returns an
  error whose `code()` is `MALFORMED_MEDIA` and whose `Display` is
  `malformed media: <worker message>` (issue Expected; criteria 1–3).
- S2: The lease for that frame is failed with class `MalformedMedia` and its ticket is
  terminal `failed` (existing ADR 0024 behaviour, preserved).
- S3: `VoomError::MalformedMedia(_).code()` is `MALFORMED_MEDIA`; no existing code string or
  existing variant's `Display` changes (criterion 5).
- S4: Each of the 23 `FailureClass` variants maps to a non-`Internal` `VoomError` whose
  `error_code()` equals `class.into_error_code()` (prevents the gap recurring; ADR 0146).

## Failure model

1. Actors and deployments
   - The workflow executor in the control plane, reading NDJSON frames from a registered
     worker over the existing authenticated dispatch path; local operator and CI runs.
2. Invariants and assets at stake
   - Public error `code` strings (AGENTS.md CLI output contract): additive only.
   - The persisted failure class and retry partition for `MalformedMedia` (unchanged).
3. Accepted failure classes
   - The lease failure reason text for malformed-media frames changes wording; it is
     free-form diagnostic text, not a contract (ADR 0146 Consequences).
   - Frames whose `code` disagrees with `class`: the conversion keys on `class`, as it does
     today; the `code` field stays unused here.
4. Covered elsewhere
   - Undecodable workflow tickets: #486.
   - Scan-session malformed-media handling in `voom-node-agent`: out of scope, no owner.
   - Retry classification of `MalformedMedia`: ADR 0024, unchanged.
   - Envelope-bearing media tickets settled by an owner node agent do not pass through this
     conversion; their completion path is unchanged.

## Validation

- S1, S2: `focused-test` — `malformed_media_error_frame_preserves_code_and_message` in
  `crates/voom-control-plane/src/workflow/execution/executor/mod_test.rs` drives
  `consume_dispatch_stream` with an `NdjsonReader` over a `MalformedMedia` error frame.
  Red before the fix: `code()` is `INTERNAL`.
- S3: `focused-test` — `malformed_media_error_code_string` in
  `crates/voom-core/src/error_test.rs`. Red before the fix: does not compile (no variant).
- S4: `focused-test` — `every_failure_class_maps_to_its_error_code` in
  a new sibling `crates/voom-control-plane/src/workflow/execution/dispatch_test.rs`,
  iterating `FailureClass::ALL`. Red before the fix: `MalformedMedia` yields `Internal`.
