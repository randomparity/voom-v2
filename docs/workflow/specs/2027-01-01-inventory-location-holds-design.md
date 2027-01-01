# Active inventory location lookups

## Problem and scope

A matching relist can inherit a hold. A new discovery or changed group must
look up the live file again. For #1471, check which lookup could have
supplied an active entry's current hold, including an empty hold. Use
the existing #1467 proof reader in [ADR 0193](../../adr/0193-inventory-drains.md).
It already handles chronology, group comparison and accepted coverage
before listing and waiting selection. Repeating that work per entry would
lose page sharing.

The split after review six assigns omission feasibility, missing-entry
acquisitions, unread paths, retirement validation and survivor protection
to #1473. That includes both fourth-review cases from #1467 and the
renamed survivor after a full omission. Keep the merged proof checks for
missing entries. Preserve direct publication checks. Without an inherited
lookup there is no additional location decision.

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked
SQLite decoding, caller-owned transactions, owner-only byte reads,
control-plane publication, durable tickets, full-scan semantics and CLI
envelopes. No schema change. Metadata alone cannot authorize operations.

## Evidence and transitions

- C1. For active inheritance, share checked starts from the direct source
  or first inventory sighting through the latest local session. Use the
  publisher's start as the initial allocation bound. A later verification
  can constrain earlier acquisition even after the final inventory. It
  cannot make a path missing.
- For each entry, follow the held file and today's live occupant
  independently through those same starts. Even an empty hold requires
  checking that occupant. A higher mark proves allocation, an exact
  mark requires local presence, and a lower mark after allocation
  requires absence. Count each forced arrival once. Repeated exclusions
  need no further moves until a local witness or an acquisition.
- Once an exact local start spends the last available move on arrival,
  the file must occupy its current address from then on. If a move
  remains it can be renamed later. If arrival is only required after
  the lookup, allow later occupancy. A lower mark before allocation
  alone cannot require travel.
- An immobile location fixes the address from allocation through
  its last proven presence, including a later witness before retirement.
  A lower mark during that interval is contradictory. A movable file
  can appear at several starts before a same-root rename.
- Deduct retirement from the location epoch before counting moves. A
  same-root rename leaves the file on that root. A departure and return
  require two moves. A single departure after proven allocation and a
  lower local mark can close the window for new local acquisitions while
  preserving an earlier one. Apply this bound also to undated retirement.
  Allow arrivals during a walk, and returns when enough moves remain.
  A recorded local retirement closes the acquisition window. A foreign
  retiring session does not order lookups on this root.
- Charge movement per viable acquisition. After allocation is proven, an
  excluding start means a new lookup needs an inbound move. A later
  excluding start before a required local endpoint also needs departure
  and return. These cost three moves together. If first allocation can
  occur during lookup, two suffice. Keep the least costly viable earlier
  explanation through matching sightings. A final rename may occur on
  return, so count only the minimum necessary moves.
- C2. Compare adjacent sightings as the writer does. Track proof and
  possible acquisitions separately. A matching sighting can keep the
  previous hold. A changed group always performs another lookup, even
  on first insertion. A changed discovery, unsupported direct predecessor
  or relist after definite absence also requires a new explanation.
- A completed inventory omission or a recorded retirement at that address
  forces a relist lookup. Other completed full omissions can leave the
  previous proof intact or permit a fresh lookup, as in #1467. Interrupted
  walks do not establish omission. #1473 will constrain those explanations
  by protection and validate retirement attribution and occupancy through
  the retiring walk.
- A lookup cannot skip a known different occupant. Only a possible first
  insertion without a changed group can leave an equal-size legacy file
  unheld. A differently sized witnessed successor needs a hold.
- C3. Keep the bounded walk query, shared start ranges and indexed
  address lookups. Read later marks once per page. Avoid replaying
  completion or reading media.

## Success

Reject a relisted retired ID without replacement, an unheld different-size
legacy successor and a missing hold after group change. Exercise both
readers and check request and event totals on a busy root. Preserve
legitimate upgrades, unchanged relists, moves, returns, replacements
and later arrivals. Measure shared work across trailing starts. Run
the generated membership scenario and document the split for operators.

## Failure model

- Actors and deployments
  - Operators and control-plane callers sharing an SQLite catalog with scan writers.
- Invariants and assets at stake
  - Usable proof, correct withheld ID and consistent listing and request history.
  - Database errors for contradictions without partial writes.
- Accepted failure classes
  - Unrecorded movement and arrival can leave multiple feasible histories.
    Retain them when the persisted facts do not decide.
- Covered elsewhere
  - #1473 owns omissions, survivor protection and retirement validation.
    #1467 checks walk and group chronology. #1468 checks historical
    eligibility. #1465 checks publication. #1464 and #1463 own reports
    and scheduling. #1330 owns SMB experiments.

## Threat model

- Boundary inventory. More SQLite location and version fields enter
  the existing store validator. Public formats stay the same.
- Actors. A local operator can supply a damaged catalog. Trust the store
  transaction and installed code, treat persisted values as untrusted.
- Controls. Bind values, check IDs, sizes, epochs and timestamps,
  bound page reads and return database errors without echoing raw
  payloads. Preserve SQL failure causes.
- Outside scope. Coordinated rewrites leaving a feasible history cannot be
  distinguished from genuine writes with these records. Worker access
  control and byte verification remain with the existing owner protocol.
