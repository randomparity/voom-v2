# Check retirements at the original movie address

## Scope

For #1473 extend the shared publication history of
[ADR 0193](../../adr/0193-inventory-drains.md). Keep both readers
in the existing transaction. Keep #1471 acquisition and relist rules.
#1476 owns feasibility of omissions, survivor protection and missing
hold routes. #1475 owns held destinations and carried holds.

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked
SQLite decoding, caller-owned transactions, owner-only byte reads,
control-plane publication, durable tickets, full-scan semantics and CLI
envelopes. No schema change. Metadata alone cannot authorize operations.

## Attribution (C1)

At the entry’s root and path, include the direct publisher or first
discovery through the latest local scan, even after the last sighting
of a missing entry. Reject a publisher retiring its own observed path.
Seek each subsequent retirement by address and scan independently
of local walk pages. A foreign scan between local walks or beyond
the local endpoint cannot own a retirement here.

Require a complete rooted address, a positive epoch and matching
completion time. The scan must be a successful full walk. Use its
validated count, root and start watermark. Require at most one file
per address per retirement scan. Reject an observed primary or named
sidecar there using the same exclusion as the completion writer.
Current bundle roles alone cannot establish protection through another
primary at an earlier completion. Share the scan and sidecar reads
across entries on a page.

### Sidecar evidence

A SQL NULL in the writer’s list of excluded sidecars prevents every
retirement. Filtering to matching inventory paths first loses that fact.
For each retiring walk check evidence structure before selecting matches.
An observation may lack evidence. Evidence must be an object and may
omit the sidecar list. A present list must be an array whose members
are objects with named text locators. Reject positional, absent or
null locators even on observations with no matching inventory entry.

Use one scan of that walk’s observations per listing page or selection.
Only the scalar validity result crosses the database boundary for this
check. Keep the existing paged match query and typed checks on matching
payloads. An unrelated valid sidecar still allows retirement. Leave
completion candidates and the completion caller of the shared lookup
unchanged. Measure how work grows with unrelated observations for one
entry and a shared page, including the cost of a later match.

## Occupancy (C2)

Reserve one epoch increment for retirement. An immobile file occupies
this path from allocation until its retirement. A higher local start
mark proves allocation of smaller IDs. An exact mark proves presence
on this root. A lower mark after allocation requires an arrival.
After an exact mark it costs a departure and return. Consecutive
exclusions may describe the same absence.

Include the publisher, verification starts and each retiring walk’s
own start. Once a required arrival using the last move is witnessed,
the retiree must occupy this address. A spare move or unwitnessed
arrival can allow the file to enter later. Reconcile fixed occupants
with existing evidence of live and retired files. At the retirement
itself the path must permit the retiring file even if it could arrive
after the start. A successor already fixed there cannot coexist.

Use the existing indexed retirement cursor to identify the candidates
before advancing through starts. Track the IDs awaiting exclusion in
sorted order. At each start remove and update only those strictly above
the mark through the allocation maximum. An exact witness puts its ID
back in the set. This accounts for prior starts of every later retiree
without scanning the prefix again. For S starts and R retirements the
movement work per path is O((S + R + 1) log(R + 3)) with O(R + 1)
additional state. Each unique retirement needs a different local full
walk. Check this as rows are read, bounding the list by local history.
Keep every movement index inside the projection transaction.

## Success (C3)

Both listing and waiting selection reject contradictions as database
errors before classification. Verify unchanged request and event counts
on a busy root, legacy and interrupted histories, sequential equivalence
of visit costs and bounded work across pages. Exercise generated
membership and document diagnostics.

## Failure model

- Actors and deployments
  - Operators and control-plane callers sharing SQLite with running scans.
- Invariants and assets at stake
  - Verification, occupancy, location history and atomic request admission.
- Accepted failure classes
  - Multiple viable histories when unrecorded moves, arrivals, or roles
    leave the persisted evidence ambiguous.
- Covered elsewhere
  - #1467 checks walk chronology, #1471 movement and relist eligibility,
    #1468 admission, #1465 publication, #1464 reporting, #1463 scheduling.

## Threat model

- Boundary inventory. Additional untrusted scan, location and observation
  fields enter the existing projection. No new external input.
- Actors. A local operator may provide damaged storage. Trust installed
  code and transaction isolation.
- Controls. Bind SQL parameters, check persisted types and relations,
  page history reads, preserve query failures and avoid echoing raw data.
- Outside scope. A coordinated rewrite yielding a viable history cannot
  be distinguished from genuine writes. Owner authentication stays with
  the worker protocol.
