# Publish inventory groups at completion

## Problem

An inventory batch makes a primary browsable before the owner has
finished matching sidecars. A page cannot establish that a primary is
a singleton. See #1391 and [ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Use workspace Rust 1.95.0 and existing dependencies on Linux and macOS.
Keep typed IDs, checked SQLite decoding and the caller's transaction.
Use generated fixtures only. Leave delivery to #1354.

## Scope and success

- C1. Only a running inventory bound to a lease can complete with a
  nonempty-group tally. Zero is explicit. Require a complete ledger,
  matching counts, no unread paths and a current entry for each sighting.
  Materialize empty lists for the remaining primaries.
- C2. Check the existing inventory history, staged rows and previous
  completed inventory before request counts or overlap conflicts.
  Validate coverage and references on that root, including omitted
  primaries. Check overlap across primaries and sidecars within each
  revision. Damaged storage, including prior overlap, is a database
  error. Reject overlapping incoming assignments as a conflict.
- C3. Save singleton rows, install references, update holds and missing
  markers and mark success in a savepoint. A caller can commit after
  rejection without publishing part of this completion.
- C4. Keep historical groups. An interrupted inventory retains positive
  sightings without changing membership. Only full scans retire locations.
  Test changed and unchanged eligibility, removal, return and reassignment.
- C5. Preserve the current protocol and update ADR 0188. No media reads.

## Design

Extend the store's completion path. Keep the control plane's existing
entry point and add a counted entry point for grouped inventory. Both
use the same validation before the optimistic update. The caller holds
the write transaction from preparation through completion. Recheck the
staged count before writing to detect pages appended after preparation. A legacy
inventory supplies no tally and clears membership on success. Neither
staging nor a direct scan establishes a new inventory revision. A
reference describes the last completed inventory, independently of
later primary evidence or missing state.

Compare ordered sidecars by locator, identity, size, role and timestamp
instant. A changed set invalidates both sides of a reassignment. Clear
verification and look up the live rooted address at completion. Other
aliases and later deliveries keep their eligibility. Reuse the batch
rules for primary changes and the omission rules for missing primaries.
Unchanged groups retain existing proof without renewing it. When no
saved group exists, a direct singleton can support an empty list.
A primary-only listing cannot vouch for the removal of verified sidecars.
Check newer direct evidence for incompatible membership even with a
saved group. Direct evidence supplies locator, role and size for the
comparison. Only grouped facts include identity and modification time.
An unchanged listing retains the hold. A changed group replaces it
with the current lookup result, possibly empty after a move. Neither
operation creates verification.

When following an earlier grouped listing through the hold history,
reconstruct the same membership comparison. Validate the source and
its preceding successful inventory using the same rules before
classifying a change. Check the lease reference against its own row,
even if an intervening legacy inventory cleared current references.
A historical lease need only exist. No group can belong to a legacy
walk or an absent sighting. A grouped walk may stage a nonempty
association for an observed primary. Only a running walk being
completed may propose a singleton from an unstaged primary. Interrupted
pages cannot supply a revision. A successful grouped walk requires a
group for every observed primary, including explicit empty lists.
Check overlap once for each completed revision used on either side
before accepting its comparison. Use a bounded index range for
direct proof after a saved group.

A change forces a lookup
in the completion statement, after the batches. An unchanged set keeps
the batch's existing alternatives. An interrupted session cannot
supply this lookup. Retain the existing movement and corruption checks.

## Failure model

- **Actors and deployments** — Control-plane writers on local SQLite,
  including upgraded catalogs and callers committing a replay rejection.
- **Invariants and assets at stake** — Current and historical references,
  evidence age, eligible addresses, transaction boundaries and session state.
- **Accepted failure classes** — An internally coherent rewrite of prior
  facts cannot be distinguished from genuine history using this ledger.
  A tally attests to coverage but cannot prove the owner discovered a file.
- **Covered elsewhere** — #1366 stages pages. #1376 and its successors
  through #1423 govern hold validation. #1354 owns authenticated capture
  and replay. #1353 owns verification and publication fences.

## Threat model

The new store call accepts a tally from the control plane, which owns
authorization. Check mode, session and staged count before publishing.
The existing SQLite boundary now supplies group rows and references
from earlier scans. Treat those as untrusted even after staging.
Use bound parameters, checked IDs, typed member decoding and the scan
ledger. Reject damage with a database error and invalid requests with
a conflict. No new endpoint, credentials or byte access. Authentication
of owner messages belongs to #1354.
