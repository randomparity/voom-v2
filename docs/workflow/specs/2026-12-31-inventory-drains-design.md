# Budgeted inventory verification (#1338)

## Global Constraints

Rust 1.95.0, Tokio, SQLite and existing workspace dependencies. Keep SQL in
voom-store and transaction ownership in the control plane. Use typed IDs,
one CLI JSON envelope and generated isolated fixtures. Preserve Linux and
macOS builds. Keep full scan, worker, ticket and publication contracts intact.

## Selection

[ADR 0193](../../adr/0193-inventory-drains.md) extends the #1459 queue.
An inventory alone schedules no reads. The operator supplies the root,
inventory session ID, positive byte budget and window seconds to
`inventory drain`. Check root availability and the latest inventory attempt
including empty or incomplete runs. Require a successful lease-bound
inventory with matching root, owner and epoch. Validate ledger and complete
group coverage once. The session ID identifies the capture. Replay of that
selection cannot restart a drain, change limits, or resume a pause.
Compare the named capture's original budget and immutable window on
replay, including after a cap increase or newer capture. Reject a mismatch.
Allow a newer capture on that root
after the previous cursor reaches the end. Retain the configured window,
usage and fairness across captures.

After checking for an active session and a queued walk, recovery pages
one unpaused capture by (session ID, primary locator), including singletons.
Each writer transaction advances at most 32 keys. Validate count, cursor,
historical sightings and the current entry. Count lost membership as
superseded, using the current filtered membership ID even after a direct
verification moves the last observation. Skip current verified entries.
Persist the remaining requests and their events in the cursor transaction.
The first request outstanding at capture or selected before
its page owns the key's outcome instead of a page counter. Keep one link
per revision and primary, including across an upgrade. Count supersession
from either that linked request or the page once per key.
Its cancellation or failure cannot cause automatic resubmission.
A traversal that intervenes before paging must also fence unpaged work.
Preserve a failed walk dependency, just as for waiting files.

## Verification evidence

Both reporting and selection use the same checked inventory entry.
A verification timestamp must be paired with its publishing session.
Record this reference only when full or selected evidence is published.
Retain it alongside inherited timestamps through unchanged re-inventory.
Clear it alongside a timestamp on missing entries, changed observations
or changed membership. Never infer publication from a hash alone. Validate
the root, epoch, scope, path, timestamp against the accepted batch and
observation identity, size, modification time and evidence before using
the projection. A direct selected observation on a present entry needs
its publication. Full observations can lack published evidence.
A full publication can differ from discovery size or mtime. Require
agreement for reuse and for pinned selections. Check proven publication
or nonpublication against an unmoved location present at scan start.
Reject restored proof across an inventory omission, attributable full
retirement or an intervening change in discovery or group. Reject lost
proof where uninterrupted inheritance is established. An unread full
gap can be ambiguous. Preserve the existing full-scan semantics. Missing
or contradictory references are database errors before classification,
even for stale entries. Do not discard valid proof because an accepted
batch's session later failed. Keep existing owner and publication checks.

For existing installations backfill only entries that already have a
verification timestamp, from the latest direct full or selected sighting
of the same primary through the entry's observation. Validate that
reference on use, never create a new timestamp on upgrade.

## Admission

Unconfigured roots retain synchronous admission when idle. On configured
roots queue explicit submissions through the same recovery selector as bulk
work. Upgrade outstanding matches without changing request identity or
resetting attempts. Keep explicit requests after termination fresh.
Pause stops paging and new file admission including retries and explicit
selections. Admitted work can finish. Leave walks and manual contention
rules unchanged.

Rank waiting files FIFO by request ID within priority. After three foreground
admissions prefer the oldest eligible background request. If it cannot fit
consider later fitting requests, preserving the reservation when no
background job fits. Reset the streak on background admission. Validate
dependencies and current membership before charging. Ineligible terminal
outcomes and skipped requests consume neither bytes nor turns.
Examine at most 32 candidates in priority order per pass. Calculate each price from the checked historical
group. Store no per-request price. Persist an unfinished search by last
inspected request ID per priority and the remaining capacity at inspection.
Cross-check each boundary against the inspected request's independently
stored remaining capacity. A shifted boundary or false capacity is a
database error. Never store a cursor for an admitted item. Continue through an oversize
prefix even if several windows elapsed at equal capacity. Clear the search
on increased capacity, a traversal, an upgrade from background, admission
(including a retry), or a complete search with no fit. End a search with
exactly 32 inspections using the following tick to check for more. While
a fourth-slot search is unfinished, defer appending the next bulk page so it cannot
perpetually fill the inspection batch ahead of the other priority.
A page already exhausted with no continuation cannot delay the next page.
Candidate exhaustion leaves priority unchanged for the next pass.

The first window starts at opt-in. On expiration, use a fresh window on
next admission. An earlier clock cannot replenish capacity. Use checked
arithmetic and the admission clock under lock. Reserve the fallback hash
cost from the saved group, including retries. Keep a non-fitting item
waiting and distinguish a cost above the total cap. Allow the operator to
raise the cap on resume without clearing usage. Commit charges only with
admission. Retain charges on cancellation and early failure. Reuse grouped
publication checks and the single retry after interruption before publication.

## Operator observations

`inventory pause` and `inventory resume` select the root. `inventory coverage`
shows live counts, verified age, exclusions (missing, stale, no current
membership), pending logical bytes, oversize, retry and failure counts,
capture progress including supersession, pause and window use. Keep measured
hash, tool and network bytes separate and null where unobserved.
Limit budgets to positive SQLite integers. Compute costs in u128, emitting
decimal strings for byte totals above u64. An oversize group stays visible.
`inventory list` keeps stable ID pagination. Apply literal path substring
and state filters before the limit. Show verification age and distinguish
verification state from the latest request, including priority, reason and attempts.
State filtering accepts verified, pending (current group lacking verification),
stale, missing, ungrouped, oversize or a request status. These predicates
can overlap. Reject unknown states.
Keep `inventory status` for a specific request.

## Success

Use real SQLite with domain time. Prove opt-in and upgrade, page rollback
and replay, pause across reopen, stale selection and supersession, fitting
and oversize groups, explicit upgrade, cancellation and retry accounting.
Prove the fourth slot under sustained foreground demand and contention
between recovery instances and traversals. Verify operator envelopes,
filters and totals, then run the existing request, identity and full scan
regressions. Document setup, diagnostics, controls and rollback.

## Failure model

- Actors and deployments
  - Local operators, concurrent API recovery processes and authenticated
    storage owners sharing a catalog, including mutable network media.
- Invariants and assets at stake
  - Pinned scope, verification evidence and history, bounded read intent,
    queue progress, one active session and full-scan retirement authority.
- Accepted failure classes
  - An admitted job may finish after pause. Interrupting it would change
    the cancellation and publication contract.
  - The logical cap bounds reservations. Tool and physical reads vary.
  - Progress needs recovery ticks, an available root and a fitting window.
    Continuous walks can delay verification because they have precedence.
- Covered elsewhere
  - Membership belongs to #1328. Request recovery belongs to #1337,
    #1458 and #1459. SMB experiments belong to #1330.

## Threat model

- Added boundaries are operator limits and control arguments, and durable
  limits, capture metadata and priority. Listing and request admission widen
  existing operator and SQLite boundaries.
- Operators have local catalog access. Treat arguments, stored rows and
  owner-derived locators as untrusted. The clock is the control plane's.
- Parse bounded positive values, bind query values, decode typed IDs,
  validate structural relationships and use checked counts and costs.
  Return bad arguments, missing selections, conflicts or database errors
  in the existing envelope. Paths stay data. Reuse authorization, lease and
  revision checks before owner reads and publication.
- Deliberate coherent replacement of a whole trusted catalog or clock is
  outside this local administrative trust model. No new remote endpoint.
