# Verify a saved group directly

## Problem and scope

[Issue #1353](https://github.com/randomparity/voom-v2/issues/1353)
replaces verification's walk and filter in the scan worker.
[ADR 0188](../../adr/0188-inventory-membership.md) already gives
the store a primary observation and an ordered group, including
explicit empty groups. Keep discovery on full and inventory walks.
A new competing stem changes assignment only on re-inventory.

## Global Constraints

Rust 1.95.0, Tokio, SQLx in store only, existing Python and media tools.
Keep the current worker processes, protocol lockstep, replay keys and
failure ordering. Linux inotify measurements use isolated generated files.
No implicit bulk reads, weaker identity, production hash changes, scheduling
changes, SMB measurements or changes to full-scan absence authority.

## Request and publication

For #1353 add a verification binding in migration 0066, physical 26.
Link a verification session to its completed inventory, its own ticket
and, once started, its scan lease. Keep old sessions without bindings
readable. Reusing the inventory lease field would violate migration
0060. Copying the group into a ticket would duplicate durable metadata.

Resolve the selected entry and pin under the request writer lock.
Require the current completed, lease-bound inventory for the same
root, owner, epoch and primary. Check its saved observation and
typed sidecars. Bind a digest of the typed group at request and check
it at start, publication and completion. Returned sidecar evidence
omits identity and mtime. A newer inventory attempt, missing entry, or later
full sighting of this path requires re-inventory. Preserve the
membership references used by history validation. A later direct
verification may reuse the same revision and reads the bytes anew.
Show the eligible revision in inventory listings and the revision
used in the verification receipt. Missing or stale IDs get one
error envelope with listing and re-inventory guidance.

Authenticate start and validate the proposed lease against the pinned
ticket and canonical scan declaration before binding it. Return the
group on success. Recheck current membership, root authority, filters
and original live lease on fresh publication and completion. Keep
exact replay results, including conflicts. Corrupt rows are database
errors that roll back replay reservations. Require one sequence-zero
observation matching primary facts, hash evidence and ordered sidecar
paths, roles and sizes. Only the owner sees sidecar identity and mtime
during hashing. Keep #1450's publication savepoint and protected
replacement rejection. Reject verification if a protected sidecar,
including external audio, could not be replaced. Retain existing
full-scan and audio publication rules. Successful batch publication remains durable
if completion fails later. Only full scans retire absent locations.

## One assignment across attempts

The first verification request establishes the group digest for
the completed inventory ID and primary locator in migration 0066.
Every attempt refers to that pair. Keep its own session, ticket
and any bound lease even when no batch arrives. The observation
index alone misses those attempts. A digest mismatch or missing link
is a database error. The entire admission transaction rolls back,
including a newly created digest. Never replace a prior digest.

Use the two-part key for both the group and the attempt index.
Keep the latest published sighting check. Each primary in that
inventory is independent. Only a fresh completed inventory can
establish another assignment for the same movie. A historical
start joins its own saved digest without current eligibility checks.

## Historical verification binding

Read the verification binding by session ID before routing a fresh
lease check, including full and inventory scans. A binding on either
scope is a database error. It cannot let one verified observation
advance reconciliation or retire another location. A verification
without a binding cannot start new work.

Use that same reader for successful start retries. Preserve the
original outcome, including the group and start deadline, when the
lease expires or another inventory replaces the current group.
Check the request, started session, original lease and saved group
against the pinned revision and digest before returning membership.
Reject inconsistent history as a database error without replacing
the saved success. An old unpinned success with no group can only
replay without a group. Keep the existing rejection and undecodable
response paths. Replay grants no new publication authority.

## Owner and wire

Upgrade the authenticated start response and worker request together
on protocol 24. Only verification carries a group. Match the access
plan to the configured root. Open the root for reading without listing
it before discovery and again before submission. Check its device and
directory type. Dispatch scan metadata checks under separate keys
before content work and after probing. Match both replies to the pin.
No failed check may flush the selected observation.

The scan worker validates the group and stats its named paths, rejecting
symlinks, nonregular files, escapes, held paths, excluded ancestors,
disallowed primary extensions, role changes or metadata drift.
Apply existing file patterns and sidecar classification including
external audio. Validate association with the saved primary without
looking for competitors. Confirm read access by opening each named
regular file without reading its payload, including on the final check. Use the owner's normal hash and guarded
ffprobe path. Compare identity, size and mtime of each hash result
to the corresponding member. Do not accept degraded evidence.

## Failure model

Actors and deployments
- Operators use the CLI and SQLite catalog on upgraded or new deployments.
- Authenticated owner agents supervise workers on mutable storage.

Invariants and assets at stake
- No verification directory enumeration or reads of unselected members.
- One active root session, revision history, identity, audit and publication.
- Stale requests cannot change accepted evidence or retire absent locations.

Accepted failure classes
- New unseen contenders wait for inventory because grouping is as of that walk.
- Disconnected owners can leave a session until existing expiry or cancellation.
- A change after the final owner check is outside the observed interval.
  The current hash and probe guards cannot make a filesystem snapshot.

Covered elsewhere
- #1354 handles grouped delivery replay. #1451 handles hold history.
- #1329 owns scheduling and budgets. #1330 owns SMB experiments.

## Threat model

- Added boundary from stored binding to execution. Treat persisted values
  as untrusted. Decode checked IDs, links, status, observation and group
  before domain classification. Report damage without raw JSON.
- Widened authenticated start and scan worker requests. Use existing node
  authentication, incarnation, lease and ticket checks, typed bounded
  group and progress frames, and exact protocol negotiation.
- Treat operator IDs, worker frames and writable media paths as untrusted.
  Validate selection, paths and facts on the owner before content dispatch.
  Reject mismatches before submitting or publishing. Keep errors within
  existing operator diagnostics and omit credentials.
- Trust registered owners for measured byte evidence as in #1327.
  Compromised owners and undetectable changes between observations
  remain outside the existing filesystem trust model.

## Success

On 5,463 generated primaries show zero inventory payload paths and
zero verification directory accesses, with only selected members read.
Compare full and targeted hashes, normalized probe data, published bundle
and provenance. Include more than 256 independent groups, multiple
sidecars, tie breaking and reassignment. Demonstrate late-result rejection
and test lease loss, root access loss, distinct keys, post-probe drift,
upgrade and recovery. Exercise historical retries after a changed
assignment and expiry, substituted sidecars and contradictory scopes. Report unique observed paths only.
