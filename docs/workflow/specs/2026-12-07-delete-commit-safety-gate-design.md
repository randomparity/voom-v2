# Delete the destructive commit gate (#996)

Frozen authority: issue #996 `WORK:SCOPE` token `q996-d58bcb40` (campaign
`dfa47afeb7-925bc3c5-72e6-472a-a38b-1db897034b07`). Decision record:
[ADR 0152](../../adr/0152-delete-destructive-commit-gate.md). Migration: logical 0048,
physical version 11.

## Problem

The three-phase destructive commit gate under `voom-store/src/repo/media/commit_safety_gate*`
has no production caller (see ADR 0152). It persists two tables, mints `CommitId`, and owns
twelve `commit.*` event kinds and `SubjectType::CommitIntent`. Its one live piece,
`check_lineage_commit_leases_in_tx`, sits inside it. Four production paths read the gate's
always-empty tables as a lock.

## Design

### Removed

- `crates/voom-store/src/repo/media/commit_safety_gate.rs`, `commit_safety_gate_test.rs`,
  the whole `commit_safety_gate/` directory, and `pub mod commit_safety_gate` in
  `repo/media/mod.rs`.
- `crates/voom-store/tests/commit_safety_gate*.rs` (six files).
- `FailingAliasResolver` in `crates/voom-store/src/test_support.rs`. Only gate tests use it.
- `CommitGateIdentityRepo` in `identity.rs`, and its two assertions in `identity_test.rs`.
- `CommitId` (`voom-core/src/taxonomy/ids.rs`, both re-exports in `voom-core/src/lib.rs`, and
  its `ids_test.rs` cases).
- `SubjectType::CommitIntent` and wire string `commit_intent`. A repository grep finds it
  only in `voom-events/src/subject.rs` and `subject_test.rs`, so it meets the "grep-clean"
  exclusion and is removed.
- The twelve `EventKind`/`Event` variants with wire kinds `commit.intent_recorded`,
  `commit.aborted_by_use_lease`, `commit.aborted_by_stale_evidence`,
  `commit.aborted_by_closure_incomplete`, `commit.aborted_by_pending_commit`,
  `commit.authorized`, `commit.aborted_by_closure_grew`, `commit.completed`,
  `commit.aborted_post_mutation`, `commit.aborted_pre_mutation`, `commit.recovery_required`,
  and `commit.forced_override`. Also removed: `voom-events/src/payload/commit.rs`, its test,
  and their test cases in `kind_test.rs` and `payload/mod_test.rs`.
- Dead-lock tests: the `consult_pending_commit_lock_in_tx` tests in `use_leases_test.rs` and
  `identity_test.rs`, which seed `commit_intents`.

### Relocated (criterion 5)

`commit_safety_gate/lineage_commit.rs` and its test move to
`repo/media/lineage_commit_leases.rs` / `lineage_commit_leases_test.rs`. The signature of
`check_lineage_commit_leases_in_tx` is unchanged. `LineageCommitLeaseCheck.closure` changes
type from `AffectedScopeClosure` to a new `LineageCommitClosure`, which keeps the same four
public `BTreeSet` fields (`file_assets`, `file_versions`, `file_locations`, `bundles`) and
drops `resolution_warnings`. The control-plane import at
`artifact/commit/prepare.rs:21` changes path. No other caller changes.

### Lock call sites (criterion 6)

| Path | Dead-table lock | After |
|---|---|---|
| `SqliteUseLeaseRepo::acquire_in_tx` | removed | existing `consult_artifact_intent_lock_in_tx` |
| `scan_sessions::complete_in_tx` | removed, with `completion_commit_lock_conflict` | existing `consult_scan_reconciliation_artifact_intent_lock_in_tx` |
| alias attach (`record_discovered_file_in_tx`) | removed | none (ADR 0152 §3) |
| `attach_local_hardlink_location_in_tx` | removed | none (ADR 0152 §3) |

Scan reconciliation does need a lock against live `artifact_commit_intents`, and it already
has one (`sessions.rs`, the `consult_scan_reconciliation_artifact_intent_lock_in_tx` call).
That answers issue Expected bullet 2. The conflict still carries
`COMPLETION_COMMIT_LOCK_PREFIX`, so `is_completion_commit_lock_conflict` keeps sending it down
the retryable rollback path.

### Migration 0048

`migrations/0048_drop_commit_intents.sql`, registered in `migrator.rs` as physical version 11
with description `drop_commit_intents`:

1. A guard in the 0038 temp-table CHECK style. It aborts the migration when
   `commit_intents` or `commit_intent_scope_members` has any row.
2. `DROP TABLE commit_intent_scope_members;` then `DROP TABLE commit_intents;`. The indexes
   go with their tables.

`migrations/0001_schema.sql` is not edited.

### Documentation

- The trait doc of `attach_local_hardlink_location_in_tx` (`identity.rs`) stops promising a
  pending-commit lock.
- `docs/specs/commit-safety-gate-wiring-270.md` gets a one-line note under its title. The note
  says the destructive gate was deleted (ADR 0152) and the lineage check now lives in
  `repo/media/lineage_commit_leases.rs`. The rest of that historical spec is unchanged.

### Payload contract

Remove `crates/voom-events/src/payload/commit.rs` and both `commit_safety_gate` paths from
`scripts/payload-contract-scope.txt`. In `docs/payload-contract-inventory.md`, remove the
three `commit_intents.*` rows, the "commit lifecycle" family bullet, the "commit events use
`CommitId`" bullet, the "Commit-gate payloads" subsection, and the two `commit_intents.*`
"Safe by construction" bullets. `BypassKind` also leaves that section's unit-enum bullet.

## Failure model

1. **Actors and deployments**
   - a local operator running `voom init` / upgrade against an existing pre-release database;
   - CI and developers running the test suite.
2. **Invariants and assets at stake**
   - Rows in the dropped tables are unrecoverable once dropped. The guard means only empty
     tables are dropped.
   - Lineage commits must keep refusing a blocking use lease on the source closure.
   - Scan completion must keep refusing, retryably, to retire a location pinned by a
     non-terminal artifact commit intent.
   - Use-lease acquisition must keep refusing a blocking lease on scope pinned by an artifact
     commit intent.
3. **Accepted failure classes**
   - A development database with gate rows cannot upgrade. It is disposable under the
     pre-release policy (ADR 0152 Consequences).
   - Alias and hardlink attach take no commit lock. This matches production today, where the
     lock read an empty table.
   - `commit.*` events on a development database are skipped by the reader's existing
     unknown-kind rule.
4. **Covered elsewhere**
   - none.

Not removed here, and owned by no tracker issue yet: `replace_file_location_in_tx` (its last
production caller is the gate) and the four commit-gate `ErrorCode`s (public contract). Both are
reported to the campaign as follow-up candidates.

## Validation

- `lineage_commit_leases_test.rs` (moved tests) passes unchanged except for imports and the
  closure type. The control-plane tests `blocking_use_lease_blocks_prepare_before_pending_record`
  and `crates/voom-control-plane/tests/commit_use_lease_gate.rs` pass.
- New migration test in `migrator_test.rs`: applying 0048 drops both tables. A database with
  a seeded `commit_intents` row fails the migration and keeps both tables and the version-10
  schema.
- `schema_test.rs` expects 11 migrations. `migrator_test.rs` expects the applied versions
  `1..=11`. Every other hard-coded migration count moves by one as a mechanical consequence
  of adding 0048, including `crates/voom-store/src/init_test.rs` (outside the frozen surface,
  tied to criterion 4).
- `crates/voom-control-plane/src/scan/sessions_test.rs`: the test
  `complete_commit_locks_are_retryable_and_leave_the_session_running` seeds an
  `artifact_commit_intents` row instead of a `commit_intents` row, once for each non-terminal
  state (`pending`, `authorized`, `recovery_required`). Its staging location is the locked
  location. It still asserts the `CONFLICT` code, a `Running` session, no retirement, no
  replay row, and success on retry once the intent row is deleted.
- `rg -n '\bcommit_intents\b|commit_intent_scope_members|\bCommitId\b|commit_safety_gate::|commit_safety_gate/|mod commit_safety_gate|consult_pending_commit_lock|SubjectType::CommitIntent' crates scripts docs/payload-contract-inventory.md`
  returns no hit outside the new migration test and the `MIGRATION_0048_SQL` doc comment in
  `crates/voom-store/src/migrator.rs`. The control-plane functions
  `evaluate_commit_safety_gate` and `check_commit_safety_gate` keep their names; they are the
  live lineage gate.
- `just ci` passes.
