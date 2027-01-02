# Movie holds after a readable omission

## Problem

An unchanged inventory can lose verification if an intervening walk marked
the entry missing. For #1476, a hold acquired at that relist must fit one
history. A file already allocated elsewhere may need a move to enter the
path after the omission. It cannot spend that move again to leave or return.

## Scope

Extend the shared publication reader in voom-store. Listing and waiting
selection already call it before classification. Keep the same snapshot,
error ordering, transactions and control-plane callers. No migration or new
authority follows from this check. Preserve the full-scan writer, owner-only
byte access and ticket scheduling from #1327.

## Decisions

- C1. Replay successful omissions in order. An inventory omission or attributed
  retirement establishes a gap. For a full walk without retirement, unread
  preserves the entry. Readable clears proof and takes the first missing
  lookup after retirement. A forced survivor subject to retirement needs
  a named sidecar or a viable protecting primary in that walk. Share the
  existing evidence per page. Validate primary retirement attribution
  against the completing walk before relying on protection. Keep looking past an optional gap if it
  could have been unread. A definite gap ends first-lookup choices.
- For a missing entry, discard acquisitions through its last sighting.
  Require the surviving live ID or vacancy at a possible first lookup.
  A held ID cannot be acquired at or after its local retirement. Preserve
  the legacy missing conflict without a hold or subsequent successful walk.
  An unchanged active relist can carry an earlier acquisition. Preserve
  independent discovery or group changes and legacy insertion rules.
- C2. Carry minimum moves to the path, another path on this root and off
  root. Apply simultaneous root and occupancy constraints before permitting
  one move. Apply start evidence after allocation and include original-path
  retirements. After acquisition, the file exists through a dated local end.
  An undated end can follow the last exact start or acquisition, whichever
  is later. Reserve the retirement increment separately from movement.
- Before acquisition track both unrestricted histories and histories with
  a readable full gap since the last sighting. At an eligible omission copy
  the unrestricted costs and exclude the path at completion for an
  unprotected file within the retirement watermark. Merge by minimum at
  each position. Only a lookup relying on this gap uses these costs.
  A missing lookup is in that completion, so cannot use a later arrival.
  For a required new lookup discard the prior acquisition. Otherwise keep
  viable alternatives. Minima suffice because future move costs depend on
  present position and whether the required event occurred.
- Charging each optional omission would reject independent changes and
  genuine unread histories. Replaying from scratch per candidate would
  repeat the same start and retirement checks.

## Success

- C1 and C3. Both readers reject the single-rename contradiction and
  acquisition after retirement with database errors. Requests and events
  remain unchanged on the busy root. Valid survivors, late arrivals,
  earlier lookups, departures and undated ends remain possible.
- C2. Two moves fail and three suffice for entry followed by departure and
  return after a readable omission or competing occupancy. Compare short
  histories to explicit position enumeration. Count updates as history
  grows and verify shared reads across history pages.
- C3. Retain the CLI recovery contract. Run the generated 5,463-movie
  membership exercise and report local timings separately from SMB.

## Failure model

- Actors and deployments
  - Local catalog operators, concurrent requests and scan workers on SQLite.
- Invariants and assets at stake
  - Preserved proof, viable holds, request and event atomicity, bounded replay.
- Accepted failure classes
  - Unrecorded moves or unread paths can leave several plausible histories.
    The catalog can disprove contradictions but cannot identify the true path.
  - As in the existing per-entry check, joint assignment of one location
    across several inventory entries lacks a complete durable history.
- Covered elsewhere
  - #1473 checks original-address retirement facts. #1475 checks the
    held destination. Reporting and scheduling belong to #1464 and #1463.

## Threat model

- Added boundaries are none. Extend existing reads of held locations and
  protection evidence to omitted paths in the store.
- Operators can supply paths and persisted rows can be malformed. Trust
  the transaction snapshot for consistency only.
- Use typed IDs and checked decoding, bound query arguments, existing
  ordered pages and shared evidence. Keep corruption diagnostics free of
  payloads. Validate before request or event writes.
- This check cannot authenticate media or prove that a consistent catalog
  reflects current bytes. Owner verification remains required under #1327.
