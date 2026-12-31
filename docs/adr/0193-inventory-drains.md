# 0193 — Admit verification under a durable root budget

## Status

Proposed. Extends [ADR 0192](0192-verification-requests.md).

## Context

An operator may want one completed inventory verified in the background
and still need prompt verification of a particular movie. A paused queue
or a full budget has to survive process restart and concurrent clients.

## Decision

Capture an explicitly named complete inventory once. Commit a page of
outstanding file requests together with its historical group cursor.
Use the existing request and attempt records, including their recovery
rules. An explicit selection promotes a shared background request.

Opting in also establishes root limits. Route subsequent file admissions
through the recovery pass. Under the writer reservation, honor waiting
traversals first, then pause and remaining bytes. Give the oldest fitting
background request the next slot after three foreground admissions.
Keep foreground preference otherwise. Commit the charge and fairness
state with the attempt, session, ticket and audit events.

Advance a bounded search by request ID across equal-capacity passes.
Compute prices from checked groups. A stored price must never veto an
otherwise eligible successor. Tie a verification timestamp to the full
or selected session that published it and check this pair in both
selection and reporting.

Reserve three primary lengths plus one length per sidecar on each attempt,
including a retry. This covers the hash and both probe rechecks in the
[fallback](../media-evidence-baseline/probe-reads.md). Report actual
measurements separately where available.

## Consequences

Pause preserves admitted work. Budget and pause also govern new explicit
requests and upgrades after the captured page sequence ends. A reservation
can exceed actual hashing on early failure. File growth, tool reads and
network traffic can exceed the estimate. Traversals keep their own contract.

Back up before applying migration 0068 with upgraded binaries and
`voom init`. Restore the backup with the old binaries for rollback.

A long oversize prefix can take multiple recovery passes to inspect.
An increase in available capacity reopens it to earlier eligible work.

## Considered & rejected

- **Keep manual selection alone.** verified: #1338 requires opt-in bulk work.
- **Page the current listing.** verified: at 682a7b41 the store's
  `sessions/inventory.rs` reads the latest observation per entry. It
  includes new arrivals outside the operator's selection.
- **A separate background scheduler.** judgment: sharing the transaction
  that already admits a single movie makes root limits easier to audit.
