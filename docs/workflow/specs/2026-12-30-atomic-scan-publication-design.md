# Publish an inventory revision in the caller’s transaction

A successful inventory must account for primaries without sidecars.
A replayable rejection can outlive the transaction that rejected it.
See #1450 and [ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Use workspace Rust 1.95.0, SQLite and existing dependencies on Linux
and macOS. Use generated fixtures. Keep typed IDs, checked decoding,
owner byte access, durable tickets and control-plane authority.

## Scope and success

- C1. A running lease-bound inventory requires the count of nonempty
  staged groups, including zero. Each accepted primary without a stage
  gets a singleton. Reject unread inventory and mismatched counts.
  Unbound inventory takes no tally and creates no groups.
- C2. Check accepted coverage, lease, prior references, groups and
  evidence before count or incoming overlap conflicts. Damage is a
  database error. Reject duplicate ownership of a locator as primary
  or sidecar across incoming groups. Keep the existing ledger pages,
  predecessor cache, direct seeks and shared batch checks.
- C3. Keep success, group insertion, current references, holds and
  omission updates together inside a savepoint. A caller committing
  after a late error must see the state from before publication.
- C4. Preserve prior groups. Interrupted stages install no references.
  Keep verification and holds on unchanged membership. On a change
  clear verification and withhold the live location at the address,
  if present. Test reassignment on both paths, protected replacements,
  disappearance and return. Only full scans retire absent locations.
- C5. Retain the existing uncounted entry point. The protocol and
  control-plane replay savepoint stay unchanged. Amend ADR 0188.

## Design

Extend the store’s existing history pass. Include the bound current
source in both the previous-success and direct comparisons. Treat an
unstaged primary as empty only for this walk. Validate that singleton
under the same primary rules, including held directories. Decode stages
as nonempty. Record changed entry IDs separately from the earlier
changes used to explain holds. Incoming differences cannot excuse
damage to the pre-publication state. Compare validated stages against
the stored total to catch orphans. Check overlap once per revision.

The caller prepares and finishes in one transaction. A later transaction
must prepare afresh. Recheck the session, owner incarnation and exact
lease binding before applying a prepared inventory. Detect intervening
writes with SQLite’s connection change counter. Only on that exceptional
path, validate the new state before classifying a stale request. Reject
a different stage count even if the caller supplies its new value.
A counter is not a token for use across connections.

Pass a tally to complete_scoped_in_tx for a grouped walk. The old
complete_in_tx supplies none. Insert missing singleton rows, install
this walk’s references and changed holds, and clear former references
on this root, including on legacy completion. Apply omissions and mark
success last. A separate per-group publisher could expose incomplete
coverage. A second historical reader would duplicate the evidence rules.

## Failure model

- **Actors and deployments** — Local SQLite store callers on new or upgraded
  catalogs, including replay owners committing rejected requests.
- **Invariants and assets at stake** — Current groups and eligibility,
  immutable historical evidence, missing markers and scan success.
- **Accepted failure classes** — A coherent rewrite can resemble legitimate
  history. A tally cannot prove discovery. Prepared values cannot be
  transferred across transactions under the existing store contract.
- **Covered elsewhere** — #1391 and #1451 own historical integrity.
  #1366 owns stage delivery to the store. #1354 owns authenticated
  transport and replay. #1353 owns direct verification.

## Threat model

- **Added boundary** — The caller supplies an optional count. Match it
  against the bound walk and decoded nonempty stages.
- **Widened boundary** — SQLite membership now affects holds. Validate
  persisted rows, IDs, position, metadata and ownership before writing.
- **Actors and controls** — The trusted control plane owns authorization.
  Treat storage and incoming counts as untrusted. Bind query values.
  Omit member values from staged group decoding errors and direct
  proof comparison errors. Ordinary historical reads keep their
  existing diagnostics.
- **Outside this boundary** — Metadata grants no authority to read media.
  Worker credentials and discovery remain with #1354.
