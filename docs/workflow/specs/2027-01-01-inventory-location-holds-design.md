# Inherited inventory locations

## Problem and scope

A retained verification and a withheld location answer different questions.
A relist can look up a different file at the same address. For #1471 extend
the shared store reader in [ADR 0193](../../adr/0193-inventory-drains.md).
Listing and waiting selection already call it before classification.
A separate reader would duplicate #1467 chronology and coverage checks.
Checking just the current live row loses retired occupants.

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked
SQLite decoding, caller-owned transactions, owner-only byte reads,
control-plane publication, durable tickets, full-scan semantics and CLI
envelopes. No schema change. Metadata alone cannot authorize operations.

## Evidence and transitions

- C1. Follow the existing interval from the direct source or first inventory
  sighting. At each started session update the allocation bound, including
  starts after the last active relist through the latest local session and
  verification starts. An immobile live file, scan retiree or later witnessed
  immobile occupant constrains the address while known alive. A smaller mark
  rules out its earlier acquisition. A prior higher allocation can make
  that smaller mark contradictory. A verification cannot imply absence.
- Include the current retiree at starts through its own full walk. Check
  root, address, count, time, epoch, watermark, successful completion and
  absence of observation or explicit sidecar protection. Retire before
  omission lookup. Another file cannot arrive between those operations.
- Inventory omission or attributed retirement forces absence. Other
  successful full walks may have skipped an unread path. They can explain
  absence only if a pre-start immobile survivor could be protected by a
  named sidecar or viable primary using the existing completion rules.
  Interrupted walks cannot establish an omission.
- C2. At adjacent sightings compare discovery, root epoch and group as
  the writer does. Track proof separately from possible acquisitions of
  the stored hold, including an empty hold. Carry an earlier explanation
  across unchanged discovery. Also consider a fresh lookup on a possible
  omission. Replace earlier explanations after a definite absence, changed
  discovery, unsupported direct predecessor or changed group.
- A lookup cannot acquire a locally retired ID at or after retirement or
  bypass a different known occupant. Do not assume that a moved file or
  later arrival was there earlier. Equal size permits an empty hold on a
  possible first insertion only. Group changes repeat lookup at completion.
- For a missing entry, consider the first feasible omission after the last
  sighting, including direct sightings. Stop proposing acquisitions after
  a definite omission. The stored hold must fit that later lookup, even
  if a prior one could have acquired it. Later retirement alone does not
  disprove a valid earlier acquisition.
- C3. Preserve indexed walk bounds and shared start ranges. Seek retirement
  by root and locator. Share paged sidecar checks and lazy primary evidence
  across the listing page. Retain the merged batch and index caches.
  No full completion replay or media access.

## Acquisition bounds and retirement evidence

A hold is feasible if one of its allowed lookups could have acquired it.
Keep its local acquisition window separate from address occupancy. Deduct
retirement from the location epoch before counting moves. Local session
ordering cannot date foreign scans, which can overlap local ones.

- At a start below the held ID, a file required on this root through
  that start cannot have been acquired earlier. With a prior allocation
  mark covering that ID and no spare move for arrival, continuous local
  presence would make that start impossible. A rename within the root
  leaves the file on it. A departure and return require two moves.
- For a final foreign address and one available move, a lower local
  mark after proven allocation dates departure at or before that start.
  Keep earlier lookups, close the window for new ones. This also applies
  to undated local retirement when the file had to start on this root.
  Before proven allocation, allow an arrival during a walk. With enough
  moves, allow a later return when the evidence permits it.
- For both an original retiree and a held file at its destination,
  check the actual root, locator and retiring scan together. Exactly
  one retired location must match. Validate its identity, epoch, time,
  watermark, count and successful full completion. Exclude observed
  and named sidecar paths there, including addresses with no inventory
  entry. Reuse page evidence and a bounded index seek. Preserve the
  current retiree at all starts through its retiring walk.

## Success

Both consumers reject the five #1471 contradictions before classification.
Use a busy root to check unchanged request and event counts. Preserve real
unread paths, viable earlier holds, legacy equal sizes, moves, replacements
and later arrivals. Check indexed seeks and page work as the evidence grows.
Reject a post-departure reacquisition and a duplicate destination retiree.
Keep an unchanged relist with a prior hold, late arrivals and viable returns.
Run the generated membership scenario and document operator impact.

## Failure model

- Actors and deployments
  - Operators and control-plane callers sharing an SQLite catalog with scan writers.
- Invariants and assets at stake
  - Usable proof, correct withheld ID, consistent listing and request history.
  - Database errors for contradictions without partial writes.
- Accepted failure classes
  - Unrecorded movement, arrival and unread paths can leave multiple
    feasible histories. Retain them when the persisted facts do not decide.
- Covered elsewhere
  - #1467 checks walk and group chronology. #1468 checks historical
    eligibility. #1465 checks publication. #1464 and #1463 own reports
    and scheduling. #1330 owns SMB experiments.

## Threat model

- Boundary inventory. No new external boundary. More SQLite location,
  version and observation fields enter the existing read validator.
- Actors. A local operator can supply a damaged catalog. Trust the store
  transaction and installed code, treat persisted values as untrusted.
- Controls. Bind values, check typed IDs, sizes, epochs and timestamps,
  bound page reads, reuse sidecar decoders and report contradictions as
  database errors without echoing raw payloads. Preserve SQL failure causes.
- Outside scope. Coordinated rewrites leaving a feasible history cannot be
  distinguished from genuine writes with these records. Worker access
  control and byte verification remain with the existing owner protocol.
