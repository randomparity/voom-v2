# 0187 — Inventory before media verification

## Status

Proposed. Extends [ADR 0077](0077-owner-node-scan-execution.md) and
[ADR 0144](0144-batch-time-scan-publication.md). The selection rule below
amends ADR 0144 for locations withheld after a metadata observation.

## Context

On one SMB tree, discovering all 5,463 videos took 91 seconds. Ingesting a
single 3.46 GB movie took 148 seconds. Waiting for three full content reads
per movie makes the time to browse a library depend on its total bytes.
The [lazy hash experiment](../media-evidence-baseline/lazy/README.md) missed
interior edits. Sampling therefore cannot authorize a plan.

## Decision

Give durable scan sessions three scopes. Keep existing sessions and tickets
without an explicit scope on the full path. Store the scope at admission,
authenticate each submission and validate it against the session. Preserve
the existing one-active-session constraint, epoch and owner fences, ordered
batches, replay and transaction boundaries. Tickets still route every scan.

- **Inventory** streams primary metadata. Each accepted batch updates a
  separate address index keyed by root and relative locator. The index
  references the immutable observation. Both timestamps in the existing
  observation window record the same instant of receipt for these sightings.
  They convey no stability guarantee. Media evidence is forbidden.
- **Verify** selects a single inventory address under the admission lock.
  The owner repeats metadata discovery to resolve the complete, root-wide
  sidecar set and hashes and probes only that primary and its associated
  sidecars as applicable. Require fresh evidence for that address and actual
  publication. The address denotes the file present at verification time.
  A different file at the same name goes through normal replacement rules.
- **Full** retains explicit snapshot refresh and sole authority over verified
  absence and the root scan pointer. New full scans also maintain the index.

An inventory entry has a stable ID independent of file identity. A matching
listing retains an earlier verification timestamp without renewing it.
Changes to primary size, mtime, object identity or root epoch invalidate it.
Metadata can miss changes. Verification always checks the bytes. No plan can
be built from a metadata row. Never release a provisional plan on later proof.

On a changed or missing inventory sighting, withhold the
existing live location at that address from new policy inputs. A subsequent
verified publication clears the hold. For pre-upgrade locations with no
prior inventory, a conflicting size withholds the address. Equal size
leaves the existing evidence alone and creates no new proof. Other live aliases, new
deliveries with different location IDs and historical pins survive.
Inventory can mark unseen index entries missing only after a successful
walk. A partial inventory keeps positive observations. A file-scoped
verification never infers absence. Neither scope reconciles file locations.

## Operational consequences

Logical migration 0059 is physical version 21. Back up the database before
running `voom init`. Upgrade the CLI, API, node agents and workers together
to protocol 18. Older binaries reject the new schema. Rollback requires a
compatible reader or restoration of the pre-upgrade backup.

No automatic verification queue is enabled. A targeted request currently
pays one metadata walk per selected file. The owner resolves sidecars during
verification, so the inventory lists primaries only. File-level verification
requests compete with other scans for the root slot. The existing limit of
100,000 primary observations per session applies. See the
[working design](../workflow/specs/2026-12-26-inventory-first-scan-design.md)
for proposed scheduling and additional evidence gates.
