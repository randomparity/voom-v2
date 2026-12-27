# Inventory membership schema and prior verification (#1328)

A protected location can keep an older version after full discovery.
When the next inventory sees the replacement again, matching discovery
alone cannot justify keeping that version eligible.

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Use typed
IDs and caller-owned scan transactions. Keep protocol 18, public
listing shape, existing byte ownership and whole-root verification.

## Success

- Install migration 0060 (physical 22) only via init. Reserve a session
  lease binding and a current entry reference, both initially null.
  Key each future ordered list by the primary observation's session and
  locator. Leave existing history and sightings intact with no groups.
- Define strict typed metadata for a primary and zero to 64 distinct
  sidecars in increasing locator order. Share the five evidence roles
  including external audio. Check locator including
  held paths, object identity, signed storage range and ISO time.
- Before an inventory upsert, validate each prior sighting as a unit.
  Read only the incoming batch, its prior sources and their indexed
  consistency checks under the caller's publication lock. Preserve
  discovery order. No per-file round trips or library-wide walks.
- Session. Require the latest accepted observation at this root and
  address. Decode lifecycle, owner binding, epoch and progress counters.
  A prior source must have started and ended. Interrupted sessions keep
  accepted sightings. Reject a different owner node or future epoch.
  Allow an earlier incarnation of the same owner. An older epoch
  cannot retain eligibility.
- Batch. Require a processed source with valid request hash, timestamp,
  predecessor and cumulative count. Check the source sequence and its
  position against parent progress, including the last accepted batch.
  Require contiguous ordinals covering the referenced batch count.
- Observation. Decode locator, identity, size, times and evidence. Check
  scope against the observation. A selected source has exactly one
  observation in one batch at sequence and ordinal zero. Its evidence
  must match its target locator. Metadata-only sightings lack evidence.
- Entry. Check missing state, hold and publication timestamp together.
  A missing entry has no proof. Direct publication time must equal batch
  acceptance. An inventory can inherit an older timestamp. A present
  selected entry always has a publication. A direct full publication
  requires evidence even when the timestamp matches. Reject an inconsistent
  source as a database error before any entry is replaced.
- Full observations can lack publication. Require a publication
  timestamp and matching discovery and evidence size and modification
  instant before retaining a full or selected proof. Otherwise clear
  verification and withhold the affected live location. Keep the existing
  epoch, identity and size comparison between sightings. Compare
  timestamps as instants with nanosecond precision throughout.
- Metadata-only inventory preserves matching state without renewing it.
  Preserve first-sighting legacy size handling, reappearance after
  missing coverage, alias isolation and full-scan retirement authority.

## Failure model

- Actors and deployments
  - Compatible binaries share SQLite. Back up before init and restore the backup to roll back.
- Invariants and assets at stake
  - No fabricated membership, renewed verification or eligibility from a skipped publication.
- Accepted failure classes
  - Completion owns full ledger reconciliation. Reuse checks the referenced source and its bindings, without re-auditing unrelated observations.
  - Earlier metadata-only sightings have no independent record of publication. Keep their existing eligibility until contradicted or reverified.
- Covered elsewhere
  - #1366 owns staging and grouped completion. #1354 owns capture and delivery. #1353 owns selection. Fresh SMB counters are unavailable.

## Threat model

- Added boundary. Validate strict typed records before future use. No grouped data is produced here.
- Widened boundary. Treat prior observations, scope and entry state as untrusted SQLite data before eligibility decisions.
- Existing controls. Preserve authenticated orchestration, caller rollback and byte ownership. No new route or filesystem access.
