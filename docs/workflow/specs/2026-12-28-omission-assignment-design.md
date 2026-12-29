# Assign missing inventory holds to distinct walks

## Problem

An omission updates missing entries together. A single location cannot
be found at two paths in that statement. Checking windows separately
can reuse a walk or undercount trips between walks. Searching possible
histories while holding the SQLite writer blocks other transactions.

## Scope

#1409 changes the store's inventory completion proof. Keep the existing
source, omission bounds, acquisition and retirement readers. Preserve
the schema, policy, protocol and caller's transaction.

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Success

For each location with missing holds, assign those holds to distinct
successful completions within the existing windows. Include forced
listing lookups in batch order before same-walk omissions. Reserve
retirement and one departure per non-destination address. Charge the
destination's departure if it must be left. An excluding start between
visits adds one move to a direct change. Preserve #1407's inherited
bounds and terminal witnesses. Reject an impossible assignment as a
database error before count conflicts and writes.

For one location, windows end at the first successful inventory or
the last successful full walk before local retirement or the current
scan. Sorting by start also sorts by end. Two non-destination paths
assigned out of order can exchange walks without changing the visits
or cost. Track the destination separately because its departure costs
differ. This argument applies to these windows only.

Scan in time order. At an eligible completion either skip, place the
next ordinary path or place the destination within its window. Merge
states with equal progress, destination status and trip status by
keeping the greatest remaining budget. With N missing holds there
are at most 9(N+1) states per relevant event. A sorted map adds a
logarithmic factor. Enumerating subsets can require over a hundred
billion complete assignments for 20 paths and 40 walks. Taking the
latest available walk greedily can separate visits across a lower
start when an earlier grouping fits.

## Validation

Use generated SQLite fixtures. Check distinct statements across pages,
different starts, fixed lookups and destination order. Count assignment
work for 20 paths and 40 walks with 39 moves accepted and 38 rejected.
Check both request counts and committed state after rejection. Retain
the SQLite instruction tests and run store and control-plane sessions.

## Failure model

- **Actors and deployments** — Control-plane inventory completion on
  local SQLite, including upgraded catalogs and overlapping roots.
- **Invariants and assets** — Preserve eligibility evidence and bound
  assignment work under the writer lock.
- **Accepted failures** — Accept ambiguity when surviving movement
  witnesses permit a solution. There is no complete address itinerary.
  Work grows with relevant walks and holds, without a time guarantee.
- **Covered elsewhere** — #1407 owns movement evidence. #1416 owns
  path-specific eligibility, conditional indexing and legacy histories.
  #1391 owns publication and #1330 SMB measurements.

## Threat model

- The existing transaction reads SQLite rows with no new input channel.
- Trust the caller's transaction boundary. Treat persisted data as
  untrusted, including paths sharing a redirected location.
- Use existing checked decoders and bound queries, iterative assignment
  and a database error for inconsistent evidence.
- Consistent damage without surviving witnesses remains undetectable.
  Delivery authentication and media access stay outside this reader.
