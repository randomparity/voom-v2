# Inventory inheritance after direct publication

## Problem and scope

For #1467, a valid publisher alone cannot explain a later entry. A listing
can inherit verification, lose it, or replace a previous hold. Listing and
waiting selection share the store's entry reader. Extend it after direct
validation and before availability classification, in the same snapshot.
Preserve the direct and assignment checks of #1465 and #1468. See
[ADR 0193](../../adr/0193-inventory-drains.md).

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked SQLite
decoding, caller-owned transactions, owner-only byte reads, durable tickets,
control-plane publication, full-scan semantics and CLI envelopes. No schema
change. Inventory metadata alone cannot authorize media operations.

## Walk and lookup rules

1. Start at the last direct source or, without one, the first inventory
   sighting with no proof. Follow this locator through its last sighting,
   taking inventory and full walks in session order, 32 per query. Validate
   session and dispatch links, observations and batches, completed and staged
   group references, start watermarks, root epochs and retirement evidence
   even after verification clears. Decode interrupted stages as nonempty
   groups without publishing them. Keep state across pages. A pre-index
   full sighting need not have created an entry. Respect the checked index
   boundary and pre-request histories.
2. Track the possibility of retained proof separately from the possibility of
   a cleared entry with the recorded hold. A selected publication supplies
   proof. Full publication may be uncertain. Only matching, supported
   discovery can carry it to the next inventory. Compare adjacent sightings
   by epoch, timestamp, identity and size. On a completed bound walk apply
   the writer's group comparison, including direct evidence only within its
   comparison interval. Changed membership clears proof and looks up the
   live file at completion, even when discovery matched.
3. Completed inventory omission or retirement at this address forces a gap.
   A full walk could leave the path unread. A readable omission would retire
   an eligible unmoved occupant unless an explicit sidecar or viable primary
   protected it. Check attributed retirement against the full completion,
   count, address, watermark and time. Retirement precedes omission lookup.
4. A relist after absence, changed discovery or a direct predecessor without
   usable verification needs a lookup. A mandatory lookup replaces older
   explanations. An optional omission retains earlier viable explanations.
   Check the surviving acquisition against local retirement order, allocation
   bounds and immobile occupants, including a later retirement witness.
   An empty first listing may match a legacy location by size. That exception
   ends after insertion and cannot excuse a changed group at completion.
   A missing entry can have a later omission beyond its last sighting.
5. Use the indexed walk range and path joins. Share sidecar pages and
   lazily built protection data across a listing page. A full completion
   replay would examine unrelated entries. Comparing only today's occupant
   loses evidence from retired addresses.

## Start and coverage checks shared by a page

Cache the union of requested root session intervals in the transaction's
publication page. Seek only uncovered spans in primary-key order with 32
rows per fetch. Keep checked sessions, start marks and later immobile
retirement witnesses by locator. A lookup can use a witness only through
that entry's last sighting. Retain the existing root chronology check.
The separate indexed walk query still supplies path observations and
groups. No verification attempt is a walk or changes discovery.

Between walks, apply every started verification in order. A high mark
dates allocations. A lower or empty mark rules out an earlier acquisition
of an immobile held file known to survive it, including one retired later
with a recorded witness. A subsequent mandatory lookup may then acquire
the file. Keep unstarted attempts, moved files and undated retirements
distinct from those witnesses.

Before relying on an absent observation in a completed walk, check the
accepted batch chain, session totals, physical ordinal coverage and
orphans using the completion queries. Include an attributed retirement
and a missing predecessor used for group comparison. Cache success once
per walk per page. Do not replay unrelated payloads. A missing group and
observation together cannot manufacture an omission.

Measure SQLite work across overlapping intervals with more starts and
larger omitted batches. The extra historical work should be paid once
per page. Per-entry path, proof and transition checks remain necessary.

## Success

C1–C3 of #1467 apply to listing and waiting selection. Pair the three #1465
review-four contradictions with valid controls. Check multi-page histories,
upgrades, indexed query plans, shared work counts and the generated
membership fixture. Document the failure in the operator runbook.

## Failure model

- Actors and deployments
  - Local operators and control-plane callers on SQLite, including upgraded
    catalogs and requests while another selection holds the root.
- Invariants and assets
  - Contradictory evidence returns a database error before classification.
  - Requests and events stay unchanged on rejection.
- Accepted failure classes
  - Indistinguishable histories remain possible where unread paths, earlier
    movements, later arrivals or exact index creation were never recorded.
- Covered elsewhere
  - Current selection and writers #1338, direct checks #1465, assignment
    #1468, reporting #1464, scheduling #1463 and recovery #1337.

## Threat model

- New boundaries are absent. The existing SQLite reader consumes more
  historical scan, group and location data.
- Trust the transaction owner. Treat earlier writers' stored data as untrusted.
- Bind values to fixed SQL, page reads, validate IDs, timestamps, JSON and
  links, and surface database errors without exposing stored payloads.
- A consistently fabricated catalog requires independent authentication
  beyond these consistency checks.
