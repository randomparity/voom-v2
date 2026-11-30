# Re-extract after an abandoned extraction — implementation plan (#973)

Goal: after an extraction operation is abandoned, the same outputs can be planned again, and
every remaining refusal is a typed `CONFLICT`.

Architecture: migration 0047 makes target-path uniqueness a partial unique index over reserved
outputs and adds two guard triggers. `abandon_operation_in_tx` releases the abandoned
operation's outputs. `create_planned_in_tx` walks abandonment-epoch keys and checks target
reservations before it inserts. Admission is unchanged.
Spec: `docs/workflow/specs/2026-11-30-reextract-after-abandoned-extraction-design.md`.
Decision: `docs/adr/0150-reextract-after-abandoned-extraction.md`.

Tech stack: Rust, sqlx 0.8 (SQLite), tokio tests, insta (CLI).

Expected implementation size: 420–520 changed lines (L) — about 150 migration lines, 70 store
lines, 15 migrator lines, 170–250 test lines across three test files, and a few runbook and
count lines.

## Global Constraints

- Production transactions open only through `voom_store::tx` helpers (ADR 0086). Tests may use
  `pool.begin()`.
- Values read from SQLite are untrusted. Parse the stored state through
  `AudioExtractOperationState::parse`.
- Unit tests live in sibling `*_test.rs` files (ADR 0004). Do not pair paused tokio time with a
  real pool.
- Use only migration `0047` (physical version 10) and ADR `0150`. Do not edit
  `publication/audio.rs`, `commit/recovery.rs`, `repo/common.rs`, `repo/execution/leases.rs` or
  `repo/media/use_leases.rs`. Siblings own them.
- In the runbook, change only the abandoned-key sentence in the extraction-group section. Step 1
  of that section belongs to #972.
- Guardrails: `cargo test -p <crate> --lib <filter>`, `just fmt-check`, `just lint`,
  `just source-checks`. Run `just ci` on the final candidate.

## File map

| File | Change | Owns |
|---|---|---|
| `migrations/0047_abandoned_extraction_target_release.sql` | create | S1, S2 schema |
| `crates/voom-store/src/migrator.rs` | modify | registers physical version 10 |
| `crates/voom-store/src/migrator_test.rs` | modify | S1, S2 proof; 0046 test pinned to version 9; counts |
| `crates/voom-store/src/init_test.rs`, `schema_test.rs` | modify | migration counts |
| `crates/voom-store/src/repo/media/audio_extract_operations.rs` | modify | release on abandon (S3), key walk (S4), target check (S5) |
| `crates/voom-store/src/repo/media/audio_extract_operations_test.rs` | modify | S3–S5 proof |
| `crates/voom-cli/tests/artifact_envelope.rs` | modify | S6 end-to-end proof |
| `docs/runbooks/operator-node-agent.md` | modify | S7 |

No caller migrates and no path is removed. `create_planned_in_tx` keeps its signature, and its
only production caller, `plan_extraction_in_tx`, already reads the key back from the returned
record.

## Task 1 — migration 0047

**Interfaces.** Produces the column `audio_extract_operation_outputs.target_reserved`
(`INTEGER`, 1 reserved, 0 released), the index `audio_extract_operation_outputs_reserved_target`
and the triggers `audio_extract_operation_outputs_release_insert` and `_release_update`, with
the message `audio extraction output target released without an abandoned operation`. Task 2
depends on all of them.

**Verification.**

- Contract S1/S2: Mode: focused-test.
  `migrator_test::migration_0047_releases_abandoned_targets_and_preserves_ledger`. Red: before
  registration, `migrations_applied` is 0, not 1. Green:
  `cargo test -p voom-store --lib migration_0047`.
- Contract: the migration count is 10. Mode: focused-test. `init_test` and `schema_test` assert
  `expected_migrations() == 10`. Green: `cargo test -p voom-store --lib migrations`.

Steps:

1. Create `migrations/0047_abandoned_extraction_target_release.sql`. It holds the spec's five
   steps in order: `CREATE TEMP TABLE _0047_lineage AS SELECT * FROM
   audio_extract_output_lineage; DELETE FROM audio_extract_output_lineage;`, the new table and
   copy, `DROP TABLE audio_extract_operation_outputs; ALTER TABLE
   audio_extract_operation_outputs_0047_next RENAME TO audio_extract_operation_outputs;`, the
   partial unique index and the triggers, and finally `INSERT INTO audio_extract_output_lineage
   SELECT * FROM _0047_lineage; DROP TABLE _0047_lineage;`. The column list matches migration 0001 lines 1257–1330 exactly, except that the
   inline `UNIQUE` on `target_path` is dropped and `target_reserved` is appended. The copy is
   `INSERT INTO ..._0047_next (<25 columns>) SELECT <24 output columns>, CASE operation.state
   WHEN 'abandoned' THEN 0 ELSE 1 END FROM audio_extract_operation_outputs output JOIN
   audio_extract_operations operation ON operation.id = output.operation_id`. The triggers:

   ```sql
   CREATE TRIGGER audio_extract_operation_outputs_release_insert
   BEFORE INSERT ON audio_extract_operation_outputs
   WHEN NEW.target_reserved = 0
    AND NOT EXISTS (SELECT 1 FROM audio_extract_operations operation
                    WHERE operation.id = NEW.operation_id AND operation.state = 'abandoned')
   BEGIN
       SELECT RAISE(ABORT, 'audio extraction output target released without an abandoned operation');
   END;

   CREATE TRIGGER audio_extract_operation_outputs_release_update
   BEFORE UPDATE OF target_reserved ON audio_extract_operation_outputs
   WHEN NEW.target_reserved IS NOT OLD.target_reserved
    AND (OLD.target_reserved = 0
         OR NOT EXISTS (SELECT 1 FROM audio_extract_operations operation
                        WHERE operation.id = NEW.operation_id AND operation.state = 'abandoned'))
   BEGIN
       SELECT RAISE(ABORT, 'audio extraction output target released without an abandoned operation');
   END;
   ```

   The full file is committed with this plan's implementation and is reviewed as SQL.
2. Write the test below in `migrator_test.rs`. It reuses `EXTRACTION_LEDGER_SEED` at
   version 9, then adds an abandoned operation 10 with output 100 (`/t/c0.ogg`).

   ```rust
   const ABANDONED_SEED: &str = "
   INSERT INTO audio_extract_operations
       (id, operation_key, source_file_version_id, source_bundle_id, source_media_snapshot_id,
        state, dispatch_generation, created_at, finished_at)
   VALUES (10, 'extract:abandoned', 1, 1, 1, 'abandoned', 1, '1970-01-01T00:00:00Z',
           '1970-01-01T00:00:10Z');
   INSERT INTO audio_extract_operation_outputs
       (id, operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index,
        bundle_role, target_path)
   VALUES (100, 10, 0, 'stream-0', 0, 'external_audio', '/t/c0.ogg');
   ";

   #[tokio::test]
   async fn migration_0047_releases_abandoned_targets_and_preserves_ledger() {
       let tmp = TempDatabase::new().unwrap();
       let url = crate::test_support::sqlite_url_for(tmp.path());
       let pool = crate::test_support::create_uninitialized_pool(&url).await.unwrap();
       apply_through_version(&pool, 9).await;
       sqlx::raw_sql(EXTRACTION_LEDGER_SEED).execute(&pool).await.unwrap();
       sqlx::raw_sql(ABANDONED_SEED).execute(&pool).await.unwrap();
       let mut table_ddl = Vec::new();
       for table in EXTRACTION_FAMILY {
           sqlx::raw_sql(&format!("CREATE TABLE before_{table} AS SELECT * FROM {table}"))
               .execute(&pool).await.unwrap();
           table_ddl.push(table_sql(&pool, table).await);
       }

       let upgrade = crate::init::init_on(&pool).await.unwrap();
       assert_eq!(upgrade.migrations_applied, 1);

       // Every pre-existing column of every row survives with its ID.
       for (table, before_sql) in EXTRACTION_FAMILY.iter().zip(&table_ddl) {
           let columns: Vec<String> = sqlx::query_scalar(&format!(
               "SELECT name FROM pragma_table_info('before_{table}') ORDER BY cid"
           ))
           .fetch_all(&pool).await.unwrap();
           let columns = columns.join(", ");
           let differing: i64 = sqlx::query_scalar(&format!(
               "SELECT (SELECT COUNT(*) FROM (SELECT {columns} FROM {table} \
                        EXCEPT SELECT * FROM before_{table})) \
                     + (SELECT COUNT(*) FROM (SELECT * FROM before_{table} \
                        EXCEPT SELECT {columns} FROM {table}))"
           ))
           .fetch_one(&pool).await.unwrap();
           assert_eq!(differing, 0, "{table} rows changed across migration 0047");
           if *table != "audio_extract_operation_outputs" {
               assert_eq!(&table_sql(&pool, table).await, before_sql, "{table} DDL changed");
           }
       }
       let reserved: Vec<(i64, i64)> = sqlx::query_as(
           "SELECT id, target_reserved FROM audio_extract_operation_outputs ORDER BY id",
       )
       .fetch_all(&pool).await.unwrap();
       assert_eq!(reserved, vec![(70, 1), (71, 1), (80, 1), (100, 0)]);
       let violations: Vec<(String,)> =
           sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
               .fetch_all(&pool).await.unwrap();
       assert!(violations.is_empty(), "{violations:?}");

       // A released target can be reserved again by a live operation; a reserved one cannot.
       let output = "INSERT INTO audio_extract_operation_outputs
           (operation_id, ordinal, source_snapshot_stream_id, source_provider_stream_index,
            bundle_role, target_path, target_reserved) VALUES (9, ?, 'stream-0', 0,
            'external_audio', ?, ?)";
       sqlx::query(output).bind(0).bind("/t/c0.ogg").bind(1)
           .execute(&pool).await.unwrap();
       let duplicate = sqlx::query(output).bind(1).bind("/t/a0.ogg").bind(1)
           .execute(&pool).await.unwrap_err();
       assert!(duplicate.to_string().contains("UNIQUE constraint failed"), "{duplicate}");

       // Only an abandoned operation's outputs are released, and a release is final.
       let released = "audio extraction output target released without an abandoned operation";
       for (sql, bind) in [
           (output, Some((2, "/t/d0.ogg", 0))),
           ("UPDATE audio_extract_operation_outputs SET target_reserved = 0 WHERE id = 70", None),
           ("UPDATE audio_extract_operation_outputs SET target_reserved = 1 WHERE id = 100", None),
       ] {
           let query = match bind {
               Some((ordinal, path, flag)) => sqlx::query(sql).bind(ordinal).bind(path).bind(flag),
               None => sqlx::query(sql),
           };
           let error = query.execute(&pool).await.unwrap_err();
           assert!(error.to_string().contains(released), "{sql}: {error}");
       }
   }
   ```

3. Register the migration in `migrator.rs`. Add the constant after `MIGRATION_0046_SQL`:

   ```rust
   /// Migration 0047 (physical version 10): abandoned extraction operations
   /// release their output target paths (issue #973, ADR 0150). Rebuilds
   /// `audio_extract_operation_outputs` with a partial unique target index;
   /// see the file header.
   const MIGRATION_0047_SQL: &str =
       include_str!("../../../migrations/0047_abandoned_extraction_target_release.sql");
   ```

   Add the entry after version 9:

   ```rust
   Migration::new(
       10,
       Cow::Borrowed("abandoned_extraction_target_release"),
       MigrationType::Simple,
       Cow::Borrowed(MIGRATION_0047_SQL),
       false,
   ),
   ```

4. Update the counts. `init_test.rs:16` and `schema_test.rs:30` go from 9 to 10, and
   `init_test.rs:649` from 8 to 9, with "and 0047 (target release)" added to its comment. In
   `migrator_test.rs`, line 147 goes from 5 to 6, line 279 from 3 to 4, and line 346 from 2
   to 3. In `migration_0046_preserves_extraction_ledger_and_admits_abandoned`, replace
   `let upgrade = crate::init::init_on(&pool).await.unwrap(); assert_eq!(upgrade.migrations_applied, 1);`
   with `apply_through_version(&pool, 9).await;`. That test checks 0046's outputs DDL, which
   0047 then changes. Also extend the module doc comment: "Migration 0047 must release only
   abandoned targets (ADR 0150)."
5. Run `cargo test -p voom-store --lib migrat`. Expected: all pass.
6. Commit: `feat(store): release abandoned extraction targets in migration 0047`.

## Task 2 — store: release, key walk and target check

**Interfaces.** Consumes Task 1's column, index and triggers. Changes no public signature:
`abandon_operation_in_tx(tx, operation_id: u64, expected_generation: u32, now)` and
`create_planned_in_tx(tx, &NewAudioExtractOperation, &[NewAudioExtractOutput], now) ->
Result<AudioExtractOperationRecord, VoomError>`. Task 3 relies on the successor key format
`<base>#abandoned-<n>`.

**Verification.**

- S3: Mode: focused-test. The existing `abandon_operation_releases_claim_at_exact_generation`
  also asserts `SELECT COUNT(*) FROM audio_extract_operation_outputs WHERE target_reserved = 1`
  is 0. `abandon_operation_refuses_stale_generation_and_ineligible_states` asserts that the
  count stays 2 after each refusal. Red: the count is 2 after abandonment. Green:
  `cargo test -p voom-store --lib abandon_operation`.
- S4: Mode: focused-test. `replanning_an_abandoned_extraction_walks_to_a_fresh_key`. Red:
  `create_planned` returns the abandoned row. Green: `cargo test -p voom-store --lib replanning`.
- S5: Mode: focused-test.
  `reserved_target_is_a_typed_conflict_until_its_holder_is_abandoned`. Red: the error is
  `DatabaseContext` (UNIQUE), not `Conflict`. Green:
  `cargo test -p voom-store --lib reserved_target`.

Steps:

1. Add these helpers to the test file:

   ```rust
   async fn reserved_targets(fixture: &Fixture) -> i64 {
       sqlx::query_scalar(
           "SELECT COUNT(*) FROM audio_extract_operation_outputs WHERE target_reserved = 1",
       )
       .fetch_one(&fixture.pool)
       .await
       .unwrap()
   }

   /// Plan, claim at generation 0, mark prepared and abandon the operation at `key`.
   async fn abandon_planned(fixture: &Fixture, operation: NewAudioExtractOperation) -> String {
       let now = OffsetDateTime::UNIX_EPOCH;
       let record = fixture.repo.create_planned(operation, &outputs(), now).await.unwrap();
       let mut claim = fixture.claim(0, "live");
       claim.operation_key = record.operation.operation_key.clone();
       fixture.repo.acquire_claim(&claim, now).await.unwrap();
       sqlx::query("UPDATE audio_extract_operations SET state = 'prepared' WHERE id = ?")
           .bind(i64::try_from(record.operation.id).unwrap())
           .execute(&fixture.pool).await.unwrap();
       abandon(fixture, record.operation.id, 0).await.unwrap();
       record.operation.operation_key
   }
   ```

   Add `assert_eq!(reserved_targets(&fixture).await, 0);` after `abandon(...).unwrap()` in
   `abandon_operation_releases_claim_at_exact_generation`. In
   `abandon_operation_refuses_stale_generation_and_ineligible_states`, add
   `assert_eq!(reserved_targets(&stale).await, 2);` after the stale loop, and
   `assert_eq!(reserved_targets(&fixture).await, 2, "{state}");` after each ineligible
   refusal.

2. Add the S4 and S5 tests:

   ```rust
   #[tokio::test]
   async fn replanning_an_abandoned_extraction_walks_to_a_fresh_key() {
       let fixture = fixture().await;
       let now = OffsetDateTime::UNIX_EPOCH;
       assert_eq!(abandon_planned(&fixture, fixture.operation()).await, "extract:v1:key");

       // The same extraction is admitted again under the next epoch, and retries replay it.
       let replanned = fixture.repo.create_planned(fixture.operation(), &outputs(), now)
           .await.unwrap();
       assert_eq!(replanned.operation.operation_key, "extract:v1:key#abandoned-1");
       assert_eq!(replanned.operation.state, AudioExtractOperationState::Planned);
       let targets = |record: &AudioExtractOperationRecord| {
           record.outputs.iter().map(|o| o.target_path.clone()).collect::<Vec<_>>()
       };
       assert_eq!(targets(&replanned), ["/committed/audio-1.ogg", "/committed/audio-2.ogg"]);
       let replay = fixture.repo.create_planned(fixture.operation(), &outputs(), now)
           .await.unwrap();
       assert_eq!(replay, replanned);

       assert_eq!(
           abandon_planned(&fixture, fixture.operation()).await,
           "extract:v1:key#abandoned-1"
       );
       let third = fixture.repo.create_planned(fixture.operation(), &outputs(), now)
           .await.unwrap();
       assert_eq!(third.operation.operation_key, "extract:v1:key#abandoned-2");
       assert_eq!(reserved_targets(&fixture).await, 2);

       // A live successor is still exactly replayed: a drift under it is refused.
       let mut drifted = outputs();
       drifted[0].bundle_role = "external_audio".to_owned();
       let error = fixture.repo.create_planned(fixture.operation(), &drifted, now)
           .await.unwrap_err();
       assert!(matches!(error, VoomError::Config(_)), "{error:?}");

       // An abandoned row is history: a re-plan that changes only fields outside the key
       // hash walks past it.
       abandon_planned(&fixture, fixture.operation()).await;
       let changed = fixture.repo.create_planned(fixture.operation(), &drifted, now)
           .await.unwrap();
       assert_eq!(changed.operation.operation_key, "extract:v1:key#abandoned-3");
       assert_eq!(changed.outputs[0].bundle_role, "external_audio");
   }

   #[tokio::test]
   async fn reserved_target_is_a_typed_conflict_until_its_holder_is_abandoned() {
       let fixture = fixture().await;
       let now = OffsetDateTime::UNIX_EPOCH;
       let holder = fixture.repo.create_planned(fixture.operation(), &outputs(), now)
           .await.unwrap();
       let mut other = fixture.operation();
       other.operation_key = "extract:v1:other-snapshot".to_owned();

       let error = fixture.repo.create_planned(other.clone(), &outputs(), now)
           .await.unwrap_err();
       let VoomError::Conflict(message) = &error else { panic!("{error:?}") };
       assert!(message.contains("/committed/audio-1.ogg"), "{message}");
       assert!(
           message.contains(&format!("extraction operation {} (planned)", holder.operation.id)),
           "{message}"
       );
       let operations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audio_extract_operations")
           .fetch_one(&fixture.pool).await.unwrap();
       assert_eq!(operations, 1, "a refused plan inserts nothing");

       // Releasing the holder admits the other key over the same targets.
       sqlx::query("DELETE FROM audio_extract_operations WHERE id = ?")
           .bind(i64::try_from(holder.operation.id).unwrap())
           .execute(&fixture.pool).await.unwrap();
       abandon_planned(&fixture, fixture.operation()).await;
       let admitted = fixture.repo.create_planned(other, &outputs(), now).await.unwrap();
       assert_eq!(admitted.operation.operation_key, "extract:v1:other-snapshot");
   }
   ```

3. Run `cargo test -p voom-store --lib -- abandon_operation replanning reserved_target`.
   Expected: the three changed or new tests fail as the Verification section states.
4. Implement. In `abandon_operation_in_tx`, replace the success branch
   `if result.rows_affected() == 1 { return Ok(()); }` with:

   ```rust
   if result.rows_affected() == 1 {
       sqlx::query(
           "UPDATE audio_extract_operation_outputs SET target_reserved = 0 \
            WHERE operation_id = ?",
       )
       .bind(i64_from_u64(operation_id, "abandoned extraction operation id")?)
       .execute(&mut **tx)
       .await
       .map_err(|error| {
           VoomError::database_context("release abandoned extraction targets", error)
       })?;
       return Ok(());
   }
   ```

   Extend its doc comment: "It also releases the operation's output target paths (ADR 0150)."

   Replace the body of `create_planned_in_tx` after `validate_new_operation(input, outputs)?;`:

   ```rust
   let mut epoch: u32 = 0;
   loop {
       let operation_key = abandonment_epoch_key(&input.operation_key, epoch);
       let Some(existing) = load_record_by_key(tx, &operation_key).await? else {
           require_unreserved_targets(tx, outputs).await?;
           let planned = NewAudioExtractOperation {
               operation_key,
               ..input.clone()
           };
           return insert_planned(tx, &planned, outputs, now).await;
       };
       if existing.operation.state != AudioExtractOperationState::Abandoned {
           require_exact_replay(&existing, input, outputs)?;
           return Ok(existing);
       }
       epoch = epoch.checked_add(1).ok_or_else(|| {
           VoomError::Internal("audio extraction abandonment epoch overflow".to_owned())
       })?;
   }
   ```

   Change the doc comment to: "Create or exactly replay a planned extraction inside the
   caller's transaction. An `abandoned` operation does not occupy its key: the plan moves to
   the next abandonment epoch, `<key>#abandoned-<n>` (ADR 0150). The returned record is never
   abandoned. Returns `Conflict` when a requested target path is held by an operation that is
   not abandoned."

   Add these private functions next to `insert_planned`:

   ```rust
   /// The operation key of `base` at abandonment epoch `epoch` (ADR 0150).
   fn abandonment_epoch_key(base: &str, epoch: u32) -> String {
       if epoch == 0 {
           base.to_owned()
       } else {
           format!("{base}#abandoned-{epoch}")
       }
   }

   /// Refuse a plan whose target path a non-abandoned operation still reserves.
   async fn require_unreserved_targets(
       tx: &mut Transaction<'_, Sqlite>,
       outputs: &[NewAudioExtractOutput],
   ) -> Result<(), VoomError> {
       for output in outputs {
           let holder = sqlx::query(
               "SELECT operation.id, operation.state FROM audio_extract_operation_outputs output \
                JOIN audio_extract_operations operation ON operation.id = output.operation_id \
                WHERE output.target_path = ? AND output.target_reserved = 1",
           )
           .bind(&output.target_path)
           .fetch_optional(&mut **tx)
           .await
           .map_err(|error| {
               VoomError::database_context("audio extraction target reservation", error)
           })?;
           let Some(holder) = holder else {
               continue;
           };
           let id = u64_from_i64(
               holder.try_get("id").map_err(operation_row_err)?,
               "audio_extract_operations.id",
           )?;
           let state: String = holder.try_get("state").map_err(operation_row_err)?;
           AudioExtractOperationState::parse(&state)?;
           return Err(VoomError::Conflict(format!(
               "audio extraction target {} is held by extraction operation {id} ({state}); \
                only an abandoned operation releases its targets",
               output.target_path
           )));
       }
       Ok(())
   }
   ```

5. Run `cargo test -p voom-store --lib audio_extract`. Expected: all pass.
6. Commit: `feat(store): re-plan an abandoned extraction under a fresh key`.

## Task 3 — end-to-end proof and runbook

**Interfaces.** Consumes Task 2's behavior through `voom_store::repo::media::audio_extract_operations::{SqliteAudioExtractOperationRepo, NewAudioExtractOperation, NewAudioExtractOutput}`. It reuses the CLI suite's existing `seed_without_commit_driver`, `artifact_tempdir`, `prepare_group`, `bind_group` and `abandon_group`.

**Verification.**

- S6: Mode: focused-test. `artifact_envelope::artifact_abandoned_extraction_can_be_planned_again`.
  Red: without Task 2, the pre-abandon different key fails as a database error. Green:
  `cargo test -p voom-cli --test artifact_envelope abandoned_extraction_can_be_planned`.
- S7: Mode: task-test-not-applicable. This is runbook prose, and no executable consumer reads
  it.

Steps:

1. Add the test to `crates/voom-cli/tests/artifact_envelope.rs`, after
   `artifact_abandon_extraction_group_refusals_change_nothing`:

   ```rust
   /// The abandoned group's request: operation 900's identity and its two outputs.
   async fn group_request(
       seeded: &Seeded,
       key: &str,
   ) -> (NewAudioExtractOperation, Vec<NewAudioExtractOutput>) {
       let pool = voom_store::connect(&seeded.url).await.unwrap();
       let targets: Vec<String> = sqlx::query_scalar(
           "SELECT target_path FROM audio_extract_operation_outputs \
            WHERE operation_id = 900 ORDER BY ordinal",
       )
       .fetch_all(&pool).await.unwrap();
       let outputs = (0_u32..).zip(targets).map(|(ordinal, target_path)| NewAudioExtractOutput {
           output_id: None,
           source_snapshot_stream_id: format!("audio-{ordinal}"),
           source_provider_stream_index: ordinal,
           bundle_role: "external_audio".to_owned(),
           target_path,
       }).collect();
       let operation = NewAudioExtractOperation {
           operation_key: key.to_owned(),
           operation_id: None,
           source_file_version_id: seeded.source.file_version_id,
           source_bundle_id: voom_core::BundleId(900),
           source_media_snapshot_id: voom_core::MediaSnapshotId(900),
       };
       (operation, outputs)
   }

   #[tokio::test]
   async fn artifact_abandoned_extraction_can_be_planned_again() {
       let seeded = seed_without_commit_driver().await;
       let dir = artifact_tempdir(&seeded);
       let group = prepare_group(&seeded, dir.path()).await;
       bind_group(&seeded, &group).await;
       let pool = voom_store::connect(&seeded.url).await.unwrap();
       let repo = SqliteAudioExtractOperationRepo::new(pool.clone());
       let now = time::OffsetDateTime::UNIX_EPOCH;

       // While the group is live, another plan over its targets is a typed conflict.
       let (other, outputs) = group_request(&seeded, "re-plan-other-snapshot").await;
       let refused = repo.create_planned(other, &outputs, now).await.unwrap_err();
       assert_eq!(refused.code(), "CONFLICT", "{refused:?}");

       sqlx::query("UPDATE file_versions SET retired_at = '2026-11-27T00:00:00Z' WHERE id = ?")
           .bind(i64::try_from(seeded.source.file_version_id.0).unwrap())
           .execute(&pool).await.unwrap();
       let abandoned = abandon_group(&seeded, "900", "2", 0);
       assert_eq!(abandoned["status"], "ok");

       // The same extraction is planned again under a fresh key, with the same targets.
       let (same, outputs) = group_request(&seeded, "abandon-group").await;
       let replanned = repo.create_planned(same, &outputs, now).await.unwrap();
       assert_eq!(replanned.operation.operation_key, "abandon-group#abandoned-1");
       assert_eq!(replanned.operation.state, AudioExtractOperationState::Planned);
       let targets: Vec<_> = replanned.outputs.iter().map(|o| o.target_path.clone()).collect();
       let requested: Vec<_> = outputs.iter().map(|o| o.target_path.clone()).collect();
       assert_eq!(targets, requested);
   }
   ```

   Add the import:
   `use voom_store::repo::media::audio_extract_operations::{AudioExtractOperationState, NewAudioExtractOperation, NewAudioExtractOutput, SqliteAudioExtractOperationRepo};`.
   Both borrowed names are grounded: `VoomError::code()` returns `&'static str`
   (`crates/voom-core/src/error.rs`), and `time` is already a `voom-cli` dev-dependency.
2. Run the green command. Expected: pass.
3. In `docs/runbooks/operator-node-agent.md`, replace "The extraction's operation key cannot be
   dispatched again afterwards ([ADR 0148](...))." with: "The abandoned operation releases its
   output target paths, so a later re-plan of the same extraction is admitted as a new
   operation under a fresh key ([ADR 0150](../adr/0150-reextract-after-abandoned-extraction.md))."
4. Commit: `test(cli): plan an abandoned extraction again end to end` and
   `docs(runbook): an abandoned extraction can be planned again`.

## Rollback

Each task is one commit and can be reverted on its own, latest first. A database already
upgraded to physical version 10 rolls back only by restoring the pre-upgrade copy (ADR 0150).
