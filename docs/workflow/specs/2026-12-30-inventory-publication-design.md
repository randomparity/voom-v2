# Validate completed inventory groups

A missing primary and a missing group can agree with each other while
contradicting the accepted ledger. Check the completed revisions that
inventory completion relies on before classifying the request count.
See #1391 and [ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Use workspace Rust 1.95.0, SQLite and existing dependencies on Linux
and macOS. Use generated fixtures. Keep typed IDs, checked decoding,
owner byte access, durable tickets and control-plane authority.

## Scope and success

- C1. Require one valid group per accepted observation of a bound
  completed inventory in the interval below. A genuinely absent path
  needs no group. An unbound completed inventory has no groups.
- C2. Check session authority, lease links, prior overlap and current
  references. Keep existing primary history and location checks.
- C3. Damage between transactions must return a database error with
  either request count. Committing after rejection must leave entries,
  holds, references and running status unchanged.
- C5. Retain bounded ledger paging and update ADR 0188. No migration,
  API, writer or staging change. #1451 owns mixed history, including
  how groups change, interrupted staging, direct evidence and joint
  batch checks. #1450 owns publication, tally, incoming overlap,
  active eligibility, compatibility and integration.

## Design

Use the caller's transaction in inventory preparation. After existing
history validation, take the earliest local start it loaded, including
local starts used to date holds. Include successful inventories on
this root from that start up to the running session. Also include the
last success before that start so loss of both a group and its sighting
cannot hide the baseline. If only the current walk was needed, check
just the latest successful inventory. Older sightings, omissions and
bundle witnesses can extend the interval back through the root's
history. A wider interval costs one validation per included success,
independent of how many paths or pages led there.

Use indexed pages in session order. Check the owner, incarnation,
root epoch, lifecycle and lease. For a bound revision validate the
accepted ledger, match every group to its observation and check the
totals. Validate typed ordered sidecars including their JSON object
shape. Reject a locator claimed twice as a primary or sidecar within
one revision. Empty groups are valid here. Retain the nonempty rule
for staging. Only the latest success can supply current references,
even after later verification or a missing marker. A legacy or empty
latest success leaves none.

Ledger pages start without a lower bound to expose negative stored
positions. Subsequent pages seek past the last checked sequence or
sequence and ordinal. Keep the existing deterministic order and limits.
Measure work on generated wide ledgers and shared revisions, including
empty preparation after many successful or interrupted walks.

## Failure model

- **Actors and deployments** — Local SQLite writers, including upgraded
  catalogs and callers committing rejected requests.
- **Invariants and assets at stake** — Completed groups, location holds,
  references, accepted observations and session status.
- **Accepted failure classes** — A coherent rewrite of all relevant
  records can resemble genuine history. The ledger cannot establish
  whether the owner discovered every file.
- **Covered elsewhere** — #1366 owns staging. #1376 and successors
  through #1423 govern primary history. #1451 owns contradictory
  scopes on direct sources and comparisons across kinds of walk.

## Threat model

Treat stored rows as untrusted. Decode IDs and counters, keep fixed
queries and bind parameters. Membership grants no media authority.
This change adds no messages, credentials, permissions or byte access.
