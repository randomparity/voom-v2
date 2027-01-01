# Historical movie assignments at admission (#1468)

## Problem

A repeat can publish valid proof while hiding a broken earlier selection.
Today the common listing and selection reader validates the direct publication
and checks a group only while it remains usable. A later inventory can change
that group, clear verification or omit the movie.

## Decision

Extend the store's existing evidence reader under the caller's transaction.
See [ADR 0193](../../adr/0193-inventory-drains.md). Replaying request
histories per sighting would grow with the number of repeats and would miss
selections made before requests existed.

1. For the selected direct source identified by #1465, keep its checked pin.
   Check the completed, lease-bound inventory on the same root, owner and
   epoch. Match primary and ordered members against the observation, then
   compare the recomputed revision digest. Use the original group even
   after omission, clear or replacement. Keep present eligibility separate.
2. Compare session IDs because one session occupies the root at a time.
   The revision must be the latest inventory started or requested before
   assignment, including interrupted inventories. A conflicting root epoch on an intervening session,
   full sighting of the movie or attributed retirement between revision and
   admission invalidates it. Allow unrelated full sightings and later walks.
3. Within those bounds page earlier sightings by locator and session ID,
   32 at a time. Each earlier sighting must be a started, ended verification
   of the same movie, revision and digest. Validate owner and incarnation,
   epoch, single accepted batch and physical observation count, including a
   second locator despite counters of one. Probe a second row directly,
   without counting an unbounded batch. Check the reverse link from pins
   with accepted batches to the rooted observation so a missing or moved
   sighting cannot disappear. Match the saved group and reuse
   request, ticket and unique lease checks, including spent attempt, release
   reason and instant. An attempt that failed before acceptance preserves a
   valid selection. Read dispatch evidence in sets. One interval covers the
   shorter prefixes without recursion.
4. A 0066 assignment can lack a request. A legacy verification can lack a
   pin only when no request, earlier pin or surviving assignment for that
   inventory and path proves otherwise. Do not infer a pin from a later
   revision. Preserve manual and legacy full scans.

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked
SQLite decoding, one active session per root, caller-owned transactions,
durable ticket scheduling, control-plane publication, owner-only reads,
full-scan authority and existing CLI envelopes. No schema change.

## Success

The control-plane listing and waiting request tests reject contradictions
with a database error before classifying availability, even while another
movie occupies the root. Neither requests nor events change on failure.
Exercise a damaged 33rd assignment, legitimate repeats and settlements,
upgrades and replacement. Store plans show indexed interval and dispatch
lookups. Exercise the generated membership fixture with assembled binaries.

## Failure model

- Actors and deployments
  - Local operators and concurrent scan sessions on a SQLite catalog,
    including upgrades, Linux generated fixtures and supported CI runners.
- Invariants and assets at stake
  - Valid admission evidence and accurate inventory, atomic queue and facts.
  - Bounded page memory and query count per page, independent of repeat count.
- Accepted failure classes
  - Erased links indistinguishable from a valid legacy catalog cannot
    establish that an assignment once existed.
- Covered elsewhere
  - #1465 direct publication, #1467 inheritance after publication.
  - #1338 current eligibility, #1337 request recovery, #1464 reporting,
    #1463 scheduling, #1330 SMB measurements.

## Threat model

- Boundary inventory. No new ingress. Extend the existing SQLite evidence
  read to original assignments and prior selections.
- Actors. Treat saved rows as untrusted, including after operator repairs.
  Trust the caller's transaction and the repository's schema and indexes.
- Controls. Bind values to fixed SQL, check typed identifiers and chronology,
  limit pages and lease probes, keep stored decode values out of publication
  errors and preserve SQL failure sources. The reader grants no byte access.
- Out of scope. A fabricated internally consistent catalog cannot be
  distinguished from legitimate history by these checks.
