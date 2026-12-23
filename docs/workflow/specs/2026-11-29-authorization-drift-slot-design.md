# Authorization drift releases the pending commit slot (#928)

Issue: #928. Governing records: ADR 0074 (fenced commit intents), ADR 0139 (operator
abort of a named receiptless intent), ADR 0109 (owner-media publication). No new ADR:
this change applies ADR 0139's validated settlement to a second caller and changes no
public contract, schema or durable payload.

## Problem

`remote_authorize_commit_intent` (`crates/voom-control-plane/src/artifact/commit/intent.rs`)
treats every refused authorization as drift. Both refusal paths call
`abort_pending_on_drift`, which moves only the intent to `aborted`, discards lookup and
CAS errors with `let _ =`, and leaves the commit record `pending` and the staging pin
live. The pending record keeps the handle's commit slot, so later work for the same
artifact is refused. Corruption is also classified as drift: a refusal caused by a
missing or contradictory persisted row still aborts the intent.

Owner-media publication is a direct dependency. Its persisted-evidence check
(`validate_stored_completion_in_tx` in `artifact/publication/mod.rs`) associates the
owner's observed output with the commit through the staging pin's live address, and its
source check classifies a missing or mismatched source location together with liveness.

## Scope

### Settlement (intent.rs, recovery.rs)

1. A refusal whose error code is a storage fault (`DbUnreachable`, `DbUninitialized`,
   `DbPartialSchema`, `DbDirtyMigration`, `DbSchemaTooNew`, `Internal`) settles nothing.
   Every other refusal attempts settlement. Today `authorize_pending_mutation` refuses
   with `Conflict`, `NotFound`, `ConfigInvalid`, `BlockedByUseLease` and the other
   commit-gate codes; a refusal code added later settles by default, and the
   settlement's own validation (items 4–9) still decides whether anything changes.
2. Settlement runs inside the transaction that reports the refusal: the reservation
   transaction for replay-stored refusals (in a savepoint), or a new
   `begin_read_then_write` transaction for non-replayable refusals such as
   `BlockedByUseLease`. All reads and writes below happen in that transaction.
3. Settlement does nothing when the intent does not exist (genuine absence; the caller's
   `NotFound` stands) or is not `pending` (an authorized fence is never touched).
4. The target root row must exist (database error otherwise). Settlement does nothing
   when the requester is neither the intent's pinned `owner_node_id` nor the target
   root's current owner: another node's refusal cannot terminate someone else's commit.
5. Settlement reads the ADR 0139 scope through a helper shared with `abort_commit`:
   the commit record and staging pin must exist, `validate_abort_staging` must pass
   (prepared rooted address, version, absent proof, epoch advance, observation time),
   and the record must match the intent's handle, source version and verification.
6. A pending intent carrying any receipt, an epoch other than 0, or a record not
   `pending` is a database error.
7. An extraction-group member keeps today's intent-only abort; group abandonment is #927.
8. A retired pin must have no live replacement at its prepared address
   (`guard_retired_staging_in_tx`).
9. Owner evidence is revalidated with `validate_verification_evidence_in_tx`.
10. Then, through a helper shared with `abort_commit`: the intent is CAS-aborted, the
    record is failed (`CommitFailure`, message naming the intent and the refusal), and
    the pin is retired only when it is live at the intent's pinned epoch. A pin at any
    other epoch is not the intent's unchanged staging and is left alone.
11. A failed settlement rolls back its own writes (savepoint rollback or dropped
    transaction), is logged with `tracing::warn!`, and the caller still returns the
    original refusal. Replays return the stored refusal and never re-run settlement.

### Publication evidence (publication/mod.rs)

12. `read_owner_verification_in_tx` checks, before any liveness check, that the
    persisted source location and version exist and that the location belongs to that
    version; any failure is a database error. This gives a missing source precedence
    over every scope refusal in `guard_intent_scope_in_tx`.
13. `validate_stored_completion_in_tx` associates the observed output with the commit
    through the prepared staging address in the commit record's report (read with
    `prepared_staging_address`, extracted from `validate_abort_staging`), not the
    pin's live address. While the pin is unchanged (live at the pinned epoch) or
    directly retired (retired at pinned epoch + 1), its address must equal the prepared
    address. The prepared root must equal the storage root of the dispatched output at
    the associated index (a missing index or a non-mutation dispatch is a database
    error). `audio::resolve_in_tx` rewrites only output locators, never roots, so the
    persisted dispatch's roots are the staged roots. Existing diagnostics (`owner verification intent missing`,
    `staging pin missing`, `output association missing` / `ambiguous`) are kept, so
    committed reuse (`publication/reuse.rs`) reports the same errors.

### Failure model

1. Actors and deployments: authenticated storage-owner node agents calling the authorize
   route; the control plane process; an operator using `abort_commit`. Single SQLite
   database, one or more control-plane instances serialized by `BEGIN IMMEDIATE`.
2. Invariants and assets: a committed or authorized intent is never settled; a receipt
   is never discarded; a slot is released only with its record terminal and its unchanged
   staging pin retired, atomically; corruption is reported as a database error and
   never consumed as drift; publication evidence keeps its corruption checks.
3. Accepted failure classes:
   - A refused settlement (corruption, a live replacement, invalid owner evidence)
     leaves the slot occupied until the cause is repaired; the refusal is still returned.
     A later authorize retry re-runs settlement. `abort_commit` shares the same
     validation, so it refuses the same inputs and reports the database error.
   - A non-replayable refusal (`BlockedByUseLease`) settles in a second transaction; if
     the lease ends in between, the commit still fails terminally. Bounded: the intent
     was already aborted before this change, no bytes are touched, and a new prepare
     re-pins the verified staging.
   - A pin moved after prepare is left live. Not reachable in production: no writer
     updates a staging pin's address (`update_file_location_address_in_tx` is used only
     for terminal result locations in `workflow/coordinator/promotion.rs`).
   - ADR 0139's consequence holds: consistency checks cannot detect a coherently
     substituted association whose facts all agree.
   - Records committed without a prepared `staging_rooted_address` fail committed-reuse
     validation. Every prepare path writes it (`create_prepared_record`).
4. Covered elsewhere: extraction-group abandonment (#927); synthesis producer
   reconciliation (#936); explicit operator abort (#684, ADR 0139).

## Success

- After a refusal from the pinned or current owner, the intent is `aborted`, the record
  `failed`, the unchanged pin retired, all in one transaction; a new commit for the same
  handle and target then prepares (both refusal paths).
- A refusal from any other node, a storage-fault refusal, and a refused settlement leave
  intent, record and pin unchanged and return the original refusal.
- A replayed refusal returns the stored error and changes nothing.
- An owner-backed pending commit whose source lease is lost settles through the
  prepared association.
- A missing or version-mismatched persisted source location yields a database error
  even when another scope refusal also applies, and nothing is settled.
- A prepared root that differs from the dispatched output root, or an unchanged pin whose
  address differs from the prepared address, yields a database error.

## Validation

Implementation plan: [2026-11-29-authorization-drift-slot.md](https://github.com/randomparity/voom-v2/blob/ebdbe3dbe149016f3911bf8e078f54e4203aff52/docs/workflow/plans/2026-11-29-authorization-drift-slot.md). Each
Success bullet maps to a focused test named in the plan. Guardrails: `just fmt-check`,
`just lint`, `just source-checks`, the owner-path `primary_audio_compatibility` suite,
and one `just ci` before push.
