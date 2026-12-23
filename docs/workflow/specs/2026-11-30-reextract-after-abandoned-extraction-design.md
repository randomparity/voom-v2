# Re-extract outputs after an abandoned extraction operation (#973)

Frozen authority: issue #973 `WORK:SCOPE` token `q973-6f51763c`. Decision:
[ADR 0150](../../adr/0150-reextract-after-abandoned-extraction.md), which builds on
[ADR 0148](../../adr/0148-terminal-abandoned-extraction-operation.md). The operator chose
"allow re-extraction" on 2026-11-30.

## Problem

After `voom artifact abandon-extraction-group`, the abandoned operation still holds its
operation key and its outputs' globally unique `target_path` values. A re-plan with the same
key replays the abandoned row, and admission refuses it with a misleading "reconcile exact
prior generation" `CONFLICT`. A re-plan with a different key fails on the `UNIQUE` constraint
as `DB_UNREACHABLE`.

## Scope

In scope:

- logical migration `0047_abandoned_extraction_target_release.sql`, physical version 10;
- `abandon_operation_in_tx` releases the operation's outputs;
- `create_planned_in_tx` walks abandonment epochs and refuses reserved targets with a typed
  error;
- one runbook sentence.

Out of scope, with owners: the synthesis reset model (none, done in #936) and discovery of
the operation id and generation (#972). The admission code in
`crates/voom-control-plane/src/artifact/publication/audio.rs` does not change, because
`create_planned_in_tx` never returns an `abandoned` row (see "Key walk" below).

### Migration 0047

The migration rebuilds `audio_extract_operation_outputs` from its migration 0001 definition,
with two changes:

- `target_path TEXT NOT NULL CHECK (length(target_path) > 0)`: the inline `UNIQUE` is gone;
- a new last column, `target_reserved INTEGER NOT NULL DEFAULT 1 CHECK (target_reserved IN (0,1))`.

Every other column, CHECK and table-level `UNIQUE` is kept byte for byte. The steps, inside
ADR 0068's migration transaction with foreign keys on:

1. Snapshot `audio_extract_output_lineage` into a TEMP table, then empty it. Lineage is the
   only table that references outputs, and its `RESTRICT` would abort the drop.
2. Create `audio_extract_operation_outputs_0047_next`. Copy every row with its id, and set
   `target_reserved = 0` exactly when the parent operation is `abandoned`.
3. Drop the old table, rename the new one, and create
   `audio_extract_operation_outputs_reserved_target` as `UNIQUE (target_path) WHERE
   target_reserved = 1`.
4. Create the two guard triggers:
   - `..._release_insert` (BEFORE INSERT) refuses `target_reserved = 0` unless the parent is
     `abandoned`;
   - `..._release_update` (BEFORE UPDATE OF `target_reserved`) refuses any change to a row
     whose old value is 0, and refuses a change to 0 unless the parent is `abandoned`.
   Both raise `ABORT` with the message `audio extraction output target released without an
   abandoned operation`.
5. Reinsert lineage with its ids, then drop the snapshot.

### Abandon releases targets

After its compare-and-set succeeds, `abandon_operation_in_tx` runs
`UPDATE audio_extract_operation_outputs SET target_reserved = 0 WHERE operation_id = ?` in the
same transaction. A database failure there is a database error, and the caller's transaction
rolls back the state change too.

### Key walk and target check in `create_planned_in_tx`

The signature does not change. `input.operation_key` is the base key.

1. Validate, as today.
2. For epoch `0, 1, 2, ...`, take key `base` at epoch 0 and `format!("{base}#abandoned-{epoch}")`
   otherwise:
   - no row → leave the loop and insert at this key;
   - an `abandoned` row → move to the next epoch without comparing descriptors. The row is
     history, and fields outside the key hash (bundle role, stream index, output id) may
     legitimately change in the re-plan;
   - any other row → `require_exact_replay` against the request, then return it as today.
   Epoch overflow past `u32::MAX` is `VoomError::Internal`, and it cannot be reached in
   practice.
3. Before the insert, for each requested `target_path`, read the reserved output that holds it
   (`target_reserved = 1`), joined to its operation's id and state. The state is parsed through
   `AudioExtractOperationState::parse`, so an unknown value is a database error. A hit is
   `VoomError::Conflict("audio extraction target <path> is held by extraction operation <id>
   (<state>); only an abandoned operation releases its targets")`.
4. Insert as today, under the walked key.

The record it returns is therefore never `abandoned`. Admission's non-planned arm, and its
"reconcile exact prior generation" text, only see live rows.

### Failure model

1. **Actors and deployments:**
   - the `voom init` operator upgrading an existing catalog;
   - remote acquire admitting extraction tickets inside `begin_read_then_write` (ADR 0083);
   - an operator running `abandon-extraction-group` (#960) against the local catalog.
2. **Invariants and assets at stake:**
   - extraction ledger rows survive the migration with their ids and values;
   - no two outputs of non-abandoned operations hold the same target path;
   - a released target never belongs to a live operation (the triggers);
   - retries of one re-plan reach the same operation (deterministic walk);
   - the refusals named in Success 5 and 6 are typed `CONFLICT`, never a database error.
3. **Accepted failure classes:**
   - two outputs inside one request with the same target path stay a database error. The
     planner deduplicates names (`crates/voom-plan/src/planner/audio/selection.rs`), so this is
     not a re-extraction path;
   - a released abandoned row can be overtaken. Its key walk is linear in the number of
     abandonments of one extraction, and each abandonment is an operator action;
   - rolling back to a pre-0047 binary needs the pre-upgrade database (`DB_SCHEMA_TOO_NEW`).
4. **Covered elsewhere:**
   - no target bytes were written by an abandoned group: #959 refuses receipt-bearing members;
   - commit-ledger target slots: `artifact_commit_records_one_owner_per_target` already excludes
     `failed` records;
   - concurrent admissions: `begin_read_then_write` serializes the check and the insert.

## Success

1. Upgrading a physical-version-9 catalog that has abandoned, prepared, recovery_required and
   committed operations keeps every column of every row in the five extraction tables, with
   the same ids. Outputs of the abandoned operation read `target_reserved = 0`, and all other
   outputs read 1. The DDL of the other four tables is unchanged, and
   `PRAGMA foreign_key_check` is empty.
2. After the upgrade, a released output's target path can be inserted again under a live
   operation, and a reserved one cannot. The guard triggers refuse a released row under a live
   operation, a release under a live operation, and a re-reservation.
3. `abandon_operation_in_tx` leaves every output of the operation released. A refused
   abandonment releases none.
4. After an abandonment, `create_planned_in_tx` with the same request plans a new operation at
   `<base>#abandoned-1` with the same targets, and replays it on retry. A second abandonment
   leads to `#abandoned-2`. A re-plan whose descriptor differs from the abandoned row only
   outside the key hash is still planned. A drifted descriptor under a live successor key is
   still a `Config` error.
5. A request with a different key over a target held by a live operation returns `CONFLICT`
   that names the path and holder, and inserts nothing. After the holder is abandoned, the
   same request is planned.
6. End to end: after `voom artifact abandon-extraction-group` succeeds through the built
   binary, planning the same extraction returns a planned operation. Before abandonment, a
   different key over the group's targets is `CONFLICT`.
7. The runbook no longer says that an abandoned key cannot be dispatched again.

## Validation

| Contract | Mode | Evidence |
|---|---|---|
| S1, S2 | focused-test | `migrator_test::migration_0047_releases_abandoned_targets_and_preserves_ledger` |
| migration count 9 → 10 | focused-test | `init_test`, `schema_test`, existing `migrator_test` count assertions |
| S3 | focused-test | store `abandon_operation_releases_claim_at_exact_generation` (extended), `abandon_operation_refuses_stale_generation_and_ineligible_states` (extended) |
| S4 | focused-test | store `replanning_an_abandoned_extraction_walks_to_a_fresh_key` |
| S5 | focused-test | store `reserved_target_is_a_typed_conflict_until_its_holder_is_abandoned` |
| S6 | focused-test | `artifact_envelope::artifact_abandoned_extraction_can_be_planned_again`: abandonment runs through the built binary and planning runs through `create_planned`, the store entry admission calls. No extraction-admission test fixture exists (`publication/audio_test.rs` covers only pure helpers), and admission is unchanged: it reads the key back from the returned record (`publication/audio.rs`, `admit_extraction_in_tx`). |
| S7, ADR | task-test-not-applicable | prose; no executable consumer reads the runbook or ADR body (`just check-adr-index` checks only the index row) |
