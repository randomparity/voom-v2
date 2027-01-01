# Direct verification sources for movie inventory (#1465)

## Problem

A newer group can replace the group a verification selected. The
present group cannot establish that the original assignment was
eligible. A caller can queue a request before admission.

## Decision

Extend the existing store entry reader, shared by listing and selection
under the caller's transaction ([ADR 0193](../../adr/0193-inventory-drains.md)).
Checking only at admission would let a waiting request through.

1. Find the latest full or selected observation at or before the sighting
   for this root and locator. Check the publisher and timestamp as a
   pair. Reject evidence on inventory discovery. For a direct source,
   check the session, owner, ticket, batch positions and observation
   even if verification has cleared. Reject membership on direct scans.
   Validate named evidence, timestamps, sidecar paths and sizes even
   on completion-only legacy batches. Published proof
   needs an accepted batch, matching instant and supporting evidence.
2. A current nonmissing selected sighting must publish. A full batch can
   encounter a replacement, so use an unmoved pre-start location where
   conclusive. Discovery can differ from the published replacement.
   Preserve old completion-only full batches before indexing. Use the
   existing index boundary once per page when a legacy claim needs it.
3. For selected scans, check the original group, digest, observation,
   ticket and lease. Share revision checks with admitted requests.
   Preserve pre-request scans and the earlier unpinned walk format.
   An earlier pin witnesses the database upgrade. A later selected
   scan cannot claim the unpinned exception even without a request.
   Admission requires the latest eligible inventory on this root.
   Reject a newer attempt, a changed walk epoch or a displacing sighting
   or retirement before admission. A later walk cannot invalidate past
   admission. Repeated verification of the same pin remains valid.
4. A repeated selection relies on earlier sightings of the same primary
   after its inventory. Require each to be a started, terminal selection
   of this group by the same owner and epoch with one observation.
   Check each session, incarnation and pin. A later admission already
   bounds every earlier admission on that revision for intervening
   inventories, walk epochs and retirements.
5. Use the same evidence checks for direct and earlier assignments.
   Requests, when present, identify the attempt, revision, session
   and ticket. Check the same counts, primary, root and timeout.
   Preserve pre-request pins and applicable unpinned walks.
   Check ticket identity, state and single-dispatch budget through
   the existing typed ticket decoder. A bound lease must be unique,
   match the pin and belong to a dispatched ticket. Held and leased
   must agree. Preserve valid settlement and live checks.
6. Page the indexed interval by session. Fetch assignment and dispatch
   records by key in bounded sets within the same transaction. Never
   recurse through earlier pins or query per prior sighting. Preserve
   database query diagnostics and mask malformed historical session
   values. Do not replay completion or read media.

## Boundary

A valid source alone cannot explain whether later inventory should
retain proof. #1467 checks inheritance, intervening walks after the
publisher, relists, holds, group transitions and retirement. It owns
all three findings from #1465 review 4. This split preserves existing
current checks and does not claim to detect those contradictions.

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked
SQLite decoding, one active session per root, caller-owned transactions,
durable ticket scheduling, control-plane publication, owner-only reads,
full-scan authority and existing CLI envelopes. No schema change.

## Success

Both readers reject contradictory sources before classification and
leave requests and events unchanged under contention. Exercise valid
controls, the latest eligible migration 0068 publisher and generated
membership. Amend the runbook. Reporting follows in #1464 and
scheduling in #1463.

## Failure model

- Actors and deployments
  - Local operators and control-plane callers on SQLite including old catalogs.
- Invariants and assets
  - Direct attribution, original assignment, admission ordering and queue atomicity.
- Accepted failure classes
  - Indistinguishable pre-index history or a full replacement without
    conclusive publication evidence may leave the source uncertain.
- Covered elsewhere
  - Inheritance #1467, current checks and writers #1338, membership
    #1328, recovery #1337, #1458 and #1459, experiments #1330.

## Threat model

- No new boundary. More persisted evidence enters the shared reader.
- Trust the transaction owner. Treat stored facts as untrusted.
- Bind inputs, compose SQL only from fixed projections, check IDs,
  shapes and links and return database errors without echoing evidence.
- Consistently fabricated catalogs require an independent authority.
