# Compatible visits at the protection writer (#1433)

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

Keep indirect protection in the inventory history reader of
[ADR 0188](../../adr/0188-inventory-membership.md). Only a full writer
that needs a primary takes this path. Preserve the checks for explicit
sidecars and IDs above the mark. The separate feasibility checks from
#1426 and #1431 leave out constraints that arise when a particular
primary protects this film.

**C1.** At lookup the film and a distinct asset must fit at different
addresses. An immobile live or dated replacement at the lookup cannot
already be allocated. If the film had to start there, a later immobile
alias also displaces it even when retired without attribution. A primary
proves allocation of lower IDs at that writer. Try both the initial stay
and a paid arrival using the remaining movement budget. A proven lookup
at a final address with too few moves to leave and return reserves it
through the last required witness.

Use the same ID limit at the final address even when the primary
is elsewhere. Index immobile occupants by their last required
endpoint and use the first whose stay ends at or after the writer.
An immobile lookup occupant cannot overlap the film. A permanent
occupant at the destination cannot release it for the film. In either
case exclude choices that prove that occupant already allocated.

**C2.** Retain the identity of a destination outside inventory by
grouping on the same checked locator as the address sweep. Compare
the selected primary with the film at the lookup and where the film
must move. Check the start and writer separately. An address vacated
after a start can be used in its writer. A stay through a writer
precludes another visit in that writer.

When both visits need a destination, check whether either can finish
there first. Respect compulsory occupancy, last witnesses, return
deadlines and lower starts. A final rename has to wait for release
without exhausting its budget or losing the address it waits at.
A later round trip can avoid the deadline only when affordable.
Keep undated orders where the evidence permits them.

For a dated destination occupant, first allow a primary below its ID
if allocation is still uncertain. For a choice proving allocation,
extend the stay back to lookup. Reject an overlap, a missed lower
start or an unaffordable wait for release. A later immobile successor
also cannot already be allocated. The film may need to keep the
lookup until release or reserve two moves for a late round trip.
Recheck a competing primary at that destination against the same
release. Keep alternatives that release earlier despite higher IDs.

**C4.** Replace the counts by asset with offers indexed by writer
interval. A full search per lookup would multiply aliases by walks.
Use the minimum-mark tree for interval decomposition. Outside the
film's two addresses, retain alternatives that survive excluding
its asset and those addresses under an ID ceiling. Within a competing
address, order offers by release or required arrival. Keep the
lowest IDs of two distinct assets per eligible prefix. A lower ID
can also wait through the starts a higher ID can. Use ordered searches
over these summaries, avoiding a walk through aliases per query.
Each possible film arrival needs at most two writer-index searches,
one before the destination occupant and one using its dated release.

## Success and validation

Reproduce [#1433 finding 3.1](https://github.com/randomparity/voom-v2/issues/1433#issuecomment-8198960473)
with primary 3, unlisted destination alias 2 and film 1. Reverse the
allocation order and test a dated release against the deadline.
Reproduce #1431 findings 2.1 and 5.1, including marks 3, empty, 2,
1, empty and epochs 2 and 3. Test competing stays in both directions,
both allocation orders, a usable alternate primary, sufficient moves
and compatible uncertain timing. C3 uses isolated generated SQLite
fixtures and both request counts. Require database errors before
count conflicts and unchanged prior state after the caller commits a
rejected preparation. Compare indexed choices against direct filtering
on generated aliases and count work. Retain SQLite scaling and #1409
assignment checks.

## Failure model

- **Actors and deployments** — Control-plane inventory completion on
  SQLite, including interrupted walks and upgraded catalogs.
- **Invariants and assets** — Feasible simultaneous visits for indirect
  protection, eligibility, database errors before conflicts or mutation.
- **Accepted failure classes** — Unknown intermediate addresses, roles
  and retirement dates can have several compatible histories. No complete
  movement log exists to distinguish these histories.
- **Covered elsewhere** — #1431 and #1426 own independent visits, #1424
  root and identity evidence, #1416 omission intervals, #1422 assignment
  across paths, #1423 conditional indexing and #1391 publication.

## Threat model

SQLite may contain inconsistent edits. Check identifiers before use and
reject contradictions through the existing database errors. Coherent
edits that leave a feasible history are indistinguishable. No new entry
point, permission or byte access.
