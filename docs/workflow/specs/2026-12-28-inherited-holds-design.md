# Validate movement of inherited holds (#1407)

The policy selector excludes held location IDs. A scan on another root
may already be running when a location moves there. Within one root,
distinct inventory addresses can retain the same ID from different
lookups. Checking each entry alone lets two addresses spend the same
move. Extend the store's paged completion reader under the existing
writer lock. See [ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Success

- Check the rooted address, version size, epoch and retirement evidence
  of each held ID once per entry including missing, inherited and full
  sightings. An attributed retirement must belong to a successful full
  walk on its destination root with matching terminal time and a
  sufficient watermark. An observation of the destination by that walk
  excludes retirement. A direct retirement can lack a scan.
- Use the same retirement check for held addresses, indexed retirements
  and start marks. Each attributed walk must belong to the root of the
  retired location, with its fixed owner, matching incarnation and an
  epoch no later than the root's. A valid pair from another node fails.
  Reuse the stored session decoder. Do not require a historical owner
  incarnation to be active today.
- Validate each referenced start's mark, including a retiring walk's own.
  Its attributed retirement cannot precede that start on its root.
  Follow later retiring walks until the mark has no further attribution
  or names its own walk. Deduplicate session IDs before reading totals.
  Check epoch order and surviving lower bounds separately for each root.
  A foreign mark already retired on B must fail while acquisition on A
  can still postdate B's start. Preserve valid different owners.
- One address update increments epoch once. Reserve one increment for
  retirement. Each distinct held address other than the destination
  needs one departure, across all entry pages. If an acquisition at the
  destination must precede another address, returning costs another
  move. Preserve reuse between batches and after inheritance.
- Order starts, required batch lookups and retirement on this root.
  A fresh lookup cannot follow retirement. A missing hold must postdate
  its source and precede a local attributed retirement. A held listing
  proves acquisition by its batch. Tighten that bound through matching
  inventory predecessors where no omission could intervene. Stop at
  ambiguity. A later start with
  a lower watermark excludes this location at that start. Leaving and
  returning before the next proven presence costs two moves, one extra
  if it replaces an already counted change of address. Preserve arrival
  during the acquiring scan. Never order a foreign retiring scan by ID
  against acquisition here. Test B starting first and retiring after a
  move from A, with higher live IDs on both roots.
- Include intervening starts back to the oldest required source, even
  after interruption. Preserve cancellation without start. Only successful
  inventory and full walks can establish absence. Preserve unread paths,
  replacement deliveries, empty holds and optional pre-index histories.
  Retain #1395's acquisition rules and #1402's independent boundary.
- Check retirement totals and highest IDs once per start. Increasing
  retirements from 512 to 4096 must cost less than twice as many added
  SQLite instructions on four start pages as on one.
- Reject contradictions as database errors during preparation before
  count conflicts or writes. Check session state and prior references
  after a caller commits the rejection. Use generated SQLite fixtures.

## Failure model

- **Actors and deployments** — the control plane prepares inventory on
  SQLite while scans on different roots may overlap.
- **Invariants and assets** — held identity, valid movement, caller
  atomicity and bounded reads of shared retirement totals.
- **Accepted failures** — address updates have no itinerary. Check
  necessary moves established by these entries and starts. Do not infer
  a unique acquisition time from an unchanged listing, unread coverage
  or later replacement alone.
- **Covered elsewhere** — #1409 checks consistent omission choices and
  conditional indexing, #1391 grouped publication, #1354 delivery and
  #1330 SMB measurements.

## Threat model

- No new interface. The reader consults additional persisted links
  within the existing transaction. Trust the transaction owner.
- Treat SQLite rows as untrusted. Use bound parameters, checked numbers,
  parsed addresses and typed IDs. Fail before classifying conflicts.
- No media or secrets. A consistent rewrite of all evidence has no
  independent witness in this database.
