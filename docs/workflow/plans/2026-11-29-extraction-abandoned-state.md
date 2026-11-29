# Terminal abandoned extraction state — implementation plan (#958)

Goal: add the terminal `abandoned` extraction-operation state, the fenced
`abandon_operation_in_tx` store transition, and the reader changes that keep `abandoned` terminal.

Architecture: logical migration 0046 (physical version 9) rebuilds `audio_extract_operations`
and preserves the child rows inside ADR 0068's migration transaction.
`SqliteAudioExtractOperationRepo` gains one compare-and-set method and changes two readers.
Spec: `docs/workflow/specs/2026-11-29-extraction-abandoned-state-design.md`. Decision: ADR 0148.

Tech stack: Rust, sqlx 0.8 (SQLite, STRICT tables), tokio tests.

Expected implementation size: 550–700 changed lines (M) — about 190 production lines
(the 111-line migration, about 75 repository lines, 13 migrator lines) plus about 460 test
lines across two test files. The two migration-count edits are small.

## Global Constraints

- Open transactions only through `voom_store::tx` helpers in production code. Tests may use
  `pool.begin()` (ADR 0086).
- Values read from SQLite are untrusted. Checked conversions and unknown vocabulary are
  database errors.
- Unit tests live in sibling `*_test.rs` files (ADR 0004). Never pair paused tokio time with a
  real pool.
- Numbers: migration file `0046`, physical version `9`, ADR `0148` (campaign-assigned).
- Guardrails: `cargo test -p voom-store --lib <filter>`, `just fmt-check`, `just lint`,
  `just source-checks`. Run `just ci` (or `just source-checks` then `just platform-checks`)
  on the final candidate.

## File map

| File | Change | Owner of |
|---|---|---|
| `migrations/0046_extraction_operation_abandonment.sql` | create | schema rebuild (criteria 1, 4) |
| `crates/voom-store/src/migrator.rs` | modify | registration at physical version 9 |
| `crates/voom-store/src/migrator_test.rs` | modify | upgrade-path proof and bumped counts |
| `crates/voom-store/src/init_test.rs`, `schema_test.rs` | modify | embedded count 8 → 9 |
| `crates/voom-store/src/repo/media/audio_extract_operations.rs` | modify | state, abandonment, readers (criteria 2, 3, 5) |
| `crates/voom-store/src/repo/media/audio_extract_operations_test.rs` | modify | repository proofs |

No caller migration is needed. The control-plane uses `==` and `matches!` on
`AudioExtractOperationState` and has no exhaustive match (checked with
`rg -n AudioExtractOperationState crates`). Nothing is removed.

## Task 1 — Migration 0046 and its registration

Interfaces: none consumed. Produces physical version 9, which Task 2's fixtures rely on through
`fresh_initialized_pool_at`.

Verification:
- Contract S1+S2 (row/DDL preservation, terminal CHECKs). Mode: `focused-test`. The test is
  `migrator::tests::migration_0046_preserves_extraction_ledger_and_admits_abandoned`.
  - It applies migrations through version 8 and seeds a claimed `prepared` operation 7 (two
    outputs, terminal attempt 90 and its path) and a `committed` operation 8 whose output 80
    carries lineage 60.
  - It copies each table of the family to `before_<table>` and captures each child's
    `sqlite_schema.sql`, then runs `init_on`.
  - It asserts `migrations_applied == 1`, a zero two-way `EXCEPT` difference for each table,
    unchanged child DDL, an empty `pragma_foreign_key_check`, and both indexes present.
  - The seed also holds a `recovery_required` operation 9 with recovery columns.
  - CHECKs: abandoned with `finished_at` and no claim is accepted; abandoned without
    `finished_at` is rejected; abandoned with a claim is rejected. `planned`, `staged` and
    `prepared` inserts with `finished_at` are rejected, and so is setting `finished_at` on
    operation 9.
  - Deleting operation 7 still cascades to its outputs, attempts and paths.
  - Red before the migration exists: `migrations_applied` is 0. Red with the paths reinsertion
    removed: "audio_extract_dispatch_attempt_paths rows changed". Red with the claim CHECK
    neutralized: "a-claimed must violate a CHECK".
  - Green: `cargo test -p voom-store --lib migration_0046` prints `1 passed`.
- Contract: the embedded migration count is 9. Mode: `focused-test`.
  - `init_test::init_in_memory_applies_every_embedded_migration` and
    `schema_test::expected_migrations_matches_embedded_count` assert 9.
  - `migrator_test` upgrade counts become 4→5 (0042), 2→3 (0044) and 1→2 (0045).
  - The applied-version vector gains `9`, and init_test's base-schema upgrade expects 8 applied.
  - Red: each assertion fails with the old count. Green:
    `cargo test -p voom-store --lib -- init_ schema_ migrat` reports 0 failed.

Steps:
1. Write the migration test, then run it and see it fail (`migrations_applied` 0).
2. Create the migration file with exactly this content:

```sql
-- Migration 0046 (physical version 9): terminal abandoned extraction
-- operations (issue #958, ADR 0148).
--
-- `audio_extract_operations.state` gains the terminal value `abandoned`.
-- SQLite cannot alter a CHECK in place, so the table is rebuilt. Outputs,
-- dispatch attempts, and attempt paths cascade from it, and lineage
-- restricts output deletion, so dropping the parent would delete the ledger
-- (or abort). PRAGMA foreign_keys cannot change inside ADR 0068's migration
-- transaction. The child rows are therefore snapshotted, the parent is
-- rebuilt, and the children are reinserted parent-first with their IDs.
-- Child DDL, indexes, and every existing row are unchanged.
--
-- Rollback: a pre-0046 binary rejects physical version 9 with
-- DB_SCHEMA_TOO_NEW. Restore the pre-upgrade database copy to roll back.

-- ---------------------------------------------------------------------------
-- 1. Snapshot every child row before the parent drop cascades.
-- ---------------------------------------------------------------------------
CREATE TEMP TABLE _0046_outputs AS SELECT * FROM audio_extract_operation_outputs;
CREATE TEMP TABLE _0046_attempts AS SELECT * FROM audio_extract_dispatch_attempts;
CREATE TEMP TABLE _0046_attempt_paths AS SELECT * FROM audio_extract_dispatch_attempt_paths;
CREATE TEMP TABLE _0046_lineage AS SELECT * FROM audio_extract_output_lineage;

-- Lineage restricts output deletion; empty it so the cascade can run.
DELETE FROM audio_extract_output_lineage;

-- ---------------------------------------------------------------------------
-- 2. Rebuild the operation table with the terminal abandoned state.
-- ---------------------------------------------------------------------------
CREATE TABLE audio_extract_operations_0046_next (
    id                          INTEGER PRIMARY KEY,
    operation_key               TEXT NOT NULL UNIQUE CHECK (length(operation_key) > 0),
    operation_id                TEXT CHECK (operation_id IS NULL OR length(operation_id) > 0),
    source_file_version_id      INTEGER NOT NULL
        REFERENCES file_versions(id) ON DELETE RESTRICT,
    source_bundle_id            INTEGER NOT NULL
        REFERENCES asset_bundles(id) ON DELETE RESTRICT,
    source_media_snapshot_id    INTEGER NOT NULL
        REFERENCES media_snapshots(id) ON DELETE RESTRICT,
    state                       TEXT NOT NULL
        CHECK (state IN ('planned','staged','prepared','recovery_required','committed',
                         'abandoned')),
    dispatch_generation         INTEGER NOT NULL DEFAULT 0
        CHECK (dispatch_generation >= 0),
    claim_lease_id              INTEGER REFERENCES leases(id) ON DELETE RESTRICT,
    claim_token                 TEXT,
    claim_expires_at            TEXT,
    recovery_failure_class      TEXT,
    recovery_error_code         TEXT,
    recovery_message            TEXT,
    worker_result               TEXT CHECK (worker_result IS NULL OR json_valid(worker_result)),
    created_at                  TEXT NOT NULL,
    finished_at                 TEXT,
    CHECK (
        (claim_lease_id IS NULL AND claim_token IS NULL AND claim_expires_at IS NULL)
        OR
        (claim_lease_id IS NOT NULL AND length(claim_token) > 0
         AND claim_expires_at IS NOT NULL)
    ),
    CHECK (
        (state IN ('committed','abandoned') AND finished_at IS NOT NULL)
        OR
        (state NOT IN ('committed','abandoned') AND finished_at IS NULL)
    ),
    CHECK (state != 'abandoned' OR claim_lease_id IS NULL),
    CHECK (
        (state = 'recovery_required'
         AND recovery_failure_class IS NOT NULL
         AND recovery_error_code IS NOT NULL
         AND recovery_message IS NOT NULL)
        OR
        (state != 'recovery_required'
         AND recovery_failure_class IS NULL
         AND recovery_error_code IS NULL
         AND recovery_message IS NULL)
    )
) STRICT;

INSERT INTO audio_extract_operations_0046_next (
    id, operation_key, operation_id, source_file_version_id, source_bundle_id,
    source_media_snapshot_id, state, dispatch_generation, claim_lease_id, claim_token,
    claim_expires_at, recovery_failure_class, recovery_error_code, recovery_message,
    worker_result, created_at, finished_at
)
SELECT
    id, operation_key, operation_id, source_file_version_id, source_bundle_id,
    source_media_snapshot_id, state, dispatch_generation, claim_lease_id, claim_token,
    claim_expires_at, recovery_failure_class, recovery_error_code, recovery_message,
    worker_result, created_at, finished_at
FROM audio_extract_operations;

DROP TABLE audio_extract_operations;
ALTER TABLE audio_extract_operations_0046_next RENAME TO audio_extract_operations;

CREATE INDEX audio_extract_operations_by_source
    ON audio_extract_operations (source_file_version_id, id);
CREATE INDEX audio_extract_operations_by_state
    ON audio_extract_operations (state, id);

-- ---------------------------------------------------------------------------
-- 3. Restore the children parent-first, then drop the snapshots.
-- ---------------------------------------------------------------------------
INSERT INTO audio_extract_operation_outputs SELECT * FROM _0046_outputs;
INSERT INTO audio_extract_dispatch_attempts SELECT * FROM _0046_attempts;
INSERT INTO audio_extract_dispatch_attempt_paths SELECT * FROM _0046_attempt_paths;
INSERT INTO audio_extract_output_lineage SELECT * FROM _0046_lineage;

DROP TABLE _0046_outputs;
DROP TABLE _0046_attempts;
DROP TABLE _0046_attempt_paths;
DROP TABLE _0046_lineage;
```

3. Register it in `migrator.rs`:

```diff
diff --git a/crates/voom-store/src/migrator.rs b/crates/voom-store/src/migrator.rs
index db67baaf..277bae9b 100644
--- a/crates/voom-store/src/migrator.rs
+++ b/crates/voom-store/src/migrator.rs
@@ -58,2 +58,8 @@ const MIGRATION_0045_SQL: &str =

+/// Migration 0046 (physical version 9): terminal abandoned extraction
+/// operations (issue #958, ADR 0148). Rebuilds `audio_extract_operations` to
+/// admit `abandoned`, preserving every child row; see the file header.
+const MIGRATION_0046_SQL: &str =
+    include_str!("../../../migrations/0046_extraction_operation_abandonment.sql");
+
 /// Embedded migration set, constructed without the `sqlx::migrate!` macro.
@@ -129,2 +135,9 @@ pub(crate) static MIGRATOR: LazyLock<Migrator> = LazyLock::new(|| Migrator {
         ),
+        Migration::new(
+            9,
+            Cow::Borrowed("extraction_operation_abandonment"),
+            MigrationType::Simple,
+            Cow::Borrowed(MIGRATION_0046_SQL),
+            false,
+        ),
     ]),
```

4. Bump the counts listed above. Run the green commands. Commit
   `feat(store): add terminal abandoned extraction state migration`.

Rollback: none needed before merge. After release, a pre-0046 binary refuses the database
(ADR 0148).

## Task 2 — Repository state, abandonment and terminal readers

Interfaces: consumes Task 1's schema. Produces, for #959:
`SqliteAudioExtractOperationRepo::abandon_operation_in_tx(tx: &mut Transaction<'_, Sqlite>, operation_id: u64, expected_generation: u32, now: OffsetDateTime) -> Result<(), VoomError>`
and `AudioExtractOperationState::Abandoned`.

Verification (test file `crates/voom-store/src/repo/media/audio_extract_operations_test.rs`).
A shared helper `force_claimed_state(fixture, state, generation, token) -> u64` plans the
operation, sets its generation, claims it, and forces `state` with legal terminal and recovery
columns. `abandon(fixture, id, generation)` runs the method in a committed test transaction.

- S3 transition. Mode: `focused-test`. `abandon_operation_releases_claim_at_exact_generation`
  covers `prepared` and `recovery_required` at generation 3.
  - The row becomes `("abandoned", NULL claim, "1970-01-01T00:00:20.000000000Z", NULL recovery)`.
  - `get_exact_by_key` reads back `Abandoned`.
  - Red: the method does not exist (compile error).
- S3 fence. Mode: `focused-test`. `abandon_operation_refuses_stale_generation_and_ineligible_states`.
  - Generations 2 and 4 and the ID `id+1` each return `Conflict`, and the row stays `prepared`.
  - `planned`, `staged` and `committed` each return `Conflict` with the row unchanged.
  - A second abandonment returns `Conflict`.
- S4 no re-claim. Mode: `focused-test`. `abandoned_operation_cannot_be_reclaimed`:
  `acquire_claim` fails with "claim is held or generation changed". Red: it succeeds while the
  filter is `state != 'committed'`.
- S5 commit association. Mode: `focused-test`.
  `commit_association_reports_abandoned_operation_as_conflict`.
  - With foreign keys off, the test binds output 0 to commit 42, then abandons the operation.
  - `operation_for_commit_in_tx` returns `Conflict` containing "is abandoned".
  - Forcing the row back to `prepared` without a claim yields `DB_UNREACHABLE`.
  - An abandoned row that still holds a claim, written through
    `test_support::with_check_constraints_disabled`, yields `DB_UNREACHABLE` with "still holds a
    claim".
- S6 corrupt state. Mode: `focused-test`. `unknown_persisted_state_is_a_database_error`: through
  `test_support::with_check_constraints_disabled` (the only sanctioned CHECK bypass, enforced by
  `just check-check-constraint-bypass`) it writes `abandoned_later`, and `get_exact_by_key`
  returns `DB_UNREACHABLE` with "not in vocab".
- Green: `cargo test -p voom-store --lib audio_extract_operations` reports 0 failed.

Steps: write the tests and watch them fail, apply the diff below, then run the green command,
`just fmt-check` and `just lint`. Commit
`feat(store): abandon a stranded extraction operation at its generation`.

```diff
diff --git a/crates/voom-store/src/repo/media/audio_extract_operations.rs b/crates/voom-store/src/repo/media/audio_extract_operations.rs
index eac66b68..20d72511 100644
--- a/crates/voom-store/src/repo/media/audio_extract_operations.rs
+++ b/crates/voom-store/src/repo/media/audio_extract_operations.rs
@@ -22,2 +22,4 @@ pub enum AudioExtractOperationState {
     Committed,
+    /// Terminal: an operator abandoned the operation and its claim was released (ADR 0148).
+    Abandoned,
 }
@@ -426,3 +428,4 @@ impl SqliteAudioExtractOperationRepo {
         let row = sqlx::query(
-            "SELECT operation.id, operation.claim_lease_id FROM audio_extract_operation_outputs AS output \
+            "SELECT operation.id, operation.state, operation.claim_lease_id \
+             FROM audio_extract_operation_outputs AS output \
              JOIN audio_extract_operations AS operation ON operation.id = output.operation_id \
@@ -431,3 +434,4 @@ impl SqliteAudioExtractOperationRepo {
         .bind(i64_from_u64(commit_id.0, "extraction commit association")?)
-        .fetch_optional(&mut **tx).await
+        .fetch_optional(&mut **tx)
+        .await
         .map_err(|error| VoomError::database_context("extraction commit association", error))?;
@@ -437,6 +441,27 @@ impl SqliteAudioExtractOperationRepo {
             .map_err(|error| map_row_err("audio_extract_operations", error))?;
-        let lease: i64 = row
+        let state: String = row
+            .try_get("state")
+            .map_err(|error| map_row_err("audio_extract_operations", error))?;
+        let state = AudioExtractOperationState::parse(&state)?;
+        let lease: Option<i64> = row
             .try_get("claim_lease_id")
             .map_err(|error| map_row_err("audio_extract_operations", error))?;
-        let lease = u64_from_i64(lease, "extraction claim lease")?;
+        let lease = match (lease, state) {
+            (None, AudioExtractOperationState::Abandoned) => {
+                return Err(VoomError::Conflict(format!(
+                    "extraction operation {id} for commit {commit_id} is abandoned"
+                )));
+            }
+            (None, _) => {
+                return Err(VoomError::database(format!(
+                    "extraction operation {id} for commit {commit_id} has no claim"
+                )));
+            }
+            (Some(_), AudioExtractOperationState::Abandoned) => {
+                return Err(VoomError::database(format!(
+                    "abandoned extraction operation {id} still holds a claim"
+                )));
+            }
+            (Some(lease), _) => u64_from_i64(lease, "extraction claim lease")?,
+        };
         if lease == 0 {
@@ -775,2 +800,47 @@ impl SqliteAudioExtractOperationRepo {

+    /// Abandon one stranded operation and release its claim (ADR 0148).
+    ///
+    /// Only a `prepared` or `recovery_required` row at exactly `expected_generation`
+    /// becomes `abandoned`. No live claim is required: claim expiry is one way a
+    /// group strands. The caller owns receipt and member validation and the
+    /// transaction; this neither commits nor rolls it back. Releasing the claim
+    /// ends claim-based resolution of the group, so the caller must abort every
+    /// member intent and fail every member commit record in the same transaction.
+    ///
+    /// # Errors
+    /// Returns `Conflict` when the row is missing, in another state, or at another
+    /// generation, and a database error when the update fails.
+    pub async fn abandon_operation_in_tx(
+        tx: &mut Transaction<'_, Sqlite>,
+        operation_id: u64,
+        expected_generation: u32,
+        now: OffsetDateTime,
+    ) -> Result<(), VoomError> {
+        let result = sqlx::query(
+            "UPDATE audio_extract_operations SET state = 'abandoned', finished_at = ?, \
+             claim_lease_id = NULL, claim_token = NULL, claim_expires_at = NULL, \
+             recovery_failure_class = NULL, recovery_error_code = NULL, recovery_message = NULL \
+             WHERE id = ? AND dispatch_generation = ? \
+             AND state IN ('prepared', 'recovery_required')",
+        )
+        .bind(iso8601(now)?)
+        .bind(i64_from_u64(
+            operation_id,
+            "abandoned extraction operation id",
+        )?)
+        .bind(i64::from(expected_generation))
+        .execute(&mut **tx)
+        .await
+        .map_err(|error| {
+            VoomError::database_context("abandon audio extraction operation", error)
+        })?;
+        if result.rows_affected() == 1 {
+            return Ok(());
+        }
+        Err(VoomError::Conflict(format!(
+            "audio extraction operation {operation_id} is not prepared or recovery_required \
+             at generation {expected_generation}"
+        )))
+    }
+
     pub async fn create_planned(
@@ -835,3 +905,4 @@ impl SqliteAudioExtractOperationRepo {
              SET claim_lease_id = ?, claim_token = ?, claim_expires_at = ? \
-             WHERE operation_key = ? AND dispatch_generation = ? AND state != 'committed' \
+             WHERE operation_key = ? AND dispatch_generation = ? \
+             AND state NOT IN ('committed', 'abandoned') \
              AND (claim_token IS NULL OR claim_expires_at <= ? \
@@ -2452,2 +2523,3 @@ impl AudioExtractOperationState {
             "committed" => Ok(Self::Committed),
+            "abandoned" => Ok(Self::Abandoned),
             other => Err(VoomError::database(format!(
```
