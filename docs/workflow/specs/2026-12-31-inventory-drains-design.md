# Checked inventory reporting (#1338)

## Global Constraints

Rust 1.95.0, Tokio, SQLite and existing dependencies. Keep SQL in
voom-store and orchestration in the control plane. Preserve typed IDs,
the CLI envelope and the owner, ticket and full-scan contracts. Use
isolated generated fixtures. Support Linux and macOS.

## Phase boundary

[ADR 0193](../../adr/0193-inventory-drains.md) covers the evidence
and reporting phase. Keep existing explicit verification and traversal
behavior. #1463 owns opt-in capture, paging, pause, budgets, priority,
upgrades, drain and oversize reporting and acceptance. No new scheduling
or admission today. Apply only migration 0068 through init.

## Checked entries

Persist a nullable publisher session beside verified_at. Assign both on
publication, retain both only through unchanged re-inventory and clear
both together on omission, loss of proof or changed group. Backfill the
latest direct source at or before the indexed sighting only where a
timestamp already exists. Upgrade cannot manufacture a timestamp.

Read one snapshot for each listing page, coverage or selection. Require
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

## Operator contract

`inventory coverage --root R` aggregates the live listing in one snapshot.
Count entries, verified entries, current groups lacking proof, missing,
stale and other ungrouped entries. Show oldest verification age and
waiting, active, retry, blocked and failed counts from latest requests.
States can overlap. Age is whole seconds from the control-plane clock,
clamped to zero for future timestamps. Unknown age is null.

`inventory list` keeps ascending ID pagination and existing item fields.
Apply a literal case-sensitive path substring and one state before limit.
Use pending, verified, missing, stale, ungrouped or an existing request
status. Return verification age, logical bytes and latest request with
attempts and retry diagnostics. Request status is independent of proof.
Hold state and path constant when continuing by ID. Pages are live.

Pending bytes count each current group once if unverified or waiting for
refresh or retry. Exclude active reads. Estimate one attempt as three
primary lengths for the hash and two fallback probe checks plus sidecar
lengths. Use checked wide totals, serialized as decimal strings above
u64. Actual measured hash, tool and network bytes remain null where
unobserved. Never infer SMB traffic.

## Success

Prove upgrade, legacy compatibility, batch and membership contradictions,
valid direct and inherited publication, interruption and exclusions,
filtered pagination, ages, wide costs and retry reporting. Cover lost
historical bindings, malformed sidecar shape, path and size through
listing, coverage and explicit selection before any request write. Exercise
operator envelopes and generated membership acceptance. No report
queues work. Document the controls available in this phase.

## Failure model

- Actors and deployments
  - Local operators, storage owners and concurrent control-plane clients.
- Invariants and assets at stake
  - Publisher and group integrity, truthful reporting, explicit reads
    and full-scan retirement authority.
- Accepted failure classes
  - A later page can observe newer state. Unknown historical facts
    cannot supply verification. Logical bytes can differ from traffic.
- Covered elsewhere
  - #1328 owns membership, #1337, #1458 and #1459 own request recovery,
    #1330 owns SMB experiments and #1463 owns budgets and scheduling.

## Threat model

- Add local coverage and filters. Widen inventory listing, persisted proof
  and the existing selection reader. No new network entry point.
- Treat operator arguments and catalog rows including owner observations
  as untrusted. Existing local catalog access and clock provide authority.
- Validate typed IDs, request states, page limits and checked counts.
  Bind query values, decode structural proof in the store, page large
  reads and keep raw proof out of diagnostics. Keep admission and owner
  checks at their existing boundaries. Emit one CLI envelope.
- Coherent catalog replacement and a compromised host clock are outside
  this local administration model. No file read is authorized by reports.
