# Inventory publishers and current selection (#1338)

## Global Constraints

Rust 1.95.0, Tokio, SQLite and existing dependencies. Keep SQL in
voom-store and orchestration in the control plane. Preserve typed IDs,
the CLI envelope and the owner, ticket and full-scan contracts. Use
isolated generated fixtures. Support Linux and macOS.

## Phase boundary

[ADR 0193](../../adr/0193-inventory-drains.md) covers the publisher
reference and present eligibility. The [approved split](https://github.com/randomparity/voom-v2/issues/1338#issuecomment-8268178072)
moves publication history, earlier assignment and pin chronology,
inherited evidence, unread gaps and legacy reader compatibility to
#1465, including the lost-proof case from pass 15. Do not traverse
historical proof for listing and selection here. Preserve existing
full-scan validation. #1464 owns coverage and filters. #1463 owns
capture, limits, fairness, scheduling and drain diagnostics.

## Publisher reference

Add a nullable session foreign key in migration 0068. Backfill from
the most recent same-root full or selected observation of the path
through the indexed sighting only where a timestamp already exists.
Keep the queue and existing timestamps. Preserve the supporting
indexes for subsequent history checks. Follow binary-first upgrade
and matching backup rollback.

Write the publishing session and timestamp together. Carry both
through unchanged inventory and clear both on proof loss, group
change or omission. Keep existing hold and full-scan authority rules.
Check the pair's presence and reference bounds in the current entry.
The pair alone cannot certify the publication or authorize operations.

## Current entry

Use one read snapshot per page or selection. Before classification,
require a current observation with matching locator, root, started
session and accepted batch position. Apply this in every scope,
including missing, stale and provisional cases. Check only the
session supplying the sighting here. A different walk that has not
yet observed the movie may still be an unstarted waiting key.
Reuse the batch checks per referenced batch within each page.
Reject a superseded pointer, definite omission or
attributed retirement inconsistent with current presence. A full
walk may leave a path unread. Derive expected membership from the
latest successful inventory. Only a bound completion that saw the
primary supplies a group. A newer unbound completion clears the earlier
link. Check the sighting, group and link even for a singleton.
Keep the latest attempt separate. A newer
interrupted walk may prevent selection. Preserve unbound entries,
missing state and legitimate stale epochs.

Check the root owner and available request attempt, scoped inventory
lease and verification pin identities for the last session and the
usable inventory. Require agreement and validate the ticket and
recorded lease without requiring liveness. Preserve directly admitted
walks and 0066 verification pins without request rows. Compare current
group members with the indexed primary, validate the stored assignment
even after a failed attempt and leave its creation to admission. For
a usable group whose latest sighting is a selected verification, check
that observation against its group and current publisher.
A provisional waiting key cannot supply proof. Keep transaction,
mutation and event order. Return existing database errors for detected
contradictions before business classification or a new request.

## Success

Prove migration and paired writes, preserve unbound and stale entries,
and reject corrupt current groups, assignments, owner and ticket
links in listing and selection. Reject unstarted and out-of-progress
sightings, false presence after a full retirement and loss of a
selected file key match or both publisher fields. Preserve valid
provisional waiting. Under contention check unchanged
requests and events on error. Require existing envelopes and isolated
membership acceptance. No new CLI command or media read.

## Failure model

- Actors and deployments
  - Local operators, storage owners and concurrent control-plane clients.
- Invariants and assets at stake
  - Group integrity, explicit reads, atomic selection and full-scan
    authority over retirement for absence.
- Accepted failure classes
  - A later page may observe newer state. Unknown legacy facts cannot
    create proof. A full walk can leave a path unread.
- Covered elsewhere
  - #1328 membership construction, #1337, #1458 and #1459 request
    recovery, #1330 SMB experiments and the phases listed above.

## Threat model

- Extend the existing store entry reader and publisher reference.
  No new CLI, network or scheduling surface.
- Treat catalog rows including owner observations as untrusted.
  Existing local catalog access and clock provide authority.
- Check typed IDs, primary and sidecar facts, assignment, owner and
  ticket links. Bind values and keep raw proof out of diagnostics.
- Coherent catalog replacement and a compromised clock are outside
  this local administration model.
