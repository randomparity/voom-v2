# Authorization drift slot release — implementation plan (#928)

Goal: a refused authorization settles its pending intent, commit record and unchanged
staging pin atomically, with ADR 0139 validation and publication owner evidence intact.

Architecture: `recovery.rs` gains three ADR 0139 helpers that `abort_commit` and the new
authorization settlement share. `intent.rs` replaces `abort_pending_on_drift` with a
fallible settlement run in the refusal's own transaction. `publication/mod.rs` validates
the persisted source before liveness and associates owner evidence through the prepared
staging address.

Tech stack: Rust 2024, tokio, sqlx/SQLite, `voom_store::tx` helpers.

Expected implementation size: 330–420 changed lines (M) — three production edits of
about 150 lines plus roughly 220 lines of regression tests, most of them the owner-backed
fixture in Task 3.

Spec: `docs/workflow/specs/2026-11-29-authorization-drift-slot-design.md`.

## Global Constraints

- Branch `feat/authorization-drift-slot-928`, base `main`.
- No schema, migration, ADR, durable payload or public error-code change.
- Open transactions only through `voom_store::tx` helpers; savepoints through
  `voom_store::tx::begin_savepoint`.
- Unit tests live in sibling `*_test.rs` files; never pair tokio paused time with a pool.
- SQLite-read values are untrusted: missing rows and contradictions are
  `VoomError::database`.
- Guardrails: `cargo test -p voom-control-plane <filter>`, `just fmt-check`, `just lint`,
  `just source-checks`, `cargo test -p voom-node-agent --test primary_audio_compatibility`,
  and one `just ci` before push.

## File map

| File | Change | Criterion |
|---|---|---|
| `crates/voom-control-plane/src/artifact/commit/recovery.rs` | add `prepared_staging_address`, `ReceiptlessScope`, `read_receiptless_scope_in_tx`, `settle_receiptless_in_tx`; `abort_commit` calls them | 1, 5, 7 |
| `crates/voom-control-plane/src/artifact/commit/mod.rs` | `pub(crate) use recovery::prepared_staging_address;` | 6, 7 |
| `crates/voom-control-plane/src/artifact/commit/intent.rs` | replace `abort_pending_on_drift` with `settle_refused_authorization` + `settle_pending_on_drift_in_tx`; both refusal paths call it | 1–5, 8 |
| `crates/voom-control-plane/src/artifact/commit/mod_test.rs` | drift settlement regressions; update three existing drift tests | 1–4, 10 |
| `crates/voom-control-plane/src/artifact/publication/mod.rs` | `validate_persisted_source_in_tx`; prepared association and root check; `planned_outputs` shared with `stage_in_tx` | 6, 7, 9 |
| `crates/voom-control-plane/src/artifact/publication/mod_test.rs` | owner-backed fixture and regressions | 6, 7, 9, 10 |

No caller migration beyond `abort_commit`; `abort_pending_on_drift` is removed (its only
callers are the two refusal paths).

## Task 1 — shared ADR 0139 helpers (recovery.rs, mod.rs)

Interfaces produced:

```rust
pub(crate) fn prepared_staging_address(record: &ArtifactCommitRecord)
    -> Result<(voom_core::StorageRootId, voom_core::ProviderRelativeLocator), VoomError>;
pub(super) struct ReceiptlessScope {
    pub(super) record: ArtifactCommitRecord,
    pub(super) location: voom_store::repo::media::identity::FileLocation,
    pub(super) prepared_address: (voom_core::StorageRootId, voom_core::ProviderRelativeLocator),
    pub(super) extraction_member: bool,
}
pub(super) async fn read_receiptless_scope_in_tx(cp: &ControlPlane,
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, intent: &ArtifactCommitIntent)
    -> Result<ReceiptlessScope, VoomError>;
pub(super) async fn settle_receiptless_in_tx(cp: &ControlPlane,
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, intent: &ArtifactCommitIntent,
    scope: &ReceiptlessScope, failure: ArtifactCommitFailure)
    -> Result<ArtifactCommitRecord, VoomError>;
pub(super) async fn guard_retired_staging_in_tx(...); // existing, made pub(super)
```

Verification:
- Contract: `abort_commit` behavior and failure ordering are unchanged. Mode:
  focused-test — the existing `abort_commit_*` tests in `commit/mod_test.rs`; no red step
  (behavior-preserving extraction); green: `cargo test -p voom-control-plane abort_commit`.

Steps:
1. Split `validate_abort_staging`: move its first block (parse
   `record.report["staging_rooted_address"]`) into `prepared_staging_address`, keeping the
   checks and renaming messages to `prepared staging root invalid`,
   `prepared staging locator missing`, `prepared staging locator`. `validate_abort_staging`
   starts with `let (root, locator) = prepared_staging_address(record)?;`.
2. Move `abort_commit` lines that read the record, the staging location, call
   `validate_abort_staging`, compare record identity and query
   `has_extraction_binding_for_abort_in_tx` into `read_receiptless_scope_in_tx` with the
   same messages and order. `abort_commit` calls it right after `require_intent_in_tx`
   and replaces `group` with `scope.extraction_member`.
3. Move the three writes into `settle_receiptless_in_tx`:
   `mark_aborted_in_tx(tx, intent.id, failure.finished_at)`, `mark_commit_failed_in_tx`,
   then retire `scope.location` with `expected_epoch = intent.staging_location_epoch`
   only when `scope.location.retired_at.is_none() && scope.location.epoch ==
   intent.staging_location_epoch`. `abort_commit` passes its existing abandonment failure;
   its earlier `Conflict` for a live pin at another epoch (recovery.rs:92-96) means the
   added epoch condition never changes its behavior.
4. Add the re-export to `commit/mod.rs`; run the green command; commit
   `refactor(commit): share receiptless abort validation and settlement`.

## Task 2 — authorization refusal settlement (intent.rs, mod_test.rs)

Interfaces consumed: Task 1 helpers; `crate::artifact::publication::
validate_verification_evidence_in_tx(cp, tx, verification_id, commit_id)` (exists).

Verification (all in `crates/voom-control-plane/src/artifact/commit/mod_test.rs`; green:
`cargo test -p voom-control-plane authorize_`):
- Contract: both refusal paths settle and release the slot. Mode: focused-test —
  `authorize_refusal_settles_and_releases_the_slot`: loop `["reassigned-root",
  "blocking-lease"]`; `prepare_for_abort`, induce the refusal (UPDATE `library_roots`
  owner to a second node / insert the blocking `asset_use_leases` row used by
  `authorize_rejects_out_of_band_blocking_lease_and_aborts_intent`), `node_authorize`
  errs with `Conflict` / `BlockedByUseLease`; assert intent `aborted`, record `failed`,
  pin retired; undo the cause and `prepare_for_abort` again succeeds. Red: record stays
  `pending` and the second prepare is refused.
- Contract: a moved or retired pin settles without being retired again. Mode:
  focused-test — update `authorize_rejects_staging_location_epoch_bump_and_aborts_intent`
  to assert record `failed` and pin not retired; add a directly retired variant
  (`UPDATE file_locations SET epoch = epoch + 1, retired_at = '1970-01-01T00:00:01Z'`)
  asserting intent `aborted`, record `failed`. Red: record `pending`.
- Contract: another node's refusal mutates nothing. Mode: focused-test — rename
  `authorize_rejects_wrong_node_and_aborts_intent` to
  `authorize_refusal_by_another_node_touches_nothing`; assert intent and record
  `pending`, pin live. Red: intent `aborted`.
- Contract: refused settlement and storage faults keep the original refusal and roll
  back. Mode: focused-test — `authorize_refusal_keeps_its_error_when_settlement_fails`:
  case A reassigned root plus the `fail_abort_retirement` trigger from
  `abort_commit_rolls_back_when_staging_retirement_fails` → `Conflict`, intent/record
  `pending`, pin live; case B reassigned root plus `UPDATE artifact_commit_intents SET
  intent_epoch = 1` (pending) → `Conflict`, nothing settled; case C an `owner_probe` key
  injected into the verification report (`json_set(report,'$.owner_probe',json('{}'))`)
  → `DbUnreachable`, nothing settled. Red: case A intent `aborted`.
- Contract: extraction members keep the intent-only abort. Mode: focused-test —
  `authorize_refusal_keeps_extraction_members_for_group_abandonment`, reusing the
  extraction rows of `abort_commit_preserves_extraction_members_with_missing_commit_binding`
  (bound commit): reassigned root → intent `aborted`, record `pending`, pin live.
- Contract: a replayed refusal returns the stored error and does not re-settle. Mode:
  focused-test — `replayed_authorize_refusal_returns_the_stored_error`: fixed
  `idempotency_key`/`request_hash`, reassigned root; restore the root owner; replay →
  identical error string; record still `failed` with one `failed` transition. Red: the
  replay succeeds or returns a different error.

Steps:
1. Write the tests above; run the green command; observe the stated red failures.
2. In `intent.rs` replace `abort_pending_on_drift` with:

```rust
/// Settle what a refused authorization leaves behind (#928). Storage faults are not
/// drift. A refused settlement rolls back to its savepoint; callers keep the refusal.
async fn settle_refused_authorization(cp: &ControlPlane, tx: &mut sqlx::Transaction<'_, Sqlite>,
    input: &RemoteCommitAuthorizeInput, now: time::OffsetDateTime, refusal: &VoomError) {
    use voom_core::ErrorCode::{DbDirtyMigration, DbPartialSchema, DbSchemaTooNew,
        DbUninitialized, DbUnreachable, Internal};
    if matches!(refusal.error_code(), DbUnreachable | DbUninitialized | DbPartialSchema
        | DbDirtyMigration | DbSchemaTooNew | Internal) { return; }
    let settled = async {
        let mut settlement = voom_store::tx::begin_savepoint(tx, "authorization drift settlement").await?;
        if let Err(error) = settle_pending_on_drift_in_tx(cp, &mut settlement, input, now, refusal).await {
            settlement.rollback().await.map_err(|e| VoomError::database_context("authorization drift settlement rollback", e))?;
            return Err(error);
        }
        commit_tx(settlement).await
    }.await;
    if let Err(error) = settled {
        tracing::warn!(intent_id = %input.intent_id, %error, %refusal,
            "authorization drift settlement refused; the intent stays pending");
    }
}
```

   `settle_pending_on_drift_in_tx` implements spec items 3–10 in that order:
   `require_intent_in_tx` (`NotFound` → `Ok(())`), state check, target root
   (`get_library_root_in_tx`, missing → database error), ownership guard,
   `read_receiptless_scope_in_tx`, receipt/epoch/record-state contradiction (database
   error), extraction member → `mark_aborted_in_tx` only, retired pin →
   `guard_retired_staging_in_tx`, `validate_verification_evidence_in_tx`, then
   `settle_receiptless_in_tx` with `FailureClass::CommitFailure`,
   `ErrorCode::CommitFailure`, message `authorization refused pending commit intent {id}:
   {refusal}`.
3. Replay-stored path: `settle_refused_authorization(self, &mut tx, &input, now,
   &err).await;` before `store_case_error`. Non-replayable path: open
   `begin_read_then_write(&self.pool, "intent: remote_authorize_commit_intent")`; on
   success settle and `commit_tx`; log (do not return) a begin or commit failure with
   `tracing::warn!`; return `Err(err)`.
4. Update the doc comment of `remote_authorize_commit_intent` ("Drift aborts…") to name
   settlement; run the green command, `just lint`; commit
   `fix(commit): settle pending commits refused at authorization`.

## Task 3 — publication evidence (publication/mod.rs, mod_test.rs)

Interfaces consumed: `crate::artifact::commit::prepared_staging_address` (Task 1).

Verification (in `crates/voom-control-plane/src/artifact/publication/mod_test.rs`; green:
`cargo test -p voom-control-plane publication::tests::owner_`):
- Contract: an owner-backed refusal settles through the prepared association. Mode:
  focused-test — `owner_backed_lost_lease_settles_through_prepared_association`: stage a
  remux publication with `stage_in_tx` (fixture below), release lease 1, authorize as the
  owner → `Conflict`; intent `aborted`, record `failed`, pin retired. Red: record
  `pending`.
- Contract: persisted source corruption precedes liveness. Mode: focused-test —
  `owner_backed_missing_source_precedes_scope_refusals`: release lease 1 and rewrite the
  verification report's `remote_completion.source_location_id` to an absent id (case A)
  or `remote_completion.source_file_version_id` to a second inserted `file_versions` row
  (case B) → `DbUnreachable` whose message names the source location; nothing settled.
  Red: `Conflict` and the record `failed`.
- Contract: prepared root and unchanged-pin address are checked. Mode: focused-test —
  `owner_backed_prepared_address_is_checked`: case A rewrite the record report's
  `staging_rooted_address.provider_relative_locator` (pin unchanged) → `DbUnreachable`;
  case B add root 9000002 owned by the node, move the pin there with
  `update_file_location_address_in_tx` (same locator, epoch + 1) and rewrite the report
  root to 9000002 → `DbUnreachable`; nothing settled. Red: case B `Conflict` with the
  record `failed`.
- Contract: committed reuse keeps its diagnostics. Mode: focused-test — existing
  `cargo test -p voom-node-agent --test primary_audio_compatibility`
  (`compatibility_retry_reuses_committed_result` exercises `reuse.rs`); no red step.

Fixture `owner_fixture()`: extend `waiter_fixture` — `set_test_storage_root_self_defaults`;
ticket 1 payload from `WorkflowTicketPayload::new_for_test(.., OperationKind::Remux,
rendered)` with `rendered.media_dispatch` a `MediaRemuxDispatch { schema: 1, source:
root 9000001 / "workflow-fixture.mkv", expected: source facts, output_container: "mkv",
output: root 9000001 / "remux-stage/t1.mkv", selection: empty }`; worker 1 eligible for
`probe_file`; a `RemoteCompleteInput` whose result is a `RemuxResult` (input facts =
source version facts, output facts = staged facts) plus `agent_observed` with one output
carrying an `OwnerProbeEvidence` (worker 1, pre = post = output facts, snapshot one
`video`/`hevc` stream with `container.format_name`). Ground every field against the named
structs while writing it.

Steps:
1. Write the fixture and tests; observe the red failures.
2. Add `fn planned_outputs(dispatch: &MediaDispatch) -> Option<Vec<MediaPlannedOutput>>`
   (the match now inline in `stage_in_tx`); `stage_in_tx` maps `None` to
   `malformed("unsupported mutation dispatch")`.
3. Add `validate_persisted_source_in_tx(cp, tx, &context)` (location and version exist,
   `location.file_version_id == context.source_file_version_id`, database errors
   `owner media source location missing` / `owner media source version missing` /
   `owner media source location belongs to another version`) and call it in
   `read_owner_verification_in_tx` right after `context.validate()?`.
4. In `validate_stored_completion_in_tx`: read the commit record (`owner verification
   commit missing`), `prepared_staging_address(&record)?`; when the pin's epoch equals
   `staging_location_epoch + u64::from(retired)` require its rooted address to equal the
   prepared one (`owner verification staging pin differs from its prepared address`);
   match observed outputs by the prepared locator with their index; after decoding the
   dispatch require `planned_outputs(&dispatch)` to be `Some` (database error
   `persisted owner dispatch is not a mutation`) and
   `outputs.get(index).map(|o| o.storage_root_id) == Some(prepared_root)` (database error
   `owner verification prepared root differs from its dispatched output`).
5. Run the green command and the node-agent suite; `just fmt-check`, `just lint`,
   `just source-checks`; commit `fix(publication): validate owner evidence through the
   prepared staging association`.

Rollback: each task is one commit; `git revert` of Task 3 or Task 2 leaves Task 1's
behavior-preserving refactor valid.

## Deferrals

None.
