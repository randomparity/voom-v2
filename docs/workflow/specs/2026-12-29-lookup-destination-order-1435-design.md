# Reaching both destinations after protection (#1435)

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

Extend the private writer index in inventory completion under
[ADR 0188](../../adr/0188-inventory-membership.md). Keep #1433's distinct
asset, simultaneous visits and conditional survival checks. A film can
survive by indirect protection only if one such choice also fits both
destinations.

**C2.** Group checked locators even outside inventory. Test a lower
primary ID before assuming allocation of a later immobile occupant.
For the allocated case require release before the film needs to arrive.
Live immobile occupants cannot release. Charge delayed arrivals and
round trips before testing the remaining options. A start may release
before the writer in that walk. A retirement holds through its writer.

If the primary finishes at lookup, it must be able to arrive after the
film leaves. For a shared destination try each visit order. Retain the
last required presence and latest possible arrival for each. For an
immobile alias at the primary's destination, check whether selecting
that primary proves its allocation. A lower immobile occupant must
fit from that writer through its last required presence. Bound higher
IDs by its earliest feasible writer before summarizing any offers.
For marks 1, 1, 1, 2, 1 the second writer cannot select primary 3
if occupant 2 must survive the third start. Preserve a lookup after
that start. Reject a rename that cannot wait
for release before an excluding start. Retain an affordable round trip.
For a film that must leave the root and return after exclusion, keep
both moves available through its last required visit. Preserve feasible
orders with an undated retirement.

**C4.** An interval contributes to logarithmically many writer nodes.
At each node keep low IDs at three distinct destinations, repeating
after excluding each represented asset. This covers an unrelated
choice after excluding one asset and two addresses. For competitors
at a single site, index arrivals and releases separately. Summarize
each timing prefix by the two lowest IDs on distinct assets. Only
one asset is excluded and a lower ID can wait at least as long as
a higher one. Index release times before the sweep drops higher IDs.
Search one tree path per allocation and arrival alternative with
logarithmic searches per node.

## Success and validation

**C3.** Use isolated generated SQLite histories for #1431 finding 5.1,
#1433 findings 1.1 through 3.1 and #1435 finding 1.1. Vary movement
budgets, ID order, dated and permanent occupants and alternatives.
An impossible pair must fail as corruption before either request
count can cause a conflict or mutation. Commit after rejection and
compare stored references and session status. Compare indexed choices
to direct filtering, count work with growing alias sets and retain
SQLite and #1409 checks. Keep the existing one-move offer when no
exact witness forces a return.

## Failure model

- **Actors and deployments** — Control-plane inventory completion on
  SQLite, including upgraded catalogs and interrupted walks.
- **Invariants and assets** — Feasible protection and destination order,
  durable inventory references and error precedence before publication.
- **Accepted failure classes** — Where roles or undated visits admit
  several histories the evidence cannot select the actual history.
  Accept a feasible destination order.
- **Covered elsewhere** — #1437 pinned waiting sites and move order,
  #1433 simultaneous visits, #1431 and #1426
  independent visits, #1424 identity, #1416 intervals, #1422 joint path
  assignment, #1423 conditional indexing and #1391 group publication.

## Threat model

An operator can supply a database with damaged state. Preserve checked
row decoding and reject contradictions as database errors. A coherent
edit that still admits a feasible history is indistinguishable. No
new or widened trust boundary. Metadata grants no media operation.
