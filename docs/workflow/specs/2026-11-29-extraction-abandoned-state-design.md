# Terminal abandoned state for extraction operations (#958)

Frozen authority: issue #958 `WORK:SCOPE` token `q958-9c69c8c5`. Decision: [ADR 0148](../../adr/0148-terminal-abandoned-extraction-operation.md).

## Problem

`audio_extract_operations.state` allows `planned`, `staged`, `prepared`, `recovery_required`
and `committed` (migration 0001, `CHECK` at line 1218). Only `committed` is terminal. A prepared
extraction group that can never finish or recover has no terminal state to move to, so its
operation row keeps its claim and its members keep their commit slots. #959 needs a store
transition it can run once per group inside its atomic abandonment transaction.

## Scope

In scope:

- logical migration `0046_extraction_operation_abandonment.sql`, physical version 9;
- `AudioExtractOperationState::Abandoned`;
- `abandon_operation_in_tx`;
- the two repository readers that must treat `abandoned` as terminal.

Out of scope, with owners: the control-plane group transaction (#959), the operator command
(#960), single-intent abort (done in #684), authorization-drift slot release (done in #928),
synthesis producer reconciliation (done in #936), and automatic or timer abandonment (none).
Re-admitting an abandoned operation key is also out of scope. ADR 0148 lists it as a
consequence, and it is a follow-up candidate.

### Migration 0046

The table is rebuilt from the 0001 definition. Only these constraints change:

- `state` admits `'abandoned'`;
- the `finished_at` CHECK reads
  `(state IN ('committed','abandoned') AND finished_at IS NOT NULL) OR (state NOT IN ('committed','abandoned') AND finished_at IS NULL)`;
- a new `CHECK (state != 'abandoned' OR claim_lease_id IS NULL)` is added. The existing claim
  CHECK already ties the three claim columns together.

The recovery CHECK is unchanged. It already requires NULL recovery columns for every state
except `recovery_required`, which includes `abandoned`.

Mechanism (ADR 0148): snapshot the four child tables into TEMP tables, empty lineage, rebuild
the parent (copy, drop, rename), recreate its two indexes, and reinsert the children parent-first
with their IDs. The literal SQL is in the plan's Task 1.

### Repository

The literal diff is in the plan's Task 2.

- The stored value `"abandoned"` parses as `Abandoned`. Any unknown value is still a database error.
- `abandon_operation_in_tx(tx, operation_id, expected_generation, now) -> Result<(), VoomError>`
  is one compare-and-set. It moves a `prepared` or `recovery_required` row at exactly that ID and
  generation to `abandoned`, stamps `finished_at`, and sets the claim and recovery columns to NULL.
  Any other outcome is a `Conflict`.
- `acquire_claim_in_tx` excludes `abandoned` as well as `committed`.
- `operation_for_commit_in_tx` classifies the claim it reads:
  - NULL claim on `abandoned` → `Conflict` ("is abandoned");
  - NULL claim on any other state → database error, as it is today;
  - a claim on `abandoned` (a shape the CHECK forbids) → database error;
  - an unknown state → database error.

The remaining store readers already exclude abandoned rows, because each needs a non-NULL
matching claim or a specific non-terminal state. They are unchanged.

**Caller post-condition (#959).** Releasing the claim makes the store unable to resolve the group
through it. Some control-plane readers resolve an open intent, or a pending or
`recovery_required` commit record, through `operation_for_commit_in_tx`. Others resolve a lease
through `claimed_for_lease_in_tx`. Today those are:

- `intent.rs`: remote open-intent listing, grouped-proof completion, `complete_mutation_inner`
  and `converge_intent_in_tx`;
- `recovery.rs`: `recover_commit` and `recover_extraction_group`;
- `publication/mod.rs`: completion resolution and owner-metadata validation;
- `publication/audio.rs`: lease resolution.

Each of them would report a still-open member as a `Conflict` or a database error. So in the
same transaction, #959 must abort every member intent and fail every member commit record
alongside `abandon_operation_in_tx`. The method's doc comment states this.

## Failure model

1. **Actors and deployments:**
   - the `voom init` operator applying migrations to an existing catalog;
   - control-plane code calling the repository in a caller-owned transaction (#959).
2. **Invariants and assets at stake:**
   - extraction ledger rows (operations, outputs, attempts, paths, lineage) survive the
     migration byte-for-byte, with their IDs;
   - an abandoned operation never regains a claim or any other non-terminal state;
   - abandonment of a stale generation never succeeds;
   - corrupt persisted state is reported as a database error, not as a domain answer.
3. **Accepted failure classes:**
   - re-extraction of an abandoned key is refused (ADR 0148, consequence);
   - rollback to a pre-0046 binary needs the pre-upgrade database (`DB_SCHEMA_TOO_NEW` guard);
   - abandonment does not check receipts or member state. The caller owns that check and the
     post-condition above (#959).
4. **Covered elsewhere:**
   - atomicity across group members and receipt refusal: #959;
   - operator entry point: #960;
   - concurrent writers: ADR 0068 serializes migrations, and callers use `begin_read_then_write`
     (ADR 0083).

## Success

1. Migrating a catalog at physical version 8 that holds extraction rows in every table of the
   family leaves each of those five tables equal, under `EXCEPT` in both directions, to its
   pre-migration copy. The four child tables' `sqlite_schema.sql` text is unchanged, and
   `PRAGMA foreign_key_check` is empty.
2. After migration, an `abandoned` row requires `finished_at` and rejects a claim. `planned`,
   `staged`, `prepared` and `recovery_required` still reject `finished_at`.
3. `abandon_operation_in_tx`:
   - moves `prepared` and `recovery_required` rows at the exact generation to `abandoned`,
     with the claim and recovery columns NULL;
   - refuses a stale generation, the states `planned`, `staged`, `committed` and `abandoned`,
     and a missing ID, each with `Conflict` and the row unchanged.
4. `acquire_claim` refuses an abandoned operation.
5. `operation_for_commit_in_tx` returns `Conflict` for an abandoned operation. A missing claim
   on a live state, and a claim held by an abandoned row, are database errors.
6. A stored state outside the vocabulary is read back as a database error.

## Validation

| Contract | Mode | Evidence |
|---|---|---|
| S1 row and DDL preservation | focused-test | `migrator_test::migration_0046_preserves_extraction_ledger_and_admits_abandoned` |
| S2 schema constraints | focused-test | same test: CHECK failures on the illegal shapes |
| S3 fence and transition | focused-test | `abandon_operation_releases_claim_at_exact_generation`, `abandon_operation_refuses_stale_generation_and_ineligible_states` |
| S4 no re-claim | focused-test | `abandoned_operation_cannot_be_reclaimed` |
| S5 commit association | focused-test | `commit_association_reports_abandoned_operation_as_conflict` |
| S6 corrupt state | focused-test | `unknown_persisted_state_is_a_database_error` |
| Migration count 8 to 9 | focused-test | `init_test`, `schema_test` count assertions |
| ADR and index | task-test-not-applicable | prose. `just check-adr-index` gates only the index row's shape, not the prose |
