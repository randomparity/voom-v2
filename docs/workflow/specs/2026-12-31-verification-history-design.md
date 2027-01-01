# Direct verification sources for movie inventory (#1465)

## Problem

Listing and waiting selection can encounter a verification from a
previous scan. A newer inventory can replace or clear its timestamp
but cannot establish that the publishing batch was valid.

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
   Preserve old completion-only full batches before indexing. For these
   alone, look for earlier scoped sessions, surviving sightings and
   retained publishers through the source session, including only
   batches through the claimed position in that session. Extend the
   checked prefix once per page using indexed existence checks.
   Keep completion's root-wide reconciliation separate.
3. Use the existing evidence binding checks on each direct source.
   A request-linked full scan has no scoped lease ID. Require its
   single-dispatch ticket to identify exactly one lease, including
   after settlement. A dispatched ticket spent one attempt. Match
   lease and ticket states, release reason and transition instant. Preserve valid held and settled leases,
   unlinked manual and legacy walks and pre-request selections.
   Keep existing validation of a selected observation against the
   current usable group. Do not infer original eligibility.
4. Keep indexed queries bounded to the publisher, locator, observed
   batch and applicable dispatch. No completion replay or media access.
5. Preserve execution failures from the existing SQL statements, including
   their original database source. After each fetch, validate direct
   publication and dispatch values under one rule. A decoding failure
   returns a fixed database error without stored values or nested
   conversion details. This covers the session, publisher pair, batch,
   observation, location evidence, attempt, ticket, lease and pin rows.
   Keep the existing pin decoder and recovery diagnostics for ordinary
   callers. Do not infer error provenance from the message or downcast
   an arbitrary error after a mixed query and decoding operation.

## Boundary

#1468 checks historical verification assignments, original group and
eligibility at admission. It owns earlier selected sightings and their
physical observation counts. #1467 checks proof continuity after
publication, including intervening walks, relists, holds, group
transitions and retirement. Preserve the current checks from #1338.

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked
SQLite decoding, one active session per root, caller-owned transactions,
durable ticket scheduling, control-plane publication, owner-only reads,
full-scan authority and existing CLI envelopes. No schema change.

## Success

Both readers reject contradictory sources before classification and
leave requests and events unchanged under contention. Exercise signed
request, ticket, lease and pin links, SQL errors and valid
controls, the latest eligible migration 0068 publisher and generated
membership. Amend the runbook. Reporting follows in #1464 and
scheduling in #1463.

## Failure model

- Actors and deployments
  - Local operators and control-plane callers on SQLite including old catalogs.
- Invariants and assets
  - Direct attribution, dispatch evidence and queue atomicity.
- Accepted failure classes
  - Indistinguishable pre-index history or a full replacement without
    conclusive publication evidence may leave the source uncertain.
- Covered elsewhere
  - Historical assignment #1468, inheritance #1467, current checks and writers #1338, membership
    #1328, recovery #1337, #1458 and #1459, experiments #1330.

## Threat model

- No new boundary. More persisted evidence enters the shared reader.
- Trust the transaction owner. Treat stored facts as untrusted.
- Bind inputs, compose SQL only from fixed projections, check IDs,
  shapes and links and return database errors without echoing evidence.
- Consistently fabricated catalogs require an independent authority.
