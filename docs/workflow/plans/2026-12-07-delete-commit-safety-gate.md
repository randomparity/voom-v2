# Plan: delete the destructive commit gate (#996)

Goal: remove the unused destructive commit gate, its tables, `CommitId`,
`SubjectType::CommitIntent` and the twelve `commit.*` events. The lineage lease check stays.

Architecture: the lineage lease check moves to its own `voom-store` module. The four
dead-table lock reads go away; the artifact-intent locks already in place stay. The gate code,
tests and event and ID vocabulary are deleted. A guarded forward migration drops the two
tables. Spec: [design](../specs/2026-12-07-delete-commit-safety-gate-design.md). Decision:
[ADR 0152](../../adr/0152-delete-destructive-commit-gate.md).

Tech stack: Rust workspace (tokio, sqlx/SQLite), `just` guardrails.

Expected implementation size: 300–500 added/changed lines plus ~11,500 deleted lines (L) — the
file map below. Deletions dominate: the gate (~5,000 lines), its unit and integration tests
(~5,600 lines), events and IDs (~700 lines), and the dead-lock tests (~500 lines).

## Global Constraints

- Branch `feat/delete-commit-safety-gate-996`, base `main`. Worktree
  `/home/dave/src/voom-v2-worktrees/feat/delete-commit-safety-gate-996`.
- Never edit `migrations/0001_schema.sql`. The new migration is
  `migrations/0048_drop_commit_intents.sql`, physical version 11.
- Do not edit `crates/voom-store/src/repo/media/audio_extract_operations.rs` or anything under
  `crates/voom-store/src/repo/media/artifacts/`. Sibling issues own them.
- Keep the `ErrorCode`/`VoomError` variants `BlockedByPendingCommit`, `BlockedByClosureGrew`,
  `StaleIdentityEvidence` and `ClosureResolutionIncomplete`. They are public contract.
- Open transactions only through `voom_store::tx` helpers in production code. Test files may
  use `pool.begin()`.
- Unit tests live in sibling `*_test.rs` files linked by `#[cfg(test)] #[path = ...] mod tests;`.
- Iteration: `cargo test -p <crate> <filter>`. Per commit, the pre-commit hooks run
  `fmt-check`, `lint`, `test-hook` and the others. Before push: `just ci`.

## File map

| File | Now | After |
|---|---|---|
| `crates/voom-store/src/repo/media/lineage_commit_leases.rs` | (new) | owns `check_lineage_commit_leases_in_tx`, `LineageCommitLeaseCheck`, `LineageCommitClosure` (criterion 5) |
| `.../media/lineage_commit_leases_test.rs` | (new) | moved lineage tests |
| `.../media/commit_safety_gate.rs`, `commit_safety_gate_test.rs`, `commit_safety_gate/` | gate | deleted (criterion 1) |
| `.../media/mod.rs` | `pub mod commit_safety_gate;` | `pub mod lineage_commit_leases;` |
| `.../media/use_leases.rs`, `use_leases_test.rs` | dead lock + its tests | removed (criterion 6) |
| `.../media/identity.rs`, `identity_test.rs` | dead lock ×2, `CommitGateIdentityRepo`, tests | removed (criteria 1, 6) |
| `crates/voom-store/src/repo/scan/sessions.rs` | dead lock + `completion_commit_lock_conflict` | removed (criterion 6) |
| `crates/voom-store/src/test_support.rs` | `FailingAliasResolver` | removed |
| `crates/voom-store/tests/commit_safety_gate*.rs` (6) | gate integration tests | deleted |
| `crates/voom-control-plane/src/artifact/commit/prepare.rs` | imports from gate | imports from `lineage_commit_leases` |
| `crates/voom-control-plane/src/scan/sessions_test.rs` | seeds `commit_intents` | seeds `artifact_commit_intents` |
| `crates/voom-events/src/payload/commit.rs`, `commit_test.rs` | 12 payloads | deleted (criterion 3) |
| `crates/voom-events/src/payload/mod.rs`, `mod_test.rs`, `kind.rs`, `kind_test.rs` | 12 variants | removed |
| `crates/voom-events/src/subject.rs`, `subject_test.rs` | `CommitIntent` | removed (criterion 2) |
| `crates/voom-core/src/taxonomy/ids.rs`, `ids_test.rs`, `crates/voom-core/src/lib.rs` | `CommitId` | removed (criterion 2) |
| `migrations/0048_drop_commit_intents.sql`, `crates/voom-store/src/migrator.rs` | — | guarded drop (criterion 4) |
| `crates/voom-store/src/migrator_test.rs`, `schema_test.rs` | expect 10 | expect 11 + 0048 tests |
| `scripts/payload-contract-scope.txt`, `docs/payload-contract-inventory.md` | gate entries | removed (criterion 4) |

No compatibility path is retained (epic #995: no shims for pre-release dead code).

## Task 1 — Relocate the lineage lease check

Interfaces produced (used by Task 3 and by `voom-control-plane`):

```rust
// crates/voom-store/src/repo/media/lineage_commit_leases.rs
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineageCommitClosure {
    pub file_assets: BTreeSet<FileAssetId>,
    pub file_versions: BTreeSet<FileVersionId>,
    pub file_locations: BTreeSet<FileLocationId>,
    pub bundles: BTreeSet<BundleId>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageCommitLeaseCheck {
    pub closure: LineageCommitClosure,
    pub evaluated_lease_ids: Vec<UseLeaseId>,
    pub blocking: Option<(UseLeaseId, LeaseScope)>,
}
pub async fn check_lineage_commit_leases_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    identity_repo: &dyn FileLocationRepo,
    file_asset_id: FileAssetId,
    file_version_id: FileVersionId,
    now: OffsetDateTime,
) -> Result<LineageCommitLeaseCheck, VoomError>;
```

Verification:
- Contract: the lineage check's blocking/evaluated behavior is unchanged. Mode: focused-test.
  The moved `lineage_commit_leases_test.rs` cases are the test. Red observation: before the
  move, `cargo test -p voom-store lineage_commit_leases` runs 0 tests (filter matches nothing).
  Green: `cargo test -p voom-store lineage_commit_leases` passes every moved case.
- Contract: control-plane lineage gate still refuses a blocking lease. Mode: focused-test.
  Existing `cargo test -p voom-control-plane blocking_use_lease_blocks_prepare_before_pending_record`
  and `cargo test -p voom-control-plane --test commit_use_lease_gate` pass.

Steps:
1. `git mv crates/voom-store/src/repo/media/commit_safety_gate/lineage_commit.rs crates/voom-store/src/repo/media/lineage_commit_leases.rs`
   and the same for `lineage_commit_test.rs` → `lineage_commit_leases_test.rs`.
2. In `lineage_commit_leases.rs`: replace `use super::AffectedScopeClosure;` with the
   `LineageCommitClosure` struct above. Rename every `AffectedScopeClosure` to
   `LineageCommitClosure`, and delete the `resolution_warnings: Vec::new(),` line in
   `build_lineage_closure`. Rewrite the module doc so it no longer describes the deleted
   destructive gate. It keeps the links to ADR 0019 and adds ADR 0152. Change the file's
   closing `#[path = "lineage_commit_test.rs"]` to `#[path = "lineage_commit_leases_test.rs"]`.
3. In `repo/media/mod.rs` add `pub mod lineage_commit_leases;`. In `commit_safety_gate.rs`
   remove `mod lineage_commit;` and its `pub use` line.
4. In `crates/voom-control-plane/src/artifact/commit/prepare.rs:21` change the import to
   `use voom_store::repo::media::lineage_commit_leases::check_lineage_commit_leases_in_tx;`.
5. Run the green commands above, then `just lint`. Commit:
   `refactor(store): move lineage lease check out of the commit gate`.

## Task 2 — Remove the dead-table locks

Interfaces consumed: none new. `consult_artifact_intent_lock_in_tx` and
`consult_scan_reconciliation_artifact_intent_lock_in_tx` (both existing in
`repo/media/artifact_commit_intents.rs`) stay as they are.

Verification:
- Contract: scan completion refuses, retryably, while a pending artifact intent pins a
  location it would retire. Mode: focused-test. Test:
  `complete_commit_locks_are_retryable_and_leave_the_session_running` in
  `crates/voom-control-plane/src/scan/sessions_test.rs`, rewritten as below. Red: with the
  artifact lock call in `complete_in_tx` temporarily commented out, the test fails at
  `unwrap_err()` (completion succeeds). Restore the call afterwards. Green:
  `cargo test -p voom-control-plane complete_commit_locks_are_retryable`.
- Contract: use-lease and alias/hardlink paths no longer read `commit_intents`. Mode:
  focused-test. `rg -n 'consult_pending_commit_lock_in_tx|consult_scan_reconciliation_commit_lock_in_tx' crates`
  prints only lines inside `crates/voom-store/src/repo/media/commit_safety_gate*` (Task 3
  deletes those). The existing `cargo test -p voom-store artifact_commit_intents` lease tests
  pass.

Steps:
1. `use_leases.rs`: delete the import `use super::commit_safety_gate::consult_pending_commit_lock_in_tx;`
   and the whole `// Pending-commit lock ...` comment plus `if let Some((commit_id, offending_scope)) = consult_pending_commit_lock_in_tx(...) { ... }` block in `acquire_in_tx`.
2. `use_leases_test.rs`: delete from the `// --- M3 Phase 2 commit 5: pending-commit lock retrofit ---`
   banner through the last test of that section. Every item in it uses `commit_safety_gate`
   or `FailingAliasResolver`. Keep later sections, if any.
3. `identity.rs`: delete the import, the alias-attach guard block (its comment and the
   `if let Some(...) = consult_pending_commit_lock_in_tx(tx, &LeaseScope::Version(file_version_id))...`)
   in `record_discovered_file_in_tx`, and the same guard in `attach_local_hardlink_location_in_tx`.
   Remove `LeaseScope` from the imports if it is now unused.
4. `identity_test.rs`: delete the pending-commit-lock section that starts at the comment block
   before `use crate::repo::media::commit_safety_gate::{` (about line 2320) and runs through its
   last test.
5. `scan/sessions.rs`: delete the import of `consult_scan_reconciliation_commit_lock_in_tx`,
   the `if let Some((commit_id, location_id)) = consult_scan_reconciliation_commit_lock_in_tx(...)`
   block in `complete_in_tx`, and the now-unused `fn completion_commit_lock_conflict`. Keep
   `COMPLETION_COMMIT_LOCK_PREFIX`, `is_completion_commit_lock_conflict`, and the artifact-intent
   block. Drop the `CommitId` import if unused.
6. `crates/voom-control-plane/src/scan/sessions_test.rs`: replace `seed_completion_commit_lock`
   with the helper below, and change the test body. Keep the loop
   `for state in ["pending", "authorized", "recovery_required"]`. Replace
   `seed_completion_commit_lock(&fixture.cp, location, state)` with
   `seed_completion_artifact_intent(&fixture, location, state)`. Replace the cleanup with
   `DELETE FROM artifact_commit_intents WHERE id = ?` (no table references
   `artifact_commit_intents`, and it has no triggers, as of `6d235b29`). Keep every assertion.

```rust
/// Pin `location` as the staging location of a pending fenced artifact commit
/// intent (ADR 0074), the lock scan completion must respect.
async fn seed_completion_artifact_intent(fixture: &Fixture, location: u64, state: &str) -> i64 {
    let pool = fixture.cp.pool_for_test();
    let location = i64::try_from(location).unwrap();
    let root = i64::try_from(fixture.root_id.0).unwrap();
    let node = i64::try_from(fixture.node_id.0).unwrap();
    let version: i64 = sqlx::query_scalar("SELECT file_version_id FROM file_locations WHERE id = ?")
        .bind(location)
        .fetch_one(pool)
        .await
        .unwrap();
    let handle = sqlx::query(
        "INSERT INTO artifact_handles (privacy_class, durability_class, allowed_access_modes, \
         mutability, created_at) VALUES ('private', 'durable', '[]', 'immutable', ?)",
    )
    .bind(T0_TEXT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let worker = sqlx::query(
        "INSERT INTO workers (name, kind, status, registered_at, last_seen_at, epoch) \
         VALUES ('scan-lock-worker', 'local', 'active', ?, ?, 0)",
    )
    .bind(T0_TEXT)
    .bind(T0_TEXT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let artifact_location = sqlx::query(
        "INSERT INTO artifact_locations (artifact_handle_id, kind, value, observed_at) \
         VALUES (?, 'staging', 'commit-locked.mkv', ?)",
    )
    .bind(handle)
    .bind(T0_TEXT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let verification = sqlx::query(
        "INSERT INTO artifact_verifications (artifact_handle_id, artifact_location_id, path, \
         worker_id, status, expected_size_bytes, expected_checksum, observed_size_bytes, \
         observed_checksum, report, started_at, finished_at) \
         VALUES (?, ?, 'commit-locked.mkv', ?, 'succeeded', 1, 'scan-hash', 1, 'scan-hash', \
         '{}', ?, ?)",
    )
    .bind(handle)
    .bind(artifact_location)
    .bind(worker)
    .bind(T0_TEXT)
    .bind(T0_TEXT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let record = sqlx::query(
        "INSERT INTO artifact_commit_records (artifact_handle_id, source_file_version_id, \
         verification_id, target_path, state, report, started_at, placement_intent) \
         VALUES (?, ?, ?, 'committed/commit-locked.mkv', 'pending', '{}', ?, 'retained')",
    )
    .bind(handle)
    .bind(version)
    .bind(verification)
    .bind(T0_TEXT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let intent = sqlx::query(
        "INSERT INTO artifact_commit_intents (commit_record_id, artifact_handle_id, \
         source_file_version_id, verification_id, staging_location_id, staging_location_epoch, \
         source_storage_root_id, source_provider_relative_locator, target_storage_root_id, \
         target_root_epoch, target_provider_relative_locator, owner_node_id, expected_facts, \
         state, requested_at) \
         VALUES (?, ?, ?, ?, ?, 0, ?, 'commit-locked.mkv', ?, 0, 'committed/commit-locked.mkv', \
         ?, '{\"size_bytes\":1,\"content_hash\":\"scan-hash\"}', 'pending', ?)",
    )
    .bind(record)
    .bind(handle)
    .bind(version)
    .bind(verification)
    .bind(location)
    .bind(root)
    .bind(root)
    .bind(node)
    .bind(T0_TEXT)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    if state != "pending" {
        // Shape CHECK in migrations/0043: authorized and recovery_required carry a
        // 32-byte fence, authorized_at and the owner incarnation; recovery_required
        // also carries terminal_at.
        let terminal_at = (state == "recovery_required").then_some(T0_TEXT);
        sqlx::query(
            "UPDATE artifact_commit_intents SET state = ?, commit_fence = zeroblob(32), \
             authorized_at = ?, owner_incarnation_id = ?, terminal_at = ? WHERE id = ?",
        )
        .bind(state)
        .bind(T0_TEXT)
        .bind(fixture.incarnation_id.to_string())
        .bind(terminal_at)
        .bind(intent)
        .execute(pool)
        .await
        .unwrap();
    }
    intent
}
```

   `T0_TEXT` stands for `"1970-01-01T00:00:00Z"`, the literal the file's existing seed helpers
   bind. Use a local `const T0_TEXT: &str = "1970-01-01T00:00:00Z";` unless the file already
   defines an equivalent constant. If a schema CHECK or trigger rejects a literal, read the
   named constraint in `migrations/` and use the value it requires. The store fixture in
   `artifact_commit_intents_test.rs::fixture` inserts the same tables and is the reference.
   The retry deletes the intent row and must then succeed. A trigger blocking the delete means
   the test must abort the intent instead:
   `UPDATE artifact_commit_intents SET state = 'aborted', terminal_at = ? WHERE id = ?`.
7. Run the green commands, `just lint`. Commit:
   `refactor(store): drop reads of the dead commit_intents lock`.

## Task 3 — Delete the gate subsystem

Verification:
- Contract: no code references the gate. Mode: focused-test.
  `rg -n 'commit_safety_gate::|commit_safety_gate/|mod commit_safety_gate|CommitGateIdentityRepo|FailingAliasResolver|AliasResolver\b' crates`
  prints nothing. The control-plane functions `evaluate_commit_safety_gate` and
  `check_commit_safety_gate` are the live lineage gate and keep their names. `cargo build --workspace --all-targets --all-features` exits 0.

Steps:
1. `git rm -r crates/voom-store/src/repo/media/commit_safety_gate crates/voom-store/src/repo/media/commit_safety_gate.rs crates/voom-store/src/repo/media/commit_safety_gate_test.rs crates/voom-store/tests/commit_safety_gate*.rs`.
2. Remove `pub mod commit_safety_gate;` from `repo/media/mod.rs`.
3. In `test_support.rs` delete the `// -- FailingAliasResolver --` section through the end of
   `impl AliasResolver for FailingAliasResolver`, including its `use` lines when no other code
   in the file uses them (`BTreeSet`).
4. In `identity.rs` delete `pub trait CommitGateIdentityRepo` and its blanket impl. In
   `identity_test.rs` delete the test(s) asserting `CommitGateIdentityRepo` (lines ~20–40,
   `require_composite` and `let _: &dyn CommitGateIdentityRepo`).
5. In `identity.rs`, edit the trait doc of `attach_local_hardlink_location_in_tx` (about
   lines 535–541): delete the sentence beginning "Like the alias-attach path, this consults
   the pending-commit lock" through "(returns `Conflict` when an in-flight commit covers the
   version)". Keep "#249.".
6. In `artifact_commit_intents.rs` reword the two doc comments that cite
   `commit_safety_gate::codecs` and `consult_pending_commit_lock_in_tx`, and the
   `SCAN_RECONCILIATION_COMMIT_LOCK_SQL` mention, so they no longer name deleted items.
7. Under the title of `docs/specs/commit-safety-gate-wiring-270.md`, add one line:
   `> The destructive commit gate was deleted by [ADR 0152](../adr/0152-delete-destructive-commit-gate.md) (#996); the lineage check now lives in crates/voom-store/src/repo/media/lineage_commit_leases.rs.`
8. Build, `cargo test -p voom-store`, `just lint`. Commit:
   `refactor(store): delete the unused destructive commit gate`.

## Task 4 — Delete `CommitId`, `SubjectType::CommitIntent`, and the `commit.*` events

Verification:
- Contract: the twelve wire kinds and `commit_intent` subject no longer parse. Mode:
  focused-test. Add to `kind_test.rs`:

```rust
#[test]
fn removed_destructive_commit_gate_kinds_do_not_parse() {
    for wire in [
        "commit.intent_recorded", "commit.aborted_by_use_lease",
        "commit.aborted_by_stale_evidence", "commit.aborted_by_closure_incomplete",
        "commit.aborted_by_pending_commit", "commit.authorized",
        "commit.aborted_by_closure_grew", "commit.completed",
        "commit.aborted_post_mutation", "commit.aborted_pre_mutation",
        "commit.recovery_required", "commit.forced_override",
    ] {
        assert!(EventKind::from_str(wire).is_err(), "{wire} must be gone (ADR 0152)");
    }
}
```

  and to `subject_test.rs`:

```rust
#[test]
fn removed_commit_intent_subject_does_not_parse() {
    assert!(SubjectType::from_str("commit_intent").is_err());
}
```

  Red: both fail before the variants are removed. Green: `cargo test -p voom-events removed_`.
- Contract: `CommitId` is gone. Mode: focused-test. `rg -n '\bCommitId\b' crates` prints
  nothing, and `cargo build --workspace --all-targets --all-features` exits 0.
- Contract: payload-contract scope stays consistent. Mode: focused-test.
  `just check-payload-deny-unknown` exits 0.

Steps:
1. Add the two tests; run them and see them fail.
2. `voom-events`: remove the 12 variants from `EventKind` (enum, `as_str`, `from_str`, and any
   kind lists in `kind.rs`). Remove them from `Event` in `payload/mod.rs` with their
   kind/reassemble arms. Delete `mod commit; pub use commit::*;`, and run
   `git rm crates/voom-events/src/payload/commit.rs crates/voom-events/src/payload/commit_test.rs`.
   Delete the `commit_safety_gate_*` tests in `kind_test.rs`, the `CommitId` constructions in
   `payload/mod_test.rs`, `SubjectType::CommitIntent` with its `as_str`/`from_str` arms in
   `subject.rs`, and `commit_safety_gate_subject_round_trips` in `subject_test.rs`. Fix any
   count or exhaustive-list assertions the compiler or tests flag by removing the commit
   entries.
3. `voom-core`: delete `define_id!(CommitId);`, both `CommitId` re-exports in `lib.rs`, and its
   `ids_test.rs` cases.
4. Remove `crates/voom-events/src/payload/commit.rs` and both `commit_safety_gate` lines from
   `scripts/payload-contract-scope.txt`. In `docs/payload-contract-inventory.md` remove the
   three `commit_intents.*` table rows, the `- commit lifecycle;` bullet, the
   `- commit events use CommitId ...` bullet (two lines), and the `### Commit-gate payloads`
   subsection. Under "## Safe by construction", delete the
   `commit_intents.target_row_epochs` and `commit_intents.accepted_evidence_ids` bullets, and
   change the `OperationKind` and `BypassKind` values bullet to `OperationKind` values only.
5. Green commands, `just lint`, `just check-payload-deny-unknown`. Commit:
   `refactor(events): remove destructive commit gate events and CommitId`.

## Task 5 — Migration 0048 drops the tables

Verification:
- Contract: the upgrade drops both tables when empty. Contract: the upgrade refuses and changes
  nothing when a row exists. Mode: focused-test for both, in `migrator_test.rs`. Red: before
  the migration is registered, `migration_0048_drops_empty_destructive_commit_tables` fails
  (`migrations_applied` is 0). Green: `cargo test -p voom-store migration_0048`.
- Contract: schema version count. Mode: focused-test. `schema_test.rs` asserts
  `expected_migrations() == 11`. `migrator_test.rs` asserts applied `[1..=11]`. Green:
  `cargo test -p voom-store schema_test migrator_test`.

Steps:
1. Write the tests (append to `migrator_test.rs`; extend its module doc with one sentence on
   0048):

```rust
#[tokio::test]
async fn migration_0048_drops_empty_destructive_commit_tables() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url).await.unwrap();
    apply_through_version(&pool, 10).await;

    let upgrade = crate::init::init_on(&pool).await.unwrap();
    assert_eq!(upgrade.migrations_applied, 1);
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_schema WHERE name IN \
         ('commit_intents', 'commit_intent_scope_members')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn migration_0048_refuses_to_drop_a_populated_commit_intents_table() {
    let tmp = TempDatabase::new().unwrap();
    let url = crate::test_support::sqlite_url_for(tmp.path());
    let pool = crate::test_support::create_uninitialized_pool(&url).await.unwrap();
    apply_through_version(&pool, 10).await;
    sqlx::query(
        "INSERT INTO commit_intents (target, closure_initial, accepted_evidence_ids, state, \
         started_at) VALUES ('{}', '{}', '[]', 'pending', ?)",
    )
    .bind(T0)
    .execute(&pool)
    .await
    .unwrap();

    let err = crate::init::init_on(&pool).await.unwrap_err();
    assert!(err.to_string().contains("_0048_no_commit_intent_rows"), "{err}");
    let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(applied, 10);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM commit_intents")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}
```

2. Create `migrations/0048_drop_commit_intents.sql`:

```sql
-- Migration 0048 (physical version 11): drop the destructive commit gate's
-- tables (issue #996, ADR 0152). No production path ever wrote them; the
-- guard fails the whole migration if either holds a row, so only empty
-- tables are dropped. Scope members go first: they reference commit_intents.
--
-- Rollback: a pre-0048 binary rejects physical version 11 with
-- DB_SCHEMA_TOO_NEW. Restore the pre-upgrade database copy to roll back.

CREATE TEMP TABLE _0048_no_commit_intent_rows (
    no_rows INTEGER NOT NULL CHECK (no_rows = 1)
);
INSERT INTO _0048_no_commit_intent_rows (no_rows)
SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM commit_intents)
             AND NOT EXISTS (SELECT 1 FROM commit_intent_scope_members)
       THEN 1 END;
DROP TABLE _0048_no_commit_intent_rows;

DROP TABLE commit_intent_scope_members;
DROP TABLE commit_intents;
```

3. `migrator.rs`: add
   `const MIGRATION_0048_SQL: &str = include_str!("../../../migrations/0048_drop_commit_intents.sql");`
   with a doc comment in the existing style. Add
   `Migration::new(11, Cow::Borrowed("drop_commit_intents"), MigrationType::Simple, Cow::Borrowed(MIGRATION_0048_SQL), false)`
   after version 10.
4. Update `schema_test.rs` (`expected_migrations(), 11`) and `migrator_test.rs`
   (`vec![1, ..., 10, 11]`). Fix any other `schema_test.rs` assertion that names the dropped
   tables (`rg -n 'commit_intent' crates/voom-store/src/schema_test.rs`).
5. Green commands, `just lint`. Commit: `feat(store): drop commit_intents tables (migration 0048)`.

## Task 6 — Final sweep

Verification:
- Contract: nothing outside `migrations/` names a deleted item. Mode: focused-test.
  `rg -n '\bcommit_intents\b|commit_intent_scope_members|\bCommitId\b|commit_safety_gate::|commit_safety_gate/|mod commit_safety_gate|consult_pending_commit_lock|SubjectType::CommitIntent' crates scripts docs/payload-contract-inventory.md`
  prints only `crates/voom-store/src/migrator_test.rs` lines.
- Contract: the full suite passes. Mode: focused-test. `just ci` exits 0.

Steps: run both; fix any stale doc comment the grep finds (doc text only); commit any fix as
`docs: drop stale commit gate references`.
