# Movie locations across missing sightings

## Scope

For #1473 check the original inventory address in the shared projection of
[ADR 0193](../../adr/0193-inventory-drains.md). Listing and waiting
selection already check publication and inheritance inside one snapshot.
Keep the validation there. Replaying the completion writer would need
historical filesystem state and would risk changing full scans.
#1475 owns separate retirement checks at a held file’s final address,
including carried holds, unlisted destinations and successor bounds.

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
Cover the intervals between local walks. A retirement after the
publisher or after another retirement can name a scan on a different
root even when the next local walk contains no retirement.
An immobile retiree occupied the path from allocation through that
walk's start. Reconcile exact starts, other fixed occupants and previous
retirements across pages. A later immobile successor already allocated
at the preceding retirement cannot also have occupied the address.
Keep later arrivals and successors with spare moves possible.

Use the local walk’s validated root, time, count and watermark.
An attributed retirement needs a unique rooted file at the original
path. Reject an observation there by the retiring publisher or any
later retiring walk. Check named protection using the inventory entry.
A different retiree can prevent a fresh hold if the only move must
follow acquisition. An already acquired missing hold that must still
end here needs a departure and return around a competing retirement.
A file that left or retired earlier may keep its original acquisition.

## Movement at the original address

Use the same visit calculation for the live occupant, held file and
each file later retired at this path. Count epoch increments left after
retirement. A higher start mark proves allocation of smaller IDs. An
exact mark also proves presence on this root. A lower mark after
allocation requires an arrival. After an exact mark it costs a departure
and a return. Consecutive exclusions may describe the same absence.

A zero-move file stays at its address from allocation. A file that spent
its last move arriving must occupy its final address once the arrival is
witnessed. An unwitnessed arrival or a spare rename can allow a later
arrival at the address. A retiring file must afford the visits through
its own start. It occupies the address at completion before the missing
lookup. Apply the same fixed occupancy check at the preceding retirement
to rule out overlap. Keep earlier viable acquisitions, including an
undated end when no later exact witness proves survival.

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

## Movement after acquisition

Acquisition proves presence at the original address even when the
start named a higher file. Start a route there with the minimum cost
to reach that lookup. Keep the cheapest feasible cost at each of
three positions. These are the original address, another path on this root,
or off this root. Staying costs zero. Changing position costs one.
The other paths are interchangeable for original-address evidence.
Charge any move to the final position and require the total to fit the
file's available moves. Reserve the retirement increment separately.

Apply every constraint at its own instant. At each later start a
lower mark forces absence from this root, an exact mark requires
presence on it, and a different known occupant rules out the original
address. Apply simultaneous constraints together before allowing a
move. A different file retired here also excludes this address at
completion. Consecutive exclusions can share an absence. An intervening
exact return can require another move even if the final address agrees
with the first lookup. Continue through an attributed local retirement's
start, then check the final position before its completion. An undated
end may occur immediately after acquisition or the last exact witness,
whichever is later. Once an off-root departure can be final, subsequent
local exclusions add no cost.

Seed each eligible acquisition with the actual minimum cost to
reach the path. For the file being looked up, begin with any position
possible and apply the same constraints once its allocation is known.
If another file occupied this address at a start or retirement, an
already allocated file must spend a move to enter afterward. One
arrival may cover a prior root exclusion as well. Keep this cost
separate from routes conditional on earlier optional acquisitions.

Preserve viable earlier routes across unchanged sightings. Merge fresh
alternatives only where the writer could repeat the lookup. A new
required lookup resets the earlier routes. Keep the first forced
missing lookup boundary. A missing entry with no held file still
requires an empty lookup when the evidence requires one. Retain the
verified retirement index and the pre-acquisition bounds. The new
post-acquisition calculation uses constant space, linear work in
events and no additional database reads.

## Success (C3)

Exercise C1 and C2 through listing and waiting selection. Contradictions
return database errors before classification with unchanged request and
event counts on a busy root. Share scan and protection reads per page,
seek retirements at the original path and measure the work in tests. Exercise the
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
