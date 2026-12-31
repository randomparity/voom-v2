# Admit queued movie verification (#1459)

[ADR 0192](../../adr/0192-verification-requests.md) separates selection
from admission. Activate it with the existing API recovery pass. A ticket
for a waiting selection would route work before the root is free. A
second admission policy in the poller could disagree with submission.

## Global Constraints

Rust 1.95.0 with existing dependencies. SQLite lives in voom-store.
The control plane owns transactions and publication. Only the owner
reads bytes. Preserve ADR 0188 direct verification and full-scan absence
authority. Emit one JSON envelope per CLI invocation. Use isolated
generated media on Linux for acceptance. Fresh SMB counters are unavailable.

## Admission

- Under a writer reservation, expire stale sessions and resolve the
  entry and effective root. Reject missing or stale entries. During
  inventory, bind the selection to that walk's expected revision.
  During a full scan retain the historical inventory key if present.
  Otherwise key temporarily by the full walk, which supplies no group.
  Outside a walk require current membership.
- Store an explicit request before allocating work. Coalesce outstanding
  verification only for that root, primary and revision, retaining the
  earlier timeout. Completion frees the key for a fresh read.
- Keep immediate full and inventory walks on idle roots. Queue one walk
  behind verification. Reject duplicate walks. A queued walk precedes
  manual admission and waiting files. Record intervening walks on file
  requests without losing failed dependencies. A failed, cancelled or
  stale dependency blocks its selection. Missing or replaced membership
  after a successful walk supersedes it.
- On recovery process expiry and routing failures first. Under the writer
  recheck each idle root and its oldest eligible head in priority order.
  Admit at most one head per root per pass. Start the timeout at admission.
  Check root availability, revision and group again. Commit the session,
  ready ticket, verification pin where applicable, attempt and audit
  events together. Roll back rejected admission before recording blockage.

## Outcomes and replay

- Preserve authentication and replay ordering. Validate linked history
  before accepting new owner work. Keep the existing incarnation, root,
  epoch, lease, digest and member fences before accepting a single file
  batch. Corrupt durable links must roll back replay reservations so the
  original key works after repair. Unrelated proposed leases conflict.
- Share the held-state, expiry, worker owner and incarnation checks
  for fresh linked scan work. Keep the original inventory and verification
  lease bindings. For a queued full walk, derive the unique held lease
  from its single-attempt ticket. Keep its wire format and the existing
  unlinked manual path. Validate the canonical filters and stored links
  before classifying liveness. At start, batch, owner failure and
  completion require the live owner lease even between expiry or
  settlement and the next recovery pass. Exact replays still return the
  original result.
- Record the request outcome with session termination. Set the routing
  marker only where failed routing ends the live attempt. Owner rejection
  remains terminal even if the text matches a later failed ticket. Use a
  new session and ticket once for a stale or routing-interrupted first
  file attempt without accepted evidence. Keep both attempts.
- Cancel waiting intent directly. Share deadline, root and owner fences
  across request and session cancellation. If staleness wins, commit it
  and stop pending retry before returning conflict. Retire outstanding
  routing on cancellation or expiry. Preserve accepted batches.

## Success

- Return a durable ID from inventory verify during a walk. Show waiting,
  blocked, superseded, admitted, running, retry and terminal outcomes via
  inventory status and cancel with --request-id. Report reason, attempts,
  progress and linked identifiers. Warn about retained evidence. Document
  retry and operator recovery in the runbook.
- A queued scan with --no-wait returns the request. A waited scan follows
  admission into normal polling or reports a pre-admission terminal
  outcome with its ID. Preserve immediate walk responses.
- Exercise SQLite contention, restart, rollback, repair, failed walks,
  late reports and cancellation. Prove a queued full walk before dispatch
  or after lease loss cannot publish or retire a location. Check owner
  mismatches and preserve unlinked full scan reconciliation.
  On 5,463 generated primaries observe
  three selected paths, zero verification directory reads, full evidence
  parity and reassignment. A fresh selection after an interior edit with
  restored mtime must observe the changed content hash.

## Failure model

- Actors and deployments
  - Local operators sharing SQLite with the API and authenticated owners.
- Invariants and assets at stake
  - One active session per root and one publication per file selection.
  - Retained request history, replay results and verified locations.
- Accepted failure classes
  - An offline API delays queued admission until recovery resumes. Intent persists.
  - Interruption after publication may leave a failed attempt with evidence
    because accepted batches remain durable. No automatic retry follows.
- Covered elsewhere
  - #1337 owns checked history, #1458 owner reporting and #1328 grouping.
  - #1338 owns drains and budgets. #1330 owns verification experiments.

## Threat model

- Added boundaries are local request selectors and persisted queue writes.
  Admission and owner submissions widen to include linked attempts.
- Operators have local database access. Treat IDs, stored links, owner
  reports and mutable files as untrusted.
- Parse typed selectors, bind SQL, check conversions and use checked
  histories before classifying outcomes. Return database errors on
  corruption. Retain node authentication and publication fences. Report
  outcomes and IDs without credentials.
- Deployment permissions govern local database access. No remote operator
  endpoint or new permission grant is required.
