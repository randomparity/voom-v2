# Waiting before a rename or return (#1437)

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

Extend the private primary selection index under
[ADR 0188](../../adr/0188-inventory-membership.md). The caller still
checks the resulting history before classifying a count conflict or
publishing an inventory. Keep #1435's destination checks. A candidate
can explain a protection lookup only if the two locations can also
leave their waiting addresses in a feasible order.

**C1.** Keep the site of a fresh hold when the primary must wait there
until its final rename. Resolve the visit after indexing both addresses.
Check whether the film can yield first, or the primary can free the
film's destination before the film must arrive. A one-move swap has
no first departure. A spare move can free a site by way of a third
address. Allow a different viable primary.

**C2.** Price each stay before pruning alternatives. When relying on a
stay since allocation, check the first higher immobile ID at that site.
A higher start proves allocation even without an exact witness for
the alias. A displaced occupant pays to arrive after the obstruction.
Compare the remaining budget with a direct rename and with leaving
the root before an excluding start and returning later. Two moves
reserved for a late return cannot also pay to yield before the last
required presence. Apply that test at the selected writer too.
A witnessed departure separates two stays even when the primary
returns to the same address. Price the first stay through the last
pre-departure sighting and selected writer. An extra move can pay
for displacement. Paying for an earlier arrival may consume that
move first. Carry that compulsory cost through every interval, even
after the return. A displacement forced by the selected writer alone
affects only that choice. A primary's own return follows the excluding start and
does not compete with its first stay. Other occupants still do.
For visits without that trip, keep the existing same-site check
on the final stay. Fixed visits cannot move. Renames and optional
returns to a different destination still need a first departure.
A fresh acquisition proves allocation by that writer even when it
follows the start. If the primary must move before lookup, its final
address must also allow it to survive through the selected writer.

A start can release before the same scan's writer. A location retiring
at that writer still occupies its destination then. Compare these
endpoints separately from the range of eligible lookup writers.

**C4.** Keep the writer tree and timing prefixes. A current inventory
entry identifies one fresh hold, so at most one primary can be pinned
at the film's destination by that entry. Retain a bounded fallback
when excluding that ID, the film's asset and competing addresses.
Preserve the lowest eligible ID under allocation limits. Use ordered
lookups and a constant number of alternatives per visit interval.
A direct search over aliases belongs in tests because it would repeat
the scan of candidates at each lookup.

## Success and validation

Reproduce #1433 finding 4.1 and #1435 findings 2.1, 3.1, 4.1 and 4.2
using isolated SQLite fixtures. Vary both movement budgets, alternative
primaries, displacement and release phase. Include marks 4, 2, 1, empty
and 2, 2, 2, empty. For 1, 3, 3, 1, 2, empty compare return to the
fresh address with another destination, vary the alias address and
try two and three moves. Include a later lookup after 3, 1, 2 and
a second displacement before a trip with marks 3, 4, 4, 1, 2. Retain earlier negative and positive cases.
**C3.** Reject corruption before either request count can cause a
conflict. Check the previous state after the caller commits.
Compare indexed choices against direct filtering of generated cases,
measure bounded work and retain SQLite scaling and #1409 checks.

## Failure model

- **Actors and deployments** — Control-plane inventory completion
  on SQLite, including upgraded catalogs and interrupted scans.
- **Invariants and assets at stake** — Feasible move order and costs,
  live address uniqueness, durable inventory references and error order.
- **Accepted failure classes** — Undated evidence can admit more than
  one feasible history. Selection needs one explanation.
- **Covered elsewhere** — #1435 destination summaries, #1433 simultaneous
  lookup, #1422 joint path assignment, #1423 indexing origins and
  #1391 group publication.

## Threat model

An operator can supply damaged persisted data. Preserve checked decoding
and reject impossible histories as database errors. A coherent edit
with a feasible explanation is indistinguishable from genuine history.
Metadata grants no media operation.
