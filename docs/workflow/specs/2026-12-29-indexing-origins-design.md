# One indexing history for carried inventory holds

## Problem

A full observation that does not publish clears verification but can
carry an old hold. The current reader stops at that observation. It
can miss both a damaged hold and an earlier lookup that makes a move
possible. See #1423 and [ADR 0188](../../adr/0188-inventory-membership.md).

## Global Constraints

Use workspace Rust 1.95.0 and existing dependencies on Linux and macOS.
Keep typed IDs, checked SQLite decoding and the caller's transaction.
Use generated fixtures only. Keep grouped publication with #1391.

## Scope and success

- C1. For #1423 Expected, require one indexing boundary for the root.
  Start at #1402's independent bound. If an entry requires an earlier
  batch, apply it across pages. Reject a missing or redirected hold
  when the same batch forces indexing. Accept a legacy prefix before
  an indexed omission, including a valid empty hold or replacement.
- C2. For #1423 Evidence, accept a one-move history ending at B with
  A at walk 2 and B at walk 4. A at 5 instead cannot fit. Retry on
  movement failure even after the paths matched.
- C3. For #1423 Proposed approach, keep structural corruption terminal
  before checking requested counts. A committed rejection preserves
  references and session state. Retain generated work and SQLite
  scaling checks.

## Design

Extend the store completion validator. Its caller and the writers
stay unchanged. Follow predecessor observations through inventory and
unpublished full batches. Keep each surviving origin with its writer
position and conditions. Publication clears the hold. An unpublished
full observation need not have matching metadata to carry it.
A matching inventory inherits from active inventory or matching
verified proof. A changed or reappearing inventory performs a new
lookup. Only the first inventory lookup can waive a same-size hold.

Distinguish a latest missing entry from an intervening omission.
A successful inventory or attributed retirement can force absence.
A full walk may have skipped the path. Preserve inheritance in that
case as well as viable lookup alternatives. Use #1416's eligibility
and limit the first omission to its existing deadline. Interrupted
walks can witness starts and accepted batches but cannot omit.

At an optional predecessor, temporarily treat the newer source as
first and save the comparison under the predecessor's batch. A first
unpublished full starts empty. On a failed trial resume the newest
pending batch across pages, removing just those first-source options.
Keep alternatives from later gaps. Only an indexed explanation needs
the legacy batch's acceptance time and processing flag. Structural
read failures propagate. The set of choices changes only at a reached
predecessor, so one descending pass suffices.

For each trial require an origin per entry. Reuse #1422's matching
and trip costs, ordering batch lookups before omission in a scan.
One statement cannot supply the same ID to two paths. Resolve higher
IDs first. An earlier high allocation constrains lower immobile
occupants. Delay that allocation only as far as a feasible movement
assignment permits. Empty holds require a possible explanation but
consume no shared slot.

Extend the SQLite history interval incrementally. Reuse checked
starts and retirement totals. With B distinct deferred batches there
are at most B+1 in-memory trials. Each comparison is deferred at most
once. Within a trial retain #1422's per-ID search bound for the union
of eligible statements. Where needed, binary search the latest
feasible first lookup by removing prefixes. Count work on both a long
failed chain and an earlier success. Retain the existing SQLite VM
step limits and generated assignment tests.

## Failure model

- **Actors and deployments** — Control-plane callers completing
  inventories against local SQLite, including upgraded catalogs.
- **Invariants and assets at stake** — Eligibility, prior references,
  writer time, hold feasibility and corruption diagnostics.
- **Accepted failure classes** — Where publication, delivery or unread
  evidence is ambiguous, one feasible account suffices. No durable
  assignment exists to recover. Distinct trip groups retain #1422's
  subset search cost.
- **Covered elsewhere** — #1402 fixes independent verification bounds,
  #1416 and #1431 own survival and primary choices, #1422 owns the
  movement solver and #1391 owns group publication.

## Threat model

The existing SQLite boundary reads untrusted stored evidence supplied
by historical scans or changed by a local operator. More predecessor
observations cross it. No new caller or authority is introduced.
Check IDs, ordering, batch structure and observations before use.
Report corruption as a database error without writing or granting
access to media. A coherent rewrite indistinguishable from a feasible
history is outside this check. #1354 owns authenticated delivery.
