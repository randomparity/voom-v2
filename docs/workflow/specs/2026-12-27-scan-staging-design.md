# Stage inventory groups without publishing them (#1366)

The walker can learn an association after recording the primary. Stage
one page at a time under the existing session and primary locator.
The foreign key in migration 0060 ties a group to its sighting.
Only #1376 can turn the staged rows into current membership.
[ADR 0188](../../adr/0188-inventory-membership.md) records this split.

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve
typed IDs, caller transaction ownership, protocol 18 and byte ownership.

## Success

- Accept 1–256 groups per call for a running inventory with a scoped
  lease binding. Reuse the session mutation checks. Leave existing
  callers, completion and eligibility unchanged.
- Require nonempty ordered sidecars. Reuse core validation, including
  the five roles and the 64-sidecar limit. Match the primary to its
  recorded observation by locator, identity, size and modification
  instant. Check that the sighting belongs to a marked inventory batch
  within session progress and its ordinal falls inside the accepted
  batch count. An impossible link is a database error. Store only the typed sidecar list.
- Validate a stored observation and existing group at that key before
  treating the request as a duplicate or mismatch. Malformed persisted
  facts, positional members and empty staged lists are database errors.
  A missing sighting, mismatch or repeated primary is a conflict.
- Reject a page as a unit. An outer commit can keep earlier pages and
  unrelated caller writes. An outer rollback discards successful staging.
  A staged row alone cannot confer current membership or verification.

## Failure model

- Actors and deployments. Trusted orchestration owns a write transaction
  on the migrated store. Isolated SQLite tests stand in for delivery.
- Invariants. Preserve recorded sightings, earlier pages and the caller’s
  ability to commit or roll back. Never replace a staged group.
- Accepted. A failed walk can retain committed staging indefinitely.
  No reader treats those rows as current membership.
- Covered elsewhere. #1376 checks the full ledger, overlap across groups,
  coverage and publication. #1354 owns authentication, lease liveness,
  replay and transport limits. #1353 owns direct selection.

## Threat model

- New boundary. Treat caller metadata as untrusted. Bound the page and
  validate member fields before writing with bound SQL parameters.
- Widened boundary. Treat SQLite session, binding, observation and group
  rows as untrusted. Decode checked IDs, times, sizes and roles before
  classifying the addressed rows. A savepoint isolates rejected writes.
- Trust the caller for authority. No new external endpoint or byte read.
  Lease expiry and spoofed delivery remain with #1354.
