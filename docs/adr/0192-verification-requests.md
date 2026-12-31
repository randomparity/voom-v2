# 0192 — Store verification intent separately from scan attempts

## Status

Proposed. Extends [ADR 0188](0188-inventory-membership.md).

> **Activation (#1459, 2026-12-31).** The storage-only phase described
> below ends with this change. The control plane queues explicit file
> selections and gives waiting traversals priority. It links a session
> and ticket at admission, checks the group before publication and
> records outcomes in the same transaction as the session transition.
> A linked full walk uses the unique active lease of its routing ticket.
> It shares owner and expiry checks with inventory and verification.
> Manual sessions keep their existing contract.
> API recovery can retry the first interrupted file attempt once before
> publication. It records routing failure only when the failed ticket
> ends a live attempt. The [operator runbook](../runbooks/operator-real-media-execution.md)
> describes status, cancellation and retained evidence.

## Context

A verification can be selected while the storage root is busy. The
operator's intent must survive a wait and, after admission, the loss of
a lease. A rejected group requires a new selection. The two failures
can leave the same ticket state.

## Decision

Give a request a durable ID independent of its scan session. Index
outstanding file selections by root, primary and inventory revision.
Only a blocking full walk can supply a temporary key when there is no
revision. It cannot supply membership. Keep attempt numbers, ticket and
session links, and verification pins for inspection. A traversal can
have one attempt. A verification can have a second attempt only after
interruption before publication.

Check both directions of the stored links. Validate routing identity,
scope and accepted evidence together. Record when failed routing caused
an attempt to end. Require the failed ticket and its matching session
failure as well. A stale session records its own interruption. An owner
rejection remains terminal even after its ticket fails.

## Consequences

Save a pre-0067 snapshot and upgrade binaries before applying the
migration with `voom init`. [Rollback](../runbooks/migration-rollback.md)
requires the snapshot and matching binaries. Recreate disposable databases
that applied a draft of 0067 because its checksum changed. Old sessions remain unlinked. Issue #1337 provides the schema, checked reads
and audit vocabulary. It leaves current submission behavior in place.

Issue #1458 orders owner rejection before settlement. Issue #1459 will
write the request, link a ticket and session atomically on admission,
and implement recovery, operator commands and publication checks. Tickets
continue to route work. Events record transitions.

## Considered & rejected

- **Keep only the existing session.** verified: the one-active-root index
  in migration 0001 prevents a second active session during a walk.
- **Reuse a ticket and session.** verified: migration 0066 binds a
  verification session to a unique ticket and a single lease.
- **Infer interruption from a failed ticket.** verified: in
  `voom-node-agent/src/scan_session.rs`, `pump_scan_session` schedules a
  failure report that can finish before settlement. The control plane's
  `scan/recovery.rs` leaves an already terminal session unchanged in
  `fail_scan_for_failed_ticket_in_tx`. Retain the origin even if the
  messages match.
