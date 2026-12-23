# ADR 0160 — Report worker configuration errors under their own failure class

## Status

Accepted (2026-12-22).

## Context

The ffmpeg, ffprobe and mkvtoolnix workers have a `ConfigInvalid` error. They raise it when the
worker cannot carry out the operation as it is set up or as it was asked: no usable tool, a
missing hardware assignment, an unsupported codec, a path it must not use. It was reported as
`malformed_worker_result`, the class for a corrupt result. An operator could tell the two apart
only by reading the reason text (#1189), although one calls for a changed setting and the other
points to a defect.

## Decision

1. Add `FailureClass::WorkerConfigInvalid` (`worker_config_invalid`), with
   `ErrorCode::WorkerConfigInvalid` (`WORKER_CONFIG_INVALID`) mapped one to one both ways and
   `VoomError::WorkerConfigInvalid`.
2. The class is non-retriable, as before: the same request to the same setup fails again.
3. The three workers report `ConfigInvalid` under it. Their error frames carry the new code in
   place of `CONFIG_INVALID`, so class and code agree. The ffmpeg worker also reports a request it
   refuses before running ffmpeg this way, such as a size cap its encoder cannot apply. A source
   that contradicts what the request recorded about it stays `malformed_worker_result`.
   So does a video copy whose source does not meet the profile, because asking for a copy claims
   that it does, and a request the worker cannot decode.
4. `CONFIG_INVALID` stays the control plane's own configuration error and maps to no class.
5. `PROTOCOL_VERSION` stays 6. The frame shape is unchanged.

## Consequences

- Both strings are new public and persisted values. Stored records keep the class they were
  written with; nothing is rewritten.
- A build without the class cannot decode a frame, a failure report or an event that carries it.
  The control plane, node agents and workers must come from the same release, as they already
  must (ADR 0016). The version check does not catch a mix here, because both builds report the same
  protocol version. Replace the control plane first: an older control plane cannot read a failure
  report with the new class, so the report is lost and the work is retried when its lease expires.
  The rejected report also stops the node agent that sent it, and its other leases end with it;
  restart that agent after the control plane is replaced.
  An older agent with a newer worker records `malformed_worker_result`. Rolling back needs the
  pre-upgrade database snapshot (ADR 0013).
- A script that matches `malformed_worker_result` to find these errors must also match the new
  value.
- The other workers have no configuration error. The verify worker's rejected staging path stays
  `malformed_worker_result`.

## Considered & rejected

- **Keep the shared class and document it.** judgment: the reason text would stay the only way to
  tell a setting to change from a defect.
- **Map the class to the existing `CONFIG_INVALID` code.** verified: `failure_class_for_error` in
  `crates/voom-control-plane/src/workflow/execution/leases.rs` turns an error code back into a
  class. The control plane's own configuration errors would then become worker failures and lose
  their retry.
- **Make the class operator-required.** verified: severity, priority and retry are the same for
  both classes in `crates/voom-core/src/taxonomy/failure.rs`, and the raised error also covers
  requests an operator cannot fix by approval.
- **Raise `PROTOCOL_VERSION`.** judgment: same-release deployment is already the rule (ADR
  0016), and a bump would make every unfinished schema-6 ticket undecodable for a change that
  leaves the frame shape alone.
