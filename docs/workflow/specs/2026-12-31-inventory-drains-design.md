# Checked inventory proof and selection (#1338)

## Global Constraints

Rust 1.95.0, Tokio, SQLite and existing dependencies. Keep SQL in
voom-store and orchestration in the control plane. Preserve typed IDs,
the CLI envelope and the owner, ticket and full-scan contracts. Use
isolated generated fixtures. Support Linux and macOS.

## Phase boundary

[ADR 0193](../../adr/0193-inventory-drains.md) binds proof to the
publishing session in migration 0068. Keep existing explicit verification
and traversal behavior. #1464 owns reporting, coverage, path and state
filters and retry diagnostics. #1463 owns capture, paging, pause, budgets,
priority, upgrades, drain and oversize diagnostics and scheduling.

## Checked entries

Persist a nullable publisher session beside verified_at. Assign both on
publication, retain both only through unchanged re-inventory and clear
both together on omission, loss of proof or changed group. Backfill the
latest direct source at or before the indexed sighting only where a
timestamp already exists. Upgrade cannot manufacture a timestamp.

Read one snapshot for each existing inventory page or selection. Require
a consistent timestamp and publisher pair, no contradictory hold, and an
accepted full or selected publication on that root and locator at that
instant. Validate batch positions and publication bounds, including
intervening inherited observations. A later same-root sighting
contradicts an older pointer. A live entry cannot predate a definite
inventory omission or attributed retirement. Recheck selected evidence
against its original pin when present. Preserve accepted proof after
later interruption. A processed full batch can contain an unpublished
protected replacement. Use established publication evidence when
available. Full publication may differ from discovery metadata. Require
agreement for inheritance.

Follow the locator through intervening inventory and full walks. Reject
inherited proof across a definite omission, retirement, changed epoch,
discovery or group. Reject demonstrable loss of inherited proof. A full
batch accepted before indexing can have no indexed verification even
when publication and a later listing match. Use the root and batch
boundary for that ambiguity. A full walk can leave a path unread.

Check epoch order independently of proof continuity. For each live entry
with an earlier direct sighting, follow the root's inventory and full
walks from that sighting through the latest indexed observation. Compare
epochs even when a walk has no sighting, the proof was cleared or
inheritance already broke. A decrease is a database error. An advance
breaks inheritance but permits cleared proof. Neither a later activation
nor an unread gap excuses an earlier reversal.

Use the existing root and session index. Group overlapping ranges with
the same end in a page. Bound each read and carry order across reads.
Each direct source, including a selected verification, must precede its
first following walk in epoch order. Other primaries' selected sessions
are outside this walk history. Validate the same ranges on explicit
selection before returning a usable or provisional entry. Keep the
existing legacy publication rules and scans outside this interval.

Require the original inventory lease to exist for a pinned publication,
including after re-inventory and a newer request. Share the bound group
and digest read with linked request attempts. Validate root, chronology,
owner, epoch and pin in their existing contexts. Neither a provisional
waiting request nor a legacy unpinned publication supplies this binding.

For retained publication and direct evidence used by inventory history,
check that SQLite can see named proof and sidecar fields. Decode through
the existing observation reader. Check provider-relative sidecar
locators and representable sizes even for a full publication without a
current group. Keep the exception for unverified pre-index full
sightings. Structural checks cannot reestablish the bytes behind
metadata.

Independently derive expected membership from the latest succeeded
inventory. A bound revision must have a group for each observed primary,
including singletons. Compare the primary, group and raw link. Reject a
lost or redirected reference. Separately apply the latest attempt,
sighting source, epoch and absence filters. A newer incomplete attempt
or full sighting can prevent selection without invalidating the saved
reference. Structural contradictions yield database errors before
business classification. Reuse existing completion and publication
rules. Only successful full scans can retire verified locations for
absence. Keep existing replacement behavior for changed bytes at the
same address.

## Checked groups

Check usable current membership at the shared entry reader, before
returning a listed entry or an eligible key for a new request. Read
the current revision's saved primary, batch position and sidecars with
the same indexed checks used for the pinned group. Verify any prior
assignment against that group's digest, including an attempt that
failed before publishing a batch. An unattempted group has no saved
digest. Only admission creates the assignment. An active sibling
can delay admission. It cannot delay detecting malformed current
members until after a request and its event have committed.

When following inherited evidence, check referenced inventory bindings
against actual leases before comparing groups or treating them as
absent. An unbound legacy inventory can have no groups. A bound
successful inventory with a sighting requires even a singleton group.
An interrupted walk can have staged groups. It cannot replace completed
membership. Preserve provisional waiting keys and existing zero-attempt
request semantics. No catalog read grants authority over media bytes.

## Ticket identity

A root can advance to another epoch with the same owner. Validate the
owner and reject a future epoch. Compare session and attempt request
links, retaining the indexed parent and count checks. Before treating
any evidence as unbound, resolve every surviving ticket identity.

- A request attempt names its ticket. Its verification pin must agree
  with its expected inventory revision. A started linked inventory
  needs its scoped lease.
- A scoped inventory lease identifies its ticket even when admitted
  directly on an idle root.
- A verification pin identifies its ticket and any associated lease.
  Check for a pin on every evidence session. A pin on a full or
  inventory walk is contradictory, including on an intervening walk.
  Migration 0066 introduced pins before 0067 introduced requests.
  Preserve that intermediate shape and older unpinned verification.

Require the available identities to agree and check the shared ticket
once per binding read against the session, owner, root and scope.
Validate its recorded lease without requiring it to be live. Preserve
the existing valid unlinked and unbound cases. A provisional waiting
key carries no proof. Reject contradictions as database errors before
a domain conflict, admission, waiting request or event.

## Success

Prove upgrade and legacy compatibility, historical and current group
checks, accepted positions, direct and inherited publication, interruption
and exclusions. Reject a malformed group during contention without
adding a request or event. Reject a lost intermediate binding with
three revisions. Test valid upgraded 0066 proof and a redirected pin
before and after unchanged re-inventory. Exercise the existing CLI envelope and generated
membership acceptance. Keep reporting controls out of this phase.

## Failure model

- Actors and deployments
  - Local operators, storage owners and concurrent control-plane clients.
- Invariants and assets at stake
  - Publisher and group integrity, explicit reads, atomic selection and
    full-scan authority over retirement for absence.
- Accepted failure classes
  - A later page can observe newer state. Unknown historical facts
    cannot supply verification. A full walk can leave a path unread.
- Covered elsewhere
  - #1328 owns membership construction, #1337, #1458 and #1459 own
    request recovery, #1330 owns SMB experiments, #1464 owns reporting
    and #1463 owns scheduling.

## Threat model

- Extend the existing store entry reader and publisher reference.
  No new CLI, network or scheduling surface.
- Treat catalog rows including owner observations as untrusted.
  Existing local catalog access and clock provide authority.
- Validate typed IDs, group facts and accepted positions. Bind query
  values, decode structural proof in the store, page large reads and
  keep raw proof out of diagnostics. Retain owner and admission checks,
  request ordering, database errors and the existing single CLI envelope.
- Coherent catalog replacement and a compromised host clock are outside
  this local administration model.
