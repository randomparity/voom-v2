# Atomic abandonment of a stranded extraction group (#959)

Frozen authority: issue #959 `WORK:SCOPE` token `q959-40c1c587`. Governing decisions:
[ADR 0139](../../adr/0139-operator-abort-receiptless-commit.md) (receiptless abandonment) and
[ADR 0148](../../adr/0148-terminal-abandoned-extraction-operation.md) (terminal operation state).
No new ADR: this applies ADR 0139's per-intent rule to every member and calls ADR 0148's store
transition once.

## Problem

`abort_commit` refuses extraction-group members, and `recover_extraction_group` accepts only a
live, fully classifiable group. A prepared group whose source retired, whose root went inactive
or whose claim expired keeps its member commit slots, lease refusals and operation claim with no
exit. #958 added `abandon_operation_in_tx`; nothing calls it.

## Design

`ControlPlane::abandon_extraction_group(operation_id: u64, expected_generation: u32)
-> Result<ExtractionGroupAbandonment, VoomError>` runs one `begin_read_then_write` transaction
in `recovery.rs`. The group identity is the `audio_extract_operations` row id; the fence is that
id plus `dispatch_generation`. #960 exposes it to operators.

```rust
pub struct ExtractionGroupAbandonment {
    pub operation_id: u64,
    pub dispatch_generation: u32,
    /// One failed-record report per member, in output ordinal order.
    pub members: Vec<CommitArtifactReport>,
}
```

Steps, in this order. A step's error drops the transaction, so nothing before it persists.

1. **Fence.** Read the operation with the new store reader
   `SqliteAudioExtractOperationRepo::get_by_id_in_tx(tx, operation_id)`. Missing → `NotFound`.
   A different generation, or a state other than `prepared` / `recovery_required` → `Conflict`.
   The fence precedes member reads because an operation outside it owns no member set this call
   may act on.
2. **Membership contradictions (every member).** Zero outputs → database error (a prepared
   operation always binds its outputs). For each output in ordinal order: a NULL
   `commit_record_id` or a missing intent for it → database error; then
   `read_receiptless_scope_in_tx` (ADR 0139: record/intent identity, prepared staging address,
   proof, retired-epoch advance, observation time, unique consistent extraction binding); a
   member record whose source version differs from the operation's → database error; a retired
   pin → `guard_retired_staging_in_tx` (live replacement → database error); a receiptless intent
   in `pending`, `authorized` or `recovery_required` whose epoch is not its pre-journal value —
   0, 1 and 2 (authorize and group recovery marking each bump it once) → database error.
3. **Eligibility (every member, ordinal order).** The record must be `pending` or
   `recovery_required`, the intent `pending`, `authorized` or `recovery_required`, and both
   receipt columns NULL; otherwise `Conflict`. A live pin whose epoch differs from the
   intent's → `Conflict`.
4. **Mutation.** `abandon_operation_in_tx(tx, operation_id, expected_generation, now)`, then for
   each member `settle_receiptless_in_tx` with failure class and code `CommitFailure` and message
   `operator abandoned extraction group <id> at generation <g>; intent <i> aborted`. That helper
   aborts the intent (epoch CAS), fails the record, retires a pin still live at its pinned epoch,
   and leaves a synthesis producer alone when none is bound to the member's verification.
5. Commit and return the reports built by `finalize::report_from_record`.

Steps 2 and 3 run as two full passes, so every contradiction step 2 names, in any member, is
reported before any member's eligibility refusal (ADR 0139 ordering, criterion 4). The step 1
fence still comes first: a stale generation is a `Conflict` even over a corrupt member. No event is emitted, matching
`abort_commit`. Finalize and recovery code is untouched.

**Receipt reading.** "Applied or ambiguous" is read as *any* receipt, original or supplemental:
`applying` is the mutation gate (ADR 0074), so a receipt-bearing member may have touched target
bytes. This includes a resolved-not-applied supplemental; group recovery does not consume that
resolution either. Abandoning such groups is a follow-up candidate, not this change.

**Store reader.** `get_by_id_in_tx(tx, operation_id: u64)
-> Result<Option<AudioExtractOperationRecord>, VoomError>` wraps the existing private
`load_record_by_id`. An id above `i64::MAX` names no row and returns `Ok(None)`.

## Failure model

1. **Actors and deployments:**
   - an operator invoking the method (through #960) against a local catalog;
   - storage-owner nodes concurrently authorizing, journaling or completing member intents;
   - a concurrent `recover_commit` on a member handle.
2. **Invariants and assets at stake:**
   - group atomicity: every member and the operation change together or not at all;
   - a member that may have mutated target bytes (any receipt) is never failed by this path;
   - a stale generation never abandons a newer one;
   - the contradictions step 2 names are database errors, never a refusal or a success.
3. **Accepted failure classes:**
   - groups with a resolved-not-applied or mismatched receipt stay stranded (receipt reading above);
   - re-extracting an abandoned operation key is refused (ADR 0148 consequence);
   - a live, unexpired claim does not block abandonment; the epoch CAS fences the node instead
     (ADR 0148).
4. **Covered elsewhere:**
   - operator command, envelope and runbook: #960;
   - store transition, CHECKs and readers: #958 / ADR 0148;
   - serialization against node writers: `begin_read_then_write` (ADR 0083) plus the intent epoch
     CAS and the operation generation CAS.

## Success

1. A two-member group, `prepared` or receiptless `recovery_required`, with members `pending` and
   `authorized` (or both `recovery_required`), is abandoned: both intents `aborted`, both records
   `failed`, both live pins retired, the operation `abandoned` with no claim, and the report lists
   both members in ordinal order. A later node `applying` report on the authorized member is a
   `Conflict`.
2. A stale generation (lower or higher), a repeated call and an unknown id return `Conflict`,
   `Conflict` and `NotFound`; no row changes.
3. A group where one member carries an `applying`, `applied` or supplemental receipt, or whose
   live pin epoch drifted from its intent, returns `Conflict` and no member changes.
4. A group whose member 0 carries an `applying` receipt returns a database error, not `Conflict`,
   when member 1's retired pin did not advance, and when member 1 is a receiptless `authorized`
   intent at epoch 2.
5. An unbound output, an operation with no outputs, an operation whose source differs from its
   members', and a receiptless intent at a journal epoch return database errors with no change.
6. A failure while failing the second member's record rolls back the first member and the
   operation.
7. `get_by_id_in_tx` returns the same record as the key reader, and `None` for an unknown or
   out-of-range id.

## Validation

| Contract | Mode | Evidence |
|---|---|---|
| S1 | focused-test | `abandon_extraction_group_releases_every_member_and_the_claim` |
| S2 | focused-test | `abandon_extraction_group_refuses_stale_generation_repeat_and_unknown_group` |
| S3 | focused-test | `abandon_extraction_group_refuses_receipt_bearing_or_drifted_member` |
| S4 | focused-test | `abandon_extraction_group_reports_contradiction_before_receipt_refusal` |
| S5 | focused-test | `abandon_extraction_group_rejects_corrupt_membership` |
| S6 | focused-test | `abandon_extraction_group_rolls_back_when_a_later_member_fails` |
| S7 | focused-test | store `get_by_id_reads_the_operation_and_misses_unknown_ids` |
