# Simultaneous visits at the protection writer (#1433)

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

In the inventory history reader of
[ADR 0188](../../adr/0188-inventory-membership.md), require a primary
on a different asset and at a different address from the film at the
indirect protection lookup. Keep the explicit sidecar and above-mark
paths. The [split decision](https://github.com/randomparity/voom-v2/issues/1433#issuecomment-8199908318)
assigns subsequent destination compatibility to #1435.

**C1.** Carry a required address on a primary offer only when movement
evidence fixes the visit there. A fresh lookup at the final locator
with at most one move left prevents leaving and returning. Keep the
existing independent movement and occupancy checks for each location.

A primary proves allocation of lower IDs at lookup. An immobile
replacement with a live or witnessed stay through the writer must
still be unallocated. A later immobile alias displaced a film present
since allocation, even if the alias retired without attribution. Try
a paid arrival after that alias if affordable. Also require a fixed
primary to follow lower immobile occupants of its own address.

**C4.** Use the existing scan ordinal tree for offers over writer
intervals. A node needs the lowest IDs at two different fixed
addresses. Repeat only for the excluded asset of each of those
choices. This retains at most six choices. The first pair handles
excluding any other asset. In each pair, the second choice is needed
only when the first conflicts with the film's address. Check the
resulting IDs against the allocation limit. Search one path per
possible film arrival.

## Success and validation

Use generated SQLite fixtures covering an incompatible sole primary,
a viable alias, lookup pins, both ID orders and movement budgets,
with and without an intervening root witness. **C3.** Require database
errors before count conflicts and unchanged state after committing
the caller transaction for either request count. Compare indexed
choices with direct filtering of generated intervals, count node
visits and retain the SQLite scaling and #1409 work checks.

## Failure model

- **Actors and deployments** — Control-plane inventory completion on
  SQLite, including interrupted walks and upgraded catalogs.
- **Invariants and assets** — Simultaneous addresses at the indirect
  lookup and corruption diagnostics before conflict or mutation.
- **Accepted failure classes** — Distinct histories with unknown roles,
  intermediate addresses or retirement dates may fit the same evidence.
- **Covered elsewhere** — #1435 owns allocation, occupancy and competing
  renames after lookup. #1431 and #1426 own independent visits, #1424
  root and identity evidence, #1416 omission intervals, #1422 assignment,
  #1423 conditional indexing and #1391 publication.

## Threat model

SQLite may contain inconsistent edits. Check identifiers before use and
reject contradictions through existing database errors. Coherent edits
that leave feasible evidence are indistinguishable. No new entry point,
permission or byte access.
