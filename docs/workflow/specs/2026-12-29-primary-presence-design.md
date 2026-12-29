# Primary presence for indirect sidecar protection (#1424)

A full walk can protect a film through an unread primary. A bundle
alone cannot account for a skipped film. Inventory completion must
find a distinct asset that could have been on the same storage root
during that full walk. See [ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Decision

Keep the existing omission windows, above-mark delivery and named
sidecar evidence in the inventory history reader. For indirect
protection, keep the bundle prerequisite. Page through candidate locations
once and count possible visits by scan, both overall and by asset.
Subtract all aliases of the held asset. This replaces blanket bundle
permission without visiting every location for every lookup.

Read rooted locations on this root and potential departures now on
other roots. Validate the rooted locator, root, version and asset
links and reserve an epoch increment for retirement. Bind any
attributed retirement to the actual destination root through the
existing watermark checks. A local retirement excludes its writer
and later scans. A foreign final root requires a move out. Its scan
IDs cannot date a local departure.

Load local scan IDs in order through the active session, in pages
of 256. Use the same watermark reader for primary and entry evidence.
Before a scan supplies any witness, check its shape, owner, start
binding and retirement aggregate, including the maximum and agreement
of each retiring location’s root with the writer. Check even scans
before the first listing. Validate cancellations before skipping them.
A cancellation before start has no incarnation to bind.
Reuse the checked starts for final attribution and hold assignment,
keeping the existing entry interval and last marks for that assignment.
Read other required pages and retirement links on demand.

Include interrupted scans and earlier exact marks. A higher mark proves
allocation. An exact mark witnesses
presence, as do live local state and local attributed retirement.
An active hold proves presence by its listing and allocation at later
starts. A proven fresh lookup occurs after its scan starts. With a
possible inherited hold, keep only the listing deadline. A missing
entry could acquire its hold after the listing.
A lower mark excludes the location at the start. It can arrive before
completion, spending a move if already allocated by the exclusion.
Between witnesses, charge two moves for each departure and return.
A visit between two excluding starts in one such absence needs
another round trip. With no further witness, allow undated retirement.

## Success and validation

Use generated SQLite histories for a sole film, aliases, legitimate
sidecars, later arrivals, prior witnesses, affordable returns, invalid
stored locators and local and foreign retirements. Damage an early start and a retirement
link hidden below a higher watermark. Change just the root of the
only location retired before the first listing, or remove that root.
Keep an independent primary and confirm the intact walk is accepted.
Cover two versions of one asset
and a primary first held after its listing scan started. Require database errors before
count conflicts with either request count and unchanged state after
caller commit. Count indexed work across aliases and scans and retain
SQLite scaling with and without bundles, assignment and named evidence controls.

## Failure model

- **Actors and deployments** — The control plane completes inventory on
  SQLite, including upgraded catalogs and interrupted scans.
- **Invariants and assets** — Preserve eligibility, omission order and
  atomic completion. Reject impossible root presence before counts or writes.
- **Accepted uncertainty** — A viable asset cannot prove past roles,
  unread coverage or dates of unattributed retirement.
- **Covered elsewhere** — #1426 owns address competition and displacement.
  #1407 and #1409 own start and movement assignment validation. #1416
  owns named evidence and intervals. #1422 and #1423 own joint assignment
  and conditional indexing. #1391 owns publication, #1354 delivery and
  #1330 SMB measurements.

## Threat model

Damaged storage could make a forged hold appear valid. Bind queries
and check persisted values before using them. No new media reads,
input channel or grant of publication authority. A coherent rewrite
leaving no contradictory evidence cannot be detected.
