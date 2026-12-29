# Held film occupancy (#1431)

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

At each candidate full writer check that the held film can occupy
the lookup address. Keep the separate distinct-asset test in
[ADR 0188](../../adr/0188-inventory-membership.md). The split at
[#1431](https://github.com/randomparity/voom-v2/issues/1431#issuecomment-8194787855)
assigns the effects of selecting a primary to #1433.

Use the ordered starts, writer releases and visit windows from #1426.
Pass the lookup entry to the private primary index. Retain eligible
visits for each film independently of which assets the sweep counts.
A film bound to its final address cannot also visit another lookup.
Check the actual destination of a last rename even outside inventory.
A compulsory occupant must release it before the next excluding start.
Use a tree of minimum start marks to check that interval in logarithmic
work. Preserve the explicit sidecar and above-mark paths.

When later moves exhaust the budget, extend occupancy back to the
allocation bound. This includes a departure to another root, a final
rename and a required round trip. An earlier paid arrival ends that constraint.
Where the film could either start at the address or move to it,
check both budgets. Charge an arrival before testing a later rename
or return. A film that must wait to rename has to fit at its current
address until release, respecting start and writer order.
Check ordered stays, allocation of immobile successors
and deadlines for undated retirees. An alias may already have gone.
Allow it to arrive later when the evidence permits. When a lookup at
the final address leaves too few moves to yield it and return, the
film must fit until its last witness. Check this against unconditional
address evidence only. Index the ranges once and use ordered searches,
without scanning aliases or history per writer.

## Success and validation

Use isolated SQLite histories. Check forced displacement with the
alias still present and gone, earlier allocation, delayed arrival,
affordable return, a compulsory rename and its deadline, earlier
arrival and later round trips. Check both request counts and verify
database errors before count conflicts and no mutation survives a
caller commit on rejection. Compare generated interval checks to
direct scans. Preserve work bounds for aliases, deadlines, exclusions,
SQLite scaling and #1409. Retain the primary controls from #1426.

## Failure model

- **Actors and deployments** — Control-plane inventory completion on
  SQLite, including interrupted scans and upgraded catalogs.
- **Invariants and assets** — A feasible held film at the lookup, preserved
  eligibility, corruption before count conflicts or mutation.
- **Accepted failure classes** — Unknown intermediate addresses,
  historical roles and undated retirement times remain possible when
  consistent with the evidence. The database retains no complete trace.
- **Covered elsewhere** — #1433 owns simultaneous primary selection,
  lookup pins affecting that selection, allocation implied only by a
  proposed primary, both directions of conflict and bounded alternatives.
  #1426 checks primary destinations, #1424 root
  membership, #1416 omission intervals, #1422 joint assignment, #1423
  conditional origins, #1391 publication and #1330 SMB experiments.

## Threat model

SQLite rows can contain inconsistent local edits. Keep parameterized
queries and checked identifiers. Report inconsistent evidence through
the existing database errors. No new service or permission boundary.
Coherent edits without contradictory evidence cannot be detected here.
