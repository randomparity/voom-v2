# Held film occupancy (#1431)

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

The live join needs two different assets at different addresses when
the full writer protects an omitted film. Extend the private inventory
completion index of [ADR 0188](../../adr/0188-inventory-membership.md).
Continue to use #1426’s ordered starts, writer releases and visit windows.
Pass the lookup entry from History to Primaries. Keep the current paths
for explicit sidecars and locations above the start mark.

Check the film at that writer. A forced stay by another location blocks
its address even when a primary is available elsewhere. A film bound to
its final address cannot return after displacement without enough moves.
A final visit at another address cannot also explain this lookup.
An immobile replacement can limit the primary even if the film moved.
Allow arrivals after the writer where the witnesses permit them.
Use the latest allocation bound and the next immobile ID to constrain
an immobile predecessor. A proposed primary also proves allocation of
lower IDs by this writer.

A fresh lookup at the final address with fewer than two spare moves
pins the final stay through its last required witness. Test a missing
lookup conditionally. A fixed primary at the same address cannot serve.
A primary able to visit elsewhere still needs room for a compulsory
return or rename. Check release against its first required arrival,
retirement and intervening lower starts. Preserve the distinction between
a start and the writer that follows it.

Replace counts by asset with a tree over writer intervals. In each node
keep the earliest choice and enough alternatives to exclude one asset
and one address. If the first fails on asset, the first two different
addresses among other assets suffice. If it fails on address use the
symmetric pair. Lower IDs meet the same or weaker allocation limit.
Keep separate alternatives when the hypothetical lookup pins a stay.
This bounds each offer and query to logarithmic work in the scan count.
A scan of aliases per query would multiply visits by writers.

## Success and validation

Use isolated SQLite histories. Cover marks 3,1,2,2 with a forced alias
still present or gone, delayed arrival, affordable return, lookup pins,
replacement order and deadlines, distinct alternatives and existing
primary controls. Compare bounded choices to exhaustive filtering on
generated inputs and bound tree nodes visited per operation. Preserve alias, exclusion, SQLite and #1409 work bounds.
Check database errors before count conflicts for both counts and compare
state after the caller commits.

## Failure model

- **Actors and deployments** — Control-plane inventory completion on
  SQLite, including interrupted scans and upgraded catalogs.
- **Invariants and assets** — A feasible pair at the lookup, preserved
  eligibility, corruption before count conflicts or mutation.
- **Accepted failure classes** — Unknown intermediate addresses,
  historical roles and undated retirement times remain possible when
  consistent with the evidence. The database retains no complete trace.
- **Covered elsewhere** — #1426 checks primary destinations, #1424 root
  membership, #1416 omission intervals, #1422 joint assignment, #1423
  conditional origins, #1391 publication and #1330 SMB experiments.

## Threat model

SQLite rows can contain inconsistent local edits. Keep parameterized
queries and checked identifiers. Report inconsistent evidence through
the existing database errors. No new service or permission boundary.
Coherent edits without contradictory evidence cannot be detected here.
