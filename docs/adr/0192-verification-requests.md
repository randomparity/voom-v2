# 0192 — Queue single-file verification before scan admission

## Status

Proposed. Extends [ADR 0188](0188-inventory-membership.md).

## Context

An operator can select a movie while inventory is still running.
Its sidecar group becomes authoritative only when inventory succeeds.
A scan session already occupies the single active slot on that root.

## Decision

Record the request independently of admission. Use the entry and
inventory session on that root as the key for outstanding verification.
A running inventory is a dependency. A failed walk blocks the request,
and a newer inventory supersedes the old selection. Keep both outcomes
available for inspection. A new selection after completion reads again.

Queue a traversal that encounters an active verification. Admit it ahead
of waiting files. Keep duplicate traversal conflicts. Admission links
the request to a fresh session and routing ticket in one transaction.
Only tickets route owner work. Events record the transitions.

Recovery can readmit an interrupted verification once before publication.
The accepted primary batch publishes the selected evidence atomically.
An interruption after that point preserves its evidence and terminal
outcome without a second attempt. Preserve attempt links and group pins.

## Consequences

Upgrade binaries before applying migration 0067 with `voom init`.
Earlier sessions retain their original identity. The API recovery loop
drives waiting work after restart. Waiting requests need no worker lease.
A failed dependency calls for a new inventory and explicit selection.

## Considered & rejected

- **Create the verification session immediately.** verified: the active
  session index in `migrations/0001_schema.sql` precludes sharing the slot.
- **Retry an existing ticket.** verified: migration 0066 binds verification
  to a single session and lease. Reusing that pin for another owner attempt
  would change the meaning of the history.
- **Make the CLI retry until admission.** judgment: closing the terminal
  should leave the operator with a durable record.
