# Capture membership on the storage owner (#1354)

## Scope and success

[ADR 0188](../../adr/0188-inventory-membership.md) separates immediate
browsing from completed membership. The owner keeps one metadata walk.
It streams primary sightings while collecting the candidates needed by
the existing full-scan matcher. Embedding sidecars in the first sighting
would have to delay it until the last possible contender.

- Keep the root's extension policy, patterns, excluded contenders and
  holding-folder fence. Use same-folder preference, longest stem, then
  lexical order. Keep the five existing roles including external audio.
- Protocol 23 retains candidate frames. Empty sidecars mean sightings in
  inventory. After draining sightings, send only nonempty groups in pages
  of at most 256 candidates and 32 KiB of progress payload. An empty
  candidate list remains progress. Count sightings in `discovered_count`
  and nonempty groups in `inventory_group_count`, including explicit zero.
  Full and selected results omit the new count.
- Validate singleton and grouped metadata. Flush sightings before groups.
  Reject late sightings, bad counts, malformed roles, oversize groups and
  incomplete inventory coverage. Skip hashing and probing for inventory.
- Start binds a requested inventory to its held lease. Authenticate node
  and current incarnation before replay. For fresh inventory work check
  root fences, bound lease, expiry, worker owner and current scan-run
  ticket including scope, read declaration, path, patterns and session.
  Keep existing accepted observation replay and other scopes.
- POST nonempty typed pages to the session's `groups` route. Freeze the
  key and body before sending. Reserve by route and incarnation before
  session lookup. Commit replayable failures including missing session and
  lease rejection. A changed body conflicts and a fresh key rechecks state.
  Roll back database errors including the reservation.
- Stage through #1366. Publish through #1450 in the preparing transaction,
  inside the existing completion savepoint. A rejected page leaves no
  prefix. Failure or interruption cannot publish a partial revision.
  Success installs singleton groups too. Retain history, eligibility
  for unchanged verified members and holds on changes or protected
  replacements. Only a full scan retires missing verified locations.

## Global Constraints

Rust 1.95.0, Tokio, SQLx and axum on the existing Linux and macOS targets.
Keep SQL in voom-store, typed IDs across layers, caller-owned transactions
and generated fixtures. No new dependencies, schema or byte reads.

## Failure model

- Actors and deployments
  - Operator, owner agent and supervised worker, API and SQLite control plane.
- Invariants and assets
  - Replay identity, browse availability, current membership, proof and history.
- Accepted failure classes
  - An oversized single candidate fails the walk under the progress limit.
    Accepted sightings remain visible. Buffered sightings can be lost.
    Retry after correcting that bundle.
- Covered elsewhere
  - Store history, overlap and eligibility algorithms belong to #1391 and #1450.
    Direct verification belongs to #1353, scheduling to #1329 and SMB to #1330.

## Threat model

- Boundaries and controls
  - Added group POST uses existing bearer and incarnation checks, strict typed
    bodies, bounded pages, request hashing, session ownership and lease checks.
    Return scan envelopes and preserve existing credential error handling.
  - Widened start and completion accept the lease and group count respectively.
    Validate against scope and the stored binding before mutation.
  - Owner validates worker progress and result shape, membership, sequence
    of phases and counts. Existing access grants restrict the scan to its root.
  - Decode persisted references before classifying conflicts. Keep database
    failures distinct from missing sessions and invalid requests.
- Actors
  - Anonymous clients and other nodes cannot submit facts for the owner.
    Treat malformed worker frames and stale owner retries as untrusted.
- Out of scope
  - The authorized owner reports the filesystem facts. Metadata cannot
    establish byte identity. Direct verification must recheck members (#1353).
