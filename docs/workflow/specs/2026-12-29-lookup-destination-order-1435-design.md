# Reaching both destinations after protection (#1435)

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

Extend the private writer index in inventory completion under
[ADR 0188](../../adr/0188-inventory-membership.md). Keep #1433's distinct
asset, simultaneous visits and conditional survival checks. A film can
survive by indirect protection only if one such choice also fits both
destinations. The writer cannot exchange live addresses atomically.

**C1.** A remaining rename can wait only until an excluding start.
A fresh visit away from the destination in the same uninterrupted stay
can fix the waiting address. If that primary needs the film's lookup
and the film needs its waiting address, each with only its final rename,
neither can leave first. Keep an alternative on the same or another
primary asset. Either location can break the cycle with a spare move.
A successor at the waiting site can also force a departure before
the next lower start. If a third address delays departure, test that
release against the film's deadline too.

**C2.** Group checked locators even outside inventory. Test a lower
primary ID before assuming allocation of a later immobile occupant.
For the allocated case require release before the film needs to arrive.
Live immobile occupants cannot release. Charge delayed arrivals and
round trips before testing the remaining options. A start may release
before the writer in that walk. A retirement holds through its writer.

If the primary finishes at lookup, it must be able to arrive after the
film leaves. For a shared destination try each visit order. Retain the
last required presence and latest possible arrival for each. For either
role, distinguish spending one move to arrive before the next excluding
start from spending two to leave the root and return after it. An early
displacement costs another move. With two moves, admit the late option
only if the location can keep its waiting address through its last
required root visit, including the selected writer. A fresh hold can
fix that address for the primary. Charge a move to reach it if
an occupant intervenes between allocation and the fresh hold.
Split the writer range at displacement before indexing the offer. Keep the early option
when affordable, even if the waiting address must be vacated. For the
film, apply the same rule at selection using the chosen lookup and
allocation. Preserve feasible orders with an undated retirement.

**C4.** Store one latest feasible arrival per offer. For the same
release, a later deadline covers earlier slots. A forced return still
requires the waiting site until the last witness. A two-move ordinary
arrival can yield before that witness and still arrive before exclusion.

An interval contributes to logarithmically many writer nodes.
At each node keep low IDs at three distinct destinations, repeating
after excluding each represented asset. This handles unrelated offers
after excluding the film's asset and two addresses. For competing sites
use sorted arrival and release thresholds with low IDs per asset.
Retain two IDs on each of three distinct assets to survive removal
of one asset and one pinned choice. Index releases before the sweep
drops higher IDs. Keep substitutes for a pinned primary even when
it finishes at a third site. A listed address has just one active hold. This bounds
the additional exclusion to one ID. Lookups search one tree path per
allocation and arrival alternative with logarithmic searches per node.

## Success and validation

**C3.** Use isolated generated SQLite histories for #1431 finding 5.1
and #1433 findings 1.1 through 4.1. Vary both budgets, ID order, dated
and permanent occupants and alternatives. An impossible pair must fail
as corruption before either request count can cause a conflict or
mutation. Commit after rejection and compare stored references and
session status. Compare generated indexed choices to direct filtering,
count work with growing alias sets and retain SQLite and #1409 checks.
For starts 2, 2, 3, 2, 1, empty, a successor at the primary's waiting
site displaces it before its last witness. If film 1 blocks the final
address until mark 1, primary 2 needs three moves. Accept a third move
or an alias at another address. Vary the ordinary deadline and the
displacement in the direct comparisons. Include a predecessor at
the first start and a selected writer after displacement.

## Failure model

- **Actors and deployments** — Control-plane inventory completion on
  SQLite, including upgraded catalogs and interrupted walks.
- **Invariants and assets** — Feasible protection and destination order,
  durable inventory references and error precedence before publication.
- **Accepted failure classes** — Where roles or undated visits admit
  several histories the evidence cannot select the actual history.
  Accept a feasible order.
- **Covered elsewhere** — #1433 simultaneous visits, #1431 and #1426
  independent visits, #1424 identity, #1416 intervals, #1422 joint path
  assignment, #1423 conditional indexing and #1391 group publication.

## Threat model

An operator can supply a database with damaged state. Preserve checked
row decoding and reject contradictions as database errors. A coherent
edit that still admits a feasible history is indistinguishable. No
new or widened trust boundary. Metadata grants no media operation.
