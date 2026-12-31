# Durable single-file verification (#1337)

## Scope

An explicit verification must survive a busy root, a lost lease or a
control-plane restart. Follow [ADR 0192](../../adr/0192-verification-requests.md).
Keep ADR 0188 direct member reads, unchanged identity checks and full-scan
absence rules. Bulk work and budgets belong to #1338.

## Global Constraints

Rust 1.95.0. Keep SQLite in voom-store and transaction policy in
voom-control-plane. Use existing dependencies and worker protocol 24.
Only owner workers read bytes. Emit one CLI JSON envelope. Use generated
isolated media for acceptance. No fresh SMB counters are available.

## Admission and observation

1. Under BEGIN IMMEDIATE load and validate the entry and effective root.
   Retain missing and stale ID guidance. During inventory allow a current
   sighting or a still-live prior entry to target that inventory, even
   before its group exists. Keep the expected walk separate from a
   confirmed membership. During a full walk wait for its result, then
   require the saved group to remain current. Never use the full walk
   itself as a group source. Keep the validated historical revision
   as a waiting key even if this full walk has already touched the
   entry. A live entry with no saved inventory during a full walk
   waits on the walk alone and cannot acquire a group from it.
2. Persist the ID, root, scope, timeout and selection before allocating
   work. Serialize competing submissions. Reuse only an outstanding
   verification for that root, primary and expected revision. Preserve
   the earlier timeout. After a terminal outcome allocate a new ID.
   A failed, cancelled or stale dependency ends as blocked. Missing,
   replaced or obsolete membership ends as superseded. A new inventory
   cannot revive either outcome.
3. Keep the active-session index. Full and inventory scans start directly
   on idle roots. Queue a traversal behind an active verification and
   reject a duplicate active or queued walk. Give that queue precedence
   over verification, then use request order. When a traversal intervenes,
   check its result before admitting the file. Re-read root availability,
   entry, completed group and revision in the admission transaction.
   Fail closed on unavailable roots. Roll back the session, ticket, pin,
   attempt and events together on unexpected error.
4. Route through the existing scan ticket and owner. Validate the request
   attempt and ADR 0188 lease, access, epoch, owner, digest, primary and
   members before accepting the sole verification batch. The existing
   savepoint publishes one batch or none. Preserve replay and completion
   validation. A superseded or cancelled attempt cannot publish.
5. Record terminal outcomes with the session transition. Cancellation
   before admission needs no session. During admission serialize it with
   publication, cancel the linked session and retire outstanding routing.
   Keep published evidence on cancellation or failure after acceptance.
   Retry only interrupted verification before an accepted batch, once,
   using a fresh session, pin and ticket. Validate counters against
   the batch and observation ledger and publication flag first. A
   contradiction is a database error. Preserve earlier attempts.
   Never retry a cancelled request or an unsuccessful traversal.
6. The existing API recovery pass processes expired sessions, lease loss
   and failed routing before admitting waiting work. Serialize readmission
   per root. No startup writes in connect or status reads. Use existing
   session progress and terminal reasons alongside attempt counts and IDs.
   Keep events as audit facts and the durable queue as admission intent.

## Success

- `inventory verify --id` returns request ID and status, with membership,
  session and ticket IDs on immediate admission. `inventory status --request-id`
  and `inventory cancel --request-id` inspect or cancel a request. Report
  waiting, blocked, admitted, running, retry, cancelled, superseded,
  failed and succeeded outcomes, including accepted count and reason.
- A queued `scan --no-wait` reports its request. A waited scan follows
  the request into the existing terminal polling path. If the request
  ends before admission, stop polling and emit one error envelope
  carrying the request ID, state and reason. Preserve immediate
  scan envelopes, duplicate walk errors and retained-sighting warnings.
- Verify cancellation, expiry, replay, restart, traversal priority,
  publication fencing and atomic rollback against SQLite. On the generated
  5,463-primary tree, keep direct reads and full evidence parity. A fresh
  request must detect a same-length interior change with mtime restored.

## Failure model

- Actors and deployments
  - Local CLI operators sharing SQLite with the API and authenticated owner agents.
- Invariants and assets at stake
  - One active session per root, conserved requests, bounded attempts,
    no duplicate publication and no inferred verified absence from selection.
- Accepted failure classes
  - An offline API delays queued work until recovery resumes. Intent persists.
  - Interrupted post-publication work can end unsuccessfully with accepted
    evidence, as in the existing batch contract.
- Covered elsewhere
  - Group construction belongs to #1328 and bulk fairness to #1338.
  - Owner-side identity checks follow ADR 0188. SMB experiments belong to #1330.

## Threat model

- Added boundaries are local request selectors and persisted queue rows.
  Widened boundaries are scan admission and owner submission under a new attempt.
- Operators have existing local database access. Treat IDs, stored data,
  worker input and mutable files as untrusted.
- Parse IDs, bind SQL, check numeric ranges and row relationships before
  classification, and reject corrupt storage as a database error. Retain
  node authentication, incarnation, lease and group checks. Report IDs
  and outcome details without credentials.
- Database access control remains with deployment permissions. There is
  no new remote operator endpoint or permission grant.
