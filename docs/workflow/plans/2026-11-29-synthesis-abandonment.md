# Synthesis producer abandonment — implementation plan (#936)

Goal: confirmed abandonment of a receiptless synthesis commit resets its staged producer to
`planned` at the next dispatch generation, and the superseded lease's readers report a
conflict. Spec: `docs/workflow/specs/2026-11-29-synthesis-abandonment-design.md`.

Architecture: one store transition in `SqliteAudioSynthesisOperationRepo`, called from the
shared ADR 0139 settlement helper `settle_receiptless_in_tx`; one store query consulted by
completion resolution; one ordering change in the publication waiter.

Tech stack: Rust 2024, sqlx/SQLite, tokio tests.

Expected implementation size: 300–380 changed lines (M) — counted from this plan's listings:
two store functions (~75), three control-plane edits (~25), one store test (~15), four
commit tests plus fixture helpers (~110), one publication test with its synthesis fixture
(~130). Above the 250-line M denominator because the publication fixture has no existing
synthesis admission helper to reuse.

## Global Constraints

- No migration, schema change, new dependency, ADR, or public CLI/error-code change.
- Transactions only through `voom_store::tx` helpers; `*_in_tx` functions take the caller's
  transaction. Values read from SQLite are untrusted: contradictions are
  `VoomError::database`, never a domain absence.
- Unit tests live in sibling `<source>_test.rs` files. Never pair tokio paused time with a
  real pool.
- Guardrails: `cargo test -p <crate> <name>`, `just fmt-check`, `just lint`,
  `just source-checks`; one `just ci` on the final candidate.

## File map

| File | Change |
|---|---|
| `crates/voom-store/src/repo/media/audio_synthesis_operations.rs` | add `reset_abandoned_in_tx`, `lease_attempt_superseded_in_tx` |
| `crates/voom-store/src/repo/media/audio_synthesis_operations_test.rs` | unbound-verification test |
| `crates/voom-control-plane/src/artifact/commit/recovery.rs` | call the reset from `settle_receiptless_in_tx` |
| `crates/voom-control-plane/src/artifact/commit/mod_test.rs` | producer fixture + four tests |
| `crates/voom-control-plane/src/artifact/publication/mod.rs` | waiter: stopped-state check before binding guard |
| `crates/voom-control-plane/src/artifact/publication/audio.rs` | `resolve_in_tx`: superseded-lease conflict |
| `crates/voom-control-plane/src/artifact/publication/mod_test.rs` | admitted-synthesis abandonment test |

`intent.rs` is not changed: the drift path already calls `settle_receiptless_in_tx`.

## Task 1 — Store transition and superseded-lease query

Verification:
- Contract: unbound verification → `Ok(())`, no write. Mode: focused-test.
  Test `reset_abandoned_ignores_an_unbound_verification` in
  `audio_synthesis_operations_test.rs`; red: does not compile (function missing);
  green: `cargo test -p voom-store reset_abandoned_ignores_an_unbound_verification`.
- Contract: staged reset and contradiction refusal. Mode: focused-test in Task 2 (needs
  artifact handle and verification rows the commit fixture owns).
- Contract: `lease_attempt_superseded_in_tx`. Mode: focused-test in Task 3.

Interfaces (produced):

```rust
pub async fn reset_abandoned_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    verification_id: ArtifactVerificationId,
    artifact_handle_id: ArtifactHandleId,
    source_file_version_id: FileVersionId,
) -> Result<(), VoomError>;
pub async fn lease_attempt_superseded_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    lease_id: LeaseId,
) -> Result<bool, VoomError>;
```

Steps:
1. Add the test:

```rust
#[tokio::test]
async fn reset_abandoned_ignores_an_unbound_verification() {
    let fixture = fixture().await;
    let mut tx = crate::tx::begin_read_then_write(&fixture.pool, "test: reset unbound")
        .await
        .unwrap();
    SqliteAudioSynthesisOperationRepo::reset_abandoned_in_tx(
        &mut tx,
        ArtifactVerificationId(1),
        ArtifactHandleId(1),
        fixture.source_file_version_id,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let operations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audio_synthesis_operations")
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(operations, 0, "a commit with no synthesis producer has nothing to reconcile");
}
```

2. Run it; expect a compile error naming `reset_abandoned_in_tx`.
3. Implement in `impl SqliteAudioSynthesisOperationRepo`, after `finalize_in_tx`:

```rust
/// Return the producer bound to an abandoned receiptless commit to `planned` at its
/// next dispatch generation (#936). No write when no producer is bound to the
/// verification; any shape other than an exactly staged, terminally dispatched
/// producer contradicts a pending commit and is a database error.
pub async fn reset_abandoned_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    verification_id: ArtifactVerificationId,
    artifact_handle_id: ArtifactHandleId,
    source_file_version_id: FileVersionId,
) -> Result<(), VoomError> {
    let Some(record) = Self::for_verification_in_tx(tx, verification_id).await? else {
        return Ok(());
    };
    let operation = &record.operation;
    let attempt =
        Self::get_dispatch_attempt_in_tx(tx, operation.id, operation.dispatch_generation)
            .await?;
    let terminal = attempt.is_some_and(|attempt| {
        attempt.status == AudioSynthesisDispatchAttemptStatus::Terminal
            && operation.staging_path.as_ref() == Some(&attempt.staging_path)
    });
    if operation.state != AudioSynthesisOperationState::Staged
        || operation.artifact_handle_id != Some(artifact_handle_id)
        || operation.source_file_version_id != source_file_version_id
        || operation.commit_record_id.is_some()
        || operation.result_file_version_id.is_some()
        || record.companions.iter().any(|companion| companion.lineage_id.is_some())
        || !terminal
    {
        return Err(VoomError::database(format!(
            "abandoned commit's synthesis producer {} is not exactly staged",
            operation.operation_key
        )));
    }
    let next = operation.dispatch_generation.checked_add(1).ok_or_else(|| {
        VoomError::database("synthesis dispatch generation overflow".to_owned())
    })?;
    let id = i64_from_u64(operation.id, "abandoned synthesis operation")?;
    sqlx::query(
        "UPDATE audio_synthesis_companions SET result_provider_stream_index = NULL, \
         codec = NULL, channels = NULL, language = NULL, title = NULL, \
         disposition_default = NULL, disposition_forced = NULL, \
         disposition_commentary = NULL, result_facts = NULL WHERE operation_id = ?",
    )
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(|error| VoomError::database_context("reset abandoned synthesis companions", error))?;
    let result = sqlx::query(
        "UPDATE audio_synthesis_operations SET state = 'planned', dispatch_generation = ?, \
         claim_lease_id = NULL, claim_token = NULL, claim_expires_at = NULL, \
         staging_path = NULL, expected_size_bytes = NULL, expected_checksum = NULL, \
         worker_result = NULL, artifact_handle_id = NULL, artifact_location_id = NULL, \
         verification_id = NULL, probe_worker_id = NULL, probe_payload = NULL \
         WHERE id = ? AND state = 'staged' AND dispatch_generation = ? \
         AND verification_id = ?",
    )
    .bind(i64::from(next))
    .bind(id)
    .bind(i64::from(operation.dispatch_generation))
    .bind(i64_from_u64(verification_id.0, "abandoned synthesis verification")?)
    .execute(&mut **tx)
    .await
    .map_err(|error| VoomError::database_context("reset abandoned synthesis operation", error))?;
    require_one_update(result.rows_affected(), "abandoned synthesis operation")
}

/// Whether `lease_id` dispatched a terminal producer generation that has since been
/// superseded by abandonment: its completion lost the producer rather than finding
/// corruption. Quarantined or active attempts are excluded: their outcome is unknown.
pub async fn lease_attempt_superseded_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    lease_id: LeaseId,
) -> Result<bool, VoomError> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audio_synthesis_dispatch_attempts attempt \
         JOIN audio_synthesis_operations operation ON operation.id = attempt.operation_id \
         WHERE attempt.dispatch_lease_id = ? AND attempt.status = 'terminal' \
           AND attempt.generation < operation.dispatch_generation)",
    )
    .bind(i64_from_u64(lease_id.0, "superseded synthesis lease")?)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| VoomError::database_context("superseded synthesis lease", error))
}
```

4. Green: `cargo test -p voom-store reset_abandoned_ignores_an_unbound_verification` →
   `1 passed`.
5. Commit: `feat(store): reset an abandoned staged synthesis producer`.

## Task 2 — Reconcile in the shared settlement helper

Verification (all `focused-test` in `crates/voom-control-plane/src/artifact/commit/mod_test.rs`,
green with `cargo test -p voom-control-plane --all-features <name>`):
- `abort_commit_returns_the_staged_synthesis_producer_to_a_fresh_generation` — red before
  the hook: producer still `staged`, generation 0.
- `abort_commit_rolls_back_with_a_contradictory_synthesis_producer` — red before the hook:
  abort succeeds instead of a database error.
- `abort_commit_keeps_an_ambiguous_synthesis_producer_staged` — guards Success 3 (passes
  before and after; it bites if the hook runs before the receipt gates — verify by moving
  the call to the top of `abort_commit` temporarily and observing red).
- `drift_settlement_returns_the_staged_synthesis_producer_to_a_fresh_generation` — red
  before the hook. It drives `settle_receiptless_in_tx` directly: the drift entry
  `settle_pending_on_drift_in_tx` first validates genuine owner evidence, which a local
  fixture verification bound to a producer cannot carry, and it reaches the producer only
  through this same unconditional call (`intent.rs`), whose removal the existing
  `authorize_refusal_settles_and_releases_the_slot` catches.

Interfaces consumed: `reset_abandoned_in_tx` (Task 1); `read_receiptless_scope_in_tx`,
`settle_receiptless_in_tx` (existing, `pub(super)` in `recovery.rs`).

Steps:
1. Add the fixture helper and producer reader to `commit/mod_test.rs`:

```rust
/// Bind a staged synthesis producer, its companion and its terminal generation-0
/// attempt to the prepared commit's verification and handle.
async fn bind_synthesis_producer(cp: &ControlPlane, staged: &VerifiedStage, prepared: &PreparedCommit) {
    sqlx::raw_sql("INSERT INTO workers (id, name, kind, status, registered_at, last_seen_at) VALUES (901, 'synth', 'synthetic', 'active', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO jobs (id, kind, state, priority, created_at, updated_at) VALUES (901, 'synth', 'open', 0, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO tickets (id, job_id, kind, state, priority, payload, attempt, max_attempts, next_eligible_at, created_at, state_changed_at) VALUES (901, 901, 'synth', 'leased', 0, '{}', 1, 3, '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');
        INSERT INTO leases (id, ticket_id, worker_id, state, acquired_at, expires_at, last_heartbeat_at, ttl_seconds) VALUES (901, 901, 901, 'held', '1970-01-01T00:00:00Z', '9999-01-01T00:00:00Z', '1970-01-01T00:00:00Z', 3600);")
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO media_snapshots (id, file_version_id, probed_at, payload) VALUES (901, ?, '1970-01-01T00:00:00Z', '{}')")
        .bind(i64::try_from(staged.source_file_version_id.0).unwrap())
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::query("INSERT INTO audio_synthesis_operations (id, operation_key, planned_operation_id, source_file_version_id, source_media_snapshot_id, target_codec, target_channels, container, target_path, state, dispatch_generation, claim_lease_id, claim_token, claim_expires_at, staging_path, expected_size_bytes, expected_checksum, worker_result, artifact_handle_id, artifact_location_id, verification_id, probe_worker_id, probe_payload, created_at) VALUES (901, 'abandoned-synthesis', 'node', ?, 901, 'aac', 2, 'mkv', '/abandoned-synthesis.mkv', 'staged', 0, 901, 'claim', '9999-01-01T00:00:00Z', '/g0/out.mkv', 1, 'hash', '{}', ?, ?, ?, 901, '{}', '1970-01-01T00:00:00Z')")
        .bind(i64::try_from(staged.source_file_version_id.0).unwrap())
        .bind(i64::try_from(staged.artifact_handle_id.0).unwrap())
        .bind(i64::try_from(staged.artifact_location_id.0).unwrap())
        .bind(i64::try_from(prepared.record.verification_id.0).unwrap())
        .execute(cp.pool_for_test()).await.unwrap();
    sqlx::raw_sql("INSERT INTO audio_synthesis_companions (operation_id, ordinal, companion_id, source_snapshot_stream_id, source_provider_stream_index, result_snapshot_stream_id, result_provider_stream_index, codec, channels, disposition_default, disposition_forced, disposition_commentary, result_facts) VALUES (901, 0, 'companion', 'a-1', 1, 'companion', 2, 'aac', 2, 1, 0, 0, '{}');
        INSERT INTO audio_synthesis_dispatch_attempts (operation_id, generation, dispatch_lease_id, worker_id, worker_epoch, idempotency_key, attempt_directory, staging_path, status, evidence_kind, evidence_at, created_at) VALUES (901, 0, 901, 901, 0, 'abandoned-synthesis-0', '/g0', '/g0/out.mkv', 'terminal', 'terminal_response', '1970-01-01T00:00:00Z', '1970-01-01T00:00:00Z');")
        .execute(cp.pool_for_test()).await.unwrap();
}

/// (state, generation, every bound producer column still set, companion codec set)
async fn synthesis_producer(cp: &ControlPlane) -> (String, i64, bool, bool) {
    let (state, generation, bound): (String, i64, bool) = sqlx::query_as(
        "SELECT state, dispatch_generation, COALESCE(claim_token, staging_path, expected_size_bytes, \
         worker_result, artifact_handle_id, artifact_location_id, verification_id, probe_worker_id, \
         probe_payload) IS NOT NULL FROM audio_synthesis_operations WHERE id = 901",
    ).fetch_one(cp.pool_for_test()).await.unwrap();
    let codec: bool = sqlx::query_scalar(
        "SELECT COALESCE(result_provider_stream_index, codec, channels, result_facts) IS NOT NULL \
         FROM audio_synthesis_companions WHERE operation_id = 901",
    ).fetch_one(cp.pool_for_test()).await.unwrap();
    (state, generation, bound, codec)
}
```

   `bound` is true when any bound column remains set; a reset producer reads `false`.

2. Add the tests:

```rust
#[tokio::test]
async fn abort_commit_returns_the_staged_synthesis_producer_to_a_fresh_generation() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    bind_synthesis_producer(&cp, &staged, &prepared).await;

    let report = cp.abort_commit(staged.artifact_handle_id, prepared.intent_id).await.unwrap();

    assert_eq!(report.state, ArtifactCommitState::Failed);
    // A retry of the same key must find a fresh, unclaimed generation with no
    // write-once result left from the abandoned one.
    assert_eq!(synthesis_producer(&cp).await, ("planned".to_owned(), 1, false, false));
    let attempt: String = sqlx::query_scalar(
        "SELECT status FROM audio_synthesis_dispatch_attempts WHERE operation_id = 901 AND generation = 0",
    ).fetch_one(cp.pool_for_test()).await.unwrap();
    assert_eq!(attempt, "terminal", "the abandoned generation stays as history");
}

#[tokio::test]
async fn abort_commit_rolls_back_with_a_contradictory_synthesis_producer() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    bind_synthesis_producer(&cp, &staged, &prepared).await;
    sqlx::raw_sql("UPDATE audio_synthesis_dispatch_attempts SET status = 'active', evidence_kind = NULL, evidence_at = NULL")
        .execute(cp.pool_for_test()).await.unwrap();

    let error = cp.abort_commit(staged.artifact_handle_id, prepared.intent_id).await.unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::DbUnreachable, "{error}");
    assert_eq!(intent_state(&cp, prepared.intent_id).await, "pending");
    assert_eq!(record_state(&cp, prepared.record.id).await, "pending");
    assert_eq!(synthesis_producer(&cp).await, ("staged".to_owned(), 0, true, true));
}

#[tokio::test]
async fn abort_commit_keeps_an_ambiguous_synthesis_producer_staged() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    node_authorize(&cp, &node, prepared.intent_id).await.unwrap();
    node_report_applying(&cp, &node, prepared.intent_id).await.unwrap();
    // Bound after the fence: the owner-evidence guard would refuse a local verification.
    bind_synthesis_producer(&cp, &staged, &prepared).await;

    let error = cp.abort_commit(staged.artifact_handle_id, prepared.intent_id).await.unwrap_err();

    assert_eq!(error.error_code(), ErrorCode::Conflict, "{error}");
    assert_eq!(synthesis_producer(&cp).await, ("staged".to_owned(), 0, true, true));
}

#[tokio::test]
async fn drift_settlement_returns_the_staged_synthesis_producer_to_a_fresh_generation() {
    let (cp, _db, dir) = fixture().await;
    let staged = stage_and_verify_bytes(&cp, dir.path(), b"source bytes").await;
    let prepared = prepare_for_abort(&cp, &staged, dir.path()).await;
    bind_synthesis_producer(&cp, &staged, &prepared).await;
    let mut tx = voom_store::tx::begin_read_then_write(cp.pool_for_test(), "test: drift synthesis")
        .await.unwrap();
    let intent = cp.artifact_commit_intents.require_intent_in_tx(&mut tx, prepared.intent_id).await.unwrap();
    let scope = super::recovery::read_receiptless_scope_in_tx(&cp, &mut tx, &intent).await.unwrap();
    // The drift path's owner-evidence check is exercised by publication tests;
    // this drives the shared settlement both abandonment paths call.
    super::recovery::settle_receiptless_in_tx(&cp, &mut tx, &intent, &scope, ArtifactCommitFailure {
        failure_class: FailureClass::CommitFailure,
        error_code: ErrorCode::CommitFailure,
        message: "authorization refused".to_owned(),
        finished_at: cp.clock().now(),
    }).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(intent_state(&cp, prepared.intent_id).await, "aborted");
    assert_eq!(synthesis_producer(&cp).await, ("planned".to_owned(), 1, false, false));
}
```

   Import `ArtifactCommitFailure` / `FailureClass` if the test module does not already.
3. Run the four tests; expect the first, second and fourth red.
4. Hook in `settle_receiptless_in_tx`, after `mark_commit_failed_in_tx`:

```rust
    voom_store::repo::media::audio_synthesis_operations::SqliteAudioSynthesisOperationRepo::reset_abandoned_in_tx(
        tx,
        scope.record.verification_id,
        scope.record.artifact_handle_id,
        scope.record.source_file_version_id,
    )
    .await?;
```

   and extend its doc comment: "…and return a bound synthesis producer to a fresh
   generation (#936)".
5. Green: all four pass.
6. Commit: `fix(control-plane): reset the synthesis producer on commit abandonment`.

## Task 3 — Superseded lease readers and admission retry

Verification: `focused-test`
`abandoned_synthesis_commit_readmits_a_fresh_generation` in
`crates/voom-control-plane/src/artifact/publication/mod_test.rs`; green with
`cargo test -p voom-control-plane --all-features abandoned_synthesis_commit_readmits`.
Red before the waiter reorder: the waiter returns a database error ("unbound owner
verification…"); red before the resolve change: completion returns a database error.

Interfaces consumed: `lease_attempt_superseded_in_tx` (Task 1); the Task 2 hook;
existing `owner_commit()`, `owner_completion_input()`, `RELEASE_LEASE`, `admit_in_tx`
(`audio.rs`, `pub(crate)`), `stage_in_tx`, `PendingMedia::wait`,
`transcode_selection_from_payload_and_snapshot` (`crate::audio::selection`),
`voom_plan::planner::audio::synthesis_companion_id`.

Steps:
1. Test outline (the implementer writes it in full in `publication/mod_test.rs`):
   - `owner_commit()` gives commit `C`, intent `I`, verification `V` on lease 1.
   - Insert `media_snapshots` id 9000001 for version 9000001 with streams
     `v-1` (video, index 0) and `a-1` (audio, index 1, eac3, 6 channels).
   - Build the synthesize payload (`type synthesize_audio`, `target_codec aac`,
     `container mkv`, `source_media_snapshot_id 9000001`, channel filter `gte 6`,
     `target_channels 2`, `operation_id`, one companion from
     `synthesis_companion_id(operation_id, "a-1")`), compute the selection with
     `transcode_selection_from_payload_and_snapshot`, and write a
     `transcode_audio` media dispatch whose `selection` is that plan's `selection` and
     whose settings are `{"target_codec":"aac","profile":"default","add_track":true,
     "target_channels":2}`, output root 9000001. Store it on ticket 1 with kind
     `synthetic.workflow.operation.transcode_audio` via
     `WorkflowTicketPayload::new_for_test(.., OperationKind::TranscodeAudio, rendered)`
     where `rendered` carries the source ids, `media_dispatch` and `audio`.
   - `admit_in_tx` with lease 1 → `AudioAdmission::Dispatch`; producer `planned`
     generation 0 with one attempt.
   - Simulate staging by SQL: attempt `terminal`; producer `staged` bound to `V`'s
     handle/location, `staging_path` = the attempt's, worker result and probe set;
     companion results set; clear `V`'s workflow ticket/lease fields (a genuine
     synthesis verification carries none).
   - Admission again with lease 1 → `Conflict` (staged producer refuses).
   - `abort_commit(handle, I)` → `Failed`; producer `planned` generation 1.
   - `PendingMedia { context, commits: vec![C] }.wait()` → `Conflict` containing
     "publication stopped".
   - `stage_in_tx` with `owner_completion_input` on the synthesis ticket → `Conflict`
     containing "abandoned".
   - `RELEASE_LEASE`; insert lease 2 (held) for ticket 1, worker 1; `admit_in_tx` with
     lease 2 → `Dispatch`; the generation-1 attempt has `dispatch_lease_id` 2 and an
     `attempt_directory` ending `generation-1`.
   - `admit_in_tx` with lease 2 again → `Conflict` containing "already dispatched".
2. Run it; expect red at the waiter assertion.
3. In `PendingMedia::wait` (`publication/mod.rs`), move the `Failed`/`RecoveryRequired`
   record and `Aborted`/`RecoveryRequired` intent check above
   `audio::guard_binding_in_tx`, unchanged otherwise.
4. Run; expect red at the completion assertion.
5. In `resolve_in_tx` (`publication/audio.rs`), synthesis branch:

```rust
let Some((record, claim)) =
    SqliteAudioSynthesisOperationRepo::claimed_for_lease_in_tx(tx, context.lease_id).await?
else {
    if SqliteAudioSynthesisOperationRepo::lease_attempt_superseded_in_tx(tx, context.lease_id)
        .await?
    {
        return Err(VoomError::Conflict(
            "synthesis completion's generation was abandoned; a retry admits a fresh generation"
                .to_owned(),
        ));
    }
    return Err(VoomError::database(
        "synthesis completion has no admitted operation".to_owned(),
    ));
};
```

6. Green; then `just fmt-check`, `just lint`, `just source-checks`.
7. Commit: `fix(control-plane): report an abandoned synthesis generation as a conflict`.

## Deferrals

none
