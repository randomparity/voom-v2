# Validate mixed inventory history

A change of sidecars can end a search for the origin of a hold.
Validate the evidence for that change first. See #1451 and
[ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Use workspace Rust 1.95.0, SQLite and existing dependencies on Linux
and macOS. Use generated fixtures. Keep typed IDs, checked decoding,
owner byte access, durable tickets and control-plane authority.

## Scope and success

- C1. Compare a completed grouped listing with the preceding successful
  inventory on this root. A legacy predecessor or an omitted primary
  supplies no saved members. Compare ordered locators, roles, sizes,
  object identities and modification instants. A change can explain a
  lookup at completion after batch visits. Verification cannot survive
  that change. Keep existing inheritance for unchanged listings.
- C2. Also compare the latest full or selected sighting since the previous
  saved group for this comparison, looking back through legacy or absent
  predecessors when there is no such group. Check its session, accepted
  observation and evidence even when the group comparison differs.
  A full observation may lack proof. A selected one requires proof.
  Compare proof by locator, role and size one to one in either discovery
  order. Full and selected sources cannot have an inventory binding or
  groups, even on sibling paths.
- C3. A partial interrupted walk can stage nonempty groups. Check those
  groups against accepted sightings, including superseded siblings.
  They cannot establish completed membership. Validate the referenced
  positions and cumulative gaps together across ordinary, direct and
  staged sightings in either page order.
- C4. Return database errors before count conflicts. A caller committing
  after rejection sees unchanged entries, holds, references and status.
- C5. Keep paged seeks and the existing completed interval. Exercise
  later pages and SQLite work growth with depth and width together.

## Design

Extend store preparation in the caller's transaction. Cache the previous
success per grouped source, including misses. Seek direct observations
by locator and both session bounds. Reuse an entry's last interval only
when a contained search cannot expose a different hit. Validate selected
rows in pages. Check for surviving groups by session key.

Before deciding whether a listing changed or deferring a comparison,
collect the page's source IDs, preceding successes, immediate sightings
and direct hits. Keep starts even when inheritance ends. Order their
epochs and watermarks together in the existing paged history check.
An interrupted stage can also appear only in the ledger. Include those
starts in the same order check before accepting completion, keeping the
ledger interval fixed. A surviving stage still requires a started
session even if its start fields have disappeared. Ignore unstarted
cancellations without evidence. Do not follow predecessor chains
solely to collect starts.

Share the ordered batch map across pages and deferred comparisons.
Validate each sighting before deduplicating its batch. Check both
neighbors within the session. Keep the completed ledger checks from
#1391. Include interrupted inventory starts in the local history range
without changing which success supplies references. Use the same group
pages and accepted-position checks for stages. A separate reader per
kind could miss a gap spanning two kinds.

## Failure model

- **Actors and deployments** — Control-plane and local store callers,
  including upgraded SQLite catalogs and commits after rejection.
- **Invariants and assets at stake** — Accepted positions, membership,
  verification, holds, session authority and error ordering.
- **Accepted failure classes** — Coherent rewriting of the relevant
  records can look like valid history. SQLite cannot prove that the
  owner discovered every file.
- **Covered elsewhere** — #1391 covers completed ledgers. #1450 owns
  publication and active eligibility. #1354 owns delivery. #1353 owns
  direct verification. #1329 owns scheduling and #1330 SMB measurement.

## Threat model

Local writers may leave inconsistent history. The existing SQLite read
boundary widens to direct observations and staged siblings. Bind values
to fixed projections, validate session ownership, lease links, typed
members, counts and metadata, and report corruption as a database error.
No new external input or byte access. Metadata grants no media authority.
Worker authentication remains with the control plane.
