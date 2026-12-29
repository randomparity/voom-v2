# Primary destination occupancy (#1426)

A primary used for indirect sidecar protection must be able to reach
its destination within the stored movement budget. See
[ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

Keep #1424’s checked starts, root presence, active hold evidence,
retirement binding and departure costs. Use the existing primary reader
and its asset counts. Group local destinations by validated locator
across pages. Include aliases without inventory entries. A departure
already reserved for another root leaves the earlier local address free.

Require a trip out and back for a lower start between root witnesses.
An earlier visit can use an unknown address if a later required trip
can reach the destination. After the last compulsory arrival, zero
spare moves bind the primary to its final address through the last
witness or live state. An attributed retirement requires that exact
address through the retiring writer even if a move remains.

Order both ends of each required stay by scan, then start before writer.
An exact mark can require the address by the start. A witness at the
start can release the address before that writer. A retirement releases
it only afterwards. Reject a primary whose compulsory arrival predates
release even at later queries. Bound earlier and later visits by the
neighboring stays. Reject a duplicate required endpoint at the same
address before indexing its visits. Allocation orders only two immobile
occupants. A compulsory stay through the next immobile allocation
precludes use of this address even at an earlier writer.

An undated retirement with a spare move and a last local witness
must reach its address at least once after that witness. One spare
move requires a visit before the next exclusion. Two spare moves
permit leaving and returning before the final state. A fixed occupant
cannot span that whole window. This also limits how far a stay can
extend earlier or later to cover a protection writer. For an immobile
occupant with no witness, use its latest possible allocation for the
later limit. Leave room between a start and its writer.

Sort windows at each address and discard those containing a narrower
one. Both endpoints now increase, so two binary searches bound each
stay. A single free interval can fit several successive renames.
No new query or crossing of aliases with walks is needed.

Charge each proposed visit before checking the final stay. If an early
visit forces another round trip, check the return with the reduced
budget. With no move left the final stay must fit. With one left a
local retirement must still fit before the next exclusion. Keep these
extra requirements local to the visit that caused them.

One spare move can rename after a competing occupant leaves. A lower
start in between needs both departure and return. Keep affordable returns
and arrivals which the evidence allows after a writer. Sweep the address
changes once. For delayed renames retain the lowest location IDs of two
distinct assets, since lower marks exclude higher IDs first and the
query excludes one asset. Resolve lower starts together. Do not cross
locations with all walks.

## Success and validation

Use isolated SQLite fixtures. Exercise the 3,1,2,2 forced arrival and
delayed or paid movements. Check arrival before release with
4,2,3,3,3,3 and a spare rename. Cover both displacement directions,
renamed and immobile predecessors, dated retirement, same-walk handoff,
later successors and bounds across aliases and exclusions. Check
2,4,3,3 and an earlier extension across a required retirement, each
with a two-move control. Permit a later rename at one move. Check
3,3,1,2,4,2 with and without a final rename, immobile allocation
at 2,2,4,2 and indexed work over nested retirement windows. Check
database errors before either request count, then commit and compare
state. Retain SQLite scaling and #1409 work checks.

## Failure model

- **Actors and deployments** — Control-plane completion on SQLite,
  including interrupted walks and upgraded catalogs.
- **Invariants and assets** — Preserve eligibility and reject impossible
  primary histories before count conflicts or mutation.
- **Accepted uncertainty** — Unknown historical roles, intermediate
  addresses and undated retirement times remain possible only where
  consistent with the stored evidence.
- **Covered elsewhere** — #1431 owns the held film’s address, its
  displacement, lookup pins, allocation limits and alternative primaries.
  #1424 owns root integrity, #1416 omission intervals, #1422 joint
  assignment, #1423 conditional indexing, #1391 grouped publication
  and #1330 SMB measurement.

## Threat model

Keep the checked, typed SQLite projections and parameterized queries.
No new input, grant, byte access or service boundary. A coherent rewrite
with no contradictory evidence remains undetectable from the catalog.
