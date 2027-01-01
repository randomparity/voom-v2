# Movie locations across missing sightings

## Scope

For #1473 extend the shared store projection in
[ADR 0193](../../adr/0193-inventory-drains.md). Listing and waiting
selection already check publication and inheritance inside one snapshot.
Keep the validation there. Replaying the completion writer would need
historical filesystem state and would risk changing full scans.

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked
SQLite decoding, caller-owned transactions, owner-only byte reads,
control-plane publication, durable tickets, full-scan semantics and CLI
envelopes. No schema change. Metadata alone cannot authorize operations.

## Omission and acquisition (C1)

Check the entry from the direct publisher or first discovery through
the latest local start. Preserve #1471's movement bounds, verification
starts, legacy insertion, changed groups and prior viable acquisitions.
An interrupted walk may publish a sighting. Only a completed inventory
or full walk can make an unseen path missing.

An inventory omission or a retirement at the path forces absence.
A full walk without a retirement could have skipped an unread path
or subtree, preserving the entry. For the readable alternative, a file
through the start watermark still at that address when the writer ran
would retire unless protected. Use named evidence and the existing
possible primary index, including unlisted primary addresses. Roles and
unread lists are historical possibilities. Current bundle membership
alone cannot prove past protection.

Keep that choice tied to the lookup it explains. A verified file relisted
unchanged after an omission needs a readable explanation to lose proof.
If allocation was proved and the only move takes the held file away
after that lookup, the file had to survive at the old address. A valid
older acquisition, independent change, possible late arrival, protection
or affordable return can avoid this contradiction.

For missing entries, check the first readable omission after the final
sighting. Earlier possible full omissions may have been unread. A forced
omission closes the window. Retirement precedes this lookup, so a file
retired there cannot become its hold. Later walks leave a missing hold
alone. Preserve the membership conflict for a bare missing flag with
no held file and no later completed lookup.

## Retirement evidence (C2)

Seek the next retirement at the address, including the current walk.
An immobile retiree occupied the path from allocation through that
walk's start. Reconcile exact starts, other fixed occupants and previous
retirements across pages. A later immobile successor already allocated
at the preceding retirement cannot also have occupied the address.
Keep later arrivals and moved successors possible.

Check the actual root and locator of a held file even after a rename or
transfer, including destinations with no inventory row. Require a unique
retiree there for the attributed successful full scan, matching time,
count and watermark, with no observation or named sidecar protection.
Even a moved retiree cannot share its destination at retirement with an
immobile live or later retired file already allocated at that start.
Keep foreign starts separate from the local ordering. Do not infer a
retirement scan from an undated legacy end.

## Success (C3)

Exercise C1 and C2 through listing and waiting selection. Contradictions
return database errors before classification with unchanged request and
event counts on a busy root. Share scan and protection reads per page,
seek retirements by address and measure the work in tests. Exercise the
generated membership fixture and document operator diagnostics.

## Failure model

- Actors and deployments
  - Operators and control-plane callers sharing SQLite with running scans.
- Invariants and assets at stake
  - Verification, missing holds, location history and atomic request admission.
- Accepted failure classes
  - Multiple viable histories when unrecorded moves, arrivals, roles or
    unread paths leave the persisted evidence ambiguous.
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
