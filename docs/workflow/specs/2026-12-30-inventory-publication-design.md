# Validate historical inventory membership

A new walk can inherit a hold or verification from an older listing.
Its primary alone cannot explain an earlier change in sidecars. Check
the durable evidence before accepting that explanation. See #1391 and
[ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Use workspace Rust 1.95.0, SQLite and existing dependencies on Linux
and macOS. Use generated fixtures. Keep typed IDs, checked decoding,
owner byte access, durable tickets and control-plane authority.

## Scope and success

- C1. Check the accepted batch ledger and one group per observation
  on each completed grouped inventory consulted. Allow true omissions.
  Unbound inventories have no groups.
- C2. Check previous overlap, lease links and latest references before
  count conflicts. Check that referenced batches fit one history
  per session. Preserve existing source and location checks.
- C3. Return a database error on damaged history even with wrong counts.
  A caller committing after rejection sees unchanged entries, holds,
  references and running status.
- C4. Interpret completed membership when tracing hold acquisition.
  Neither an interrupted nor a legacy listing establishes a group.
  Distinguish absent direct history and a full observation without proof
  from a selected verification missing required evidence.
- C5. Amend ADR 0188. Keep the current store API. #1450 owns the writer,
  incoming overlap, tally, active eligibility and integration. #1354
  owns authenticated delivery. #1353 owns direct verification.

## Design

Extend inventory completion validation in the caller's transaction.
Use the existing paged history. Check both sides of a historical group
comparison. Resolve the previous successful inventory once per
grouped source across pages, including absence. Record earlier
inventories reached through sightings, predecessors, gaps and the
starts between sightings. Include the
latest success even on an empty walk. Check each recorded inventory
once across all paths. Without a binding it must have no groups.
With a binding, validate the lease and every stored group against
its observation. Interrupted staging allows partial coverage and
requires nonempty groups. Only a completed grouped walk requires
full ledger coverage, one group per observation and no overlap.
Check references separately against the latest inventory, including
primaries since verified or missing.

Use one ordered set of checked batch positions per preparation.
Register ordinary sources, direct observations even without proof,
and staged rows on interrupted inventories. Validate the individual
row and its batch before sharing the position. Check actual ordinals,
predecessor totals and the session frontier. Direct and interrupted
staged sightings require valid acceptance times. Ordinary sightings
retain their existing checks. A pre-index full batch that need never
have supplied an indexed observation need not supply its timestamp.
Insert each distinct session and sequence once. Check both neighbors
in that session across pages and deferred comparisons. Each intervening
batch must account for one to a thousand observations. A missing stage
on another primary does not imply a missing observation.

Compare ordered sidecars by locator, identity, size, role and timestamp
instant. Seek the latest direct observation for that path on the same
root between the preceding group and the source. Without a saved group
look through earlier listings. Keep both index bounds on fresh searches.
Within one preparation remember each entry's last searched interval
and latest direct session ID, including no match. Reuse only for a
contained interval that cannot hide a different match. Page and
validate the selected observations using the existing session, batch
and scope checks. Keep the same rules on deferred comparisons.
When evidence exists, compare locator, role and size one to one.
Direct facts cannot prove a sidecar identity or modification time.

A changed membership explains a historical lookup at completion after
the batch visits. It cannot preserve verification. Unchanged groups
use existing hold inheritance. This reader neither writes membership
nor grants verification or retires locations.

## Failure model

- **Actors and deployments** — Local SQLite writers, including upgraded
  catalogs and callers committing rejected requests.
- **Invariants and assets at stake** — Prior groups, verification age,
  location holds, references and session status.
- **Accepted failure classes** — A coherent rewrite of all relevant
  records can resemble genuine history. A ledger cannot establish that
  the owner discovered every file.
- **Covered elsewhere** — #1366 owns staging. #1376 and successors
  through #1423 govern primary evidence and hold feasibility.

## Threat model

Treat persisted history as untrusted. Validate IDs, lease references,
session ownership, group shapes and evidence under the caller's lock.
Keep SQL projections fixed and bind values. This change adds no message,
credential, media access, migration or permission.
