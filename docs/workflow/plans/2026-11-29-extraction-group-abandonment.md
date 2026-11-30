# Atomic extraction-group abandonment — implementation plan (#959)

Goal: add `ControlPlane::abandon_extraction_group`, which fails every member of one stranded
extraction group and abandons its operation in one transaction.

Architecture: one store reader resolves the group by id. `recovery.rs` gains one function that
fences, validates every member with the existing ADR 0139 helpers, then calls #958's
`abandon_operation_in_tx` and the existing `settle_receiptless_in_tx` per member.
Spec: `docs/workflow/specs/2026-11-29-extraction-group-abandonment-design.md`.

Tech stack: Rust, sqlx 0.8 (SQLite), tokio tests.

Expected implementation size: 600–680 changed lines (M) — about 15 store lines, 150
control-plane lines and 440–500 test lines across two test files. Corrected after the build:
the first estimate omitted the group fixture's literal SQL, its two-phase shape (below) and
rustfmt's expansion of the bound queries; scope and design are unchanged.

## Global Constraints

- Production transactions open only through `voom_store::tx` helpers (ADR 0086); tests may use
  `pool.begin()`.
- Values read from SQLite are untrusted; contradictions are database errors.
- Unit tests live in sibling `*_test.rs` files (ADR 0004). No paused tokio time with a real pool.
- No ADR and no migration. Do not change `abort_commit`, `recover_commit`,
  `recover_extraction_group` or `publication/group.rs`.
- Guardrails: `cargo test -p <crate> --lib <filter>`, `just fmt-check`, `just lint`,
  `just source-checks`; `just ci` on the final candidate.

## File map

| File | Change | Owns |
|---|---|---|
| `crates/voom-store/src/repo/media/audio_extract_operations.rs` | modify | `get_by_id_in_tx` (S7) |
| `crates/voom-store/src/repo/media/audio_extract_operations_test.rs` | modify | S7 proof |
| `crates/voom-control-plane/src/artifact/commit/recovery.rs` | modify | the group transaction (S1–S6) |
| `crates/voom-control-plane/src/artifact/commit/mod.rs` | modify | public method and `ExtractionGroupAbandonment` |
| `crates/voom-control-plane/src/artifact/mod.rs` | modify | re-export of the report type for #960 |
| `crates/voom-control-plane/src/artifact/commit/mod_test.rs` | modify | S1–S6 proofs |

No caller migrates and no path is removed: this is a clean extension beside `abort_commit`.

## Task 1 — store reader

Interfaces: produces `SqliteAudioExtractOperationRepo::get_by_id_in_tx(tx: &mut
Transaction<'_, Sqlite>, operation_id: u64) -> Result<Option<AudioExtractOperationRecord>,
VoomError>`. Consumes the private `load_record_by_id(tx, id: i64)` in the same file.

Verification:
- Contract S7. Mode: focused-test. Test
  `get_by_id_reads_the_operation_and_misses_unknown_ids` in `audio_extract_operations_test.rs`.
  Red: compile error, no `get_by_id_in_tx`. Green:
  `cargo test -p voom-store --lib get_by_id_reads_the_operation` passes.

1. Add the test:

```rust
#[tokio::test]
async fn get_by_id_reads_the_operation_and_misses_unknown_ids() {
    let fixture = fixture().await;
    let id = force_claimed_state(&fixture, "prepared", 2, "live").await;
    let by_key = fixture.repo.get_exact_by_key(&fixture.operation(), &outputs()).await.unwrap();
    let mut tx = fixture.pool.begin().await.unwrap();
    let by_id = SqliteAudioExtractOperationRepo::get_by_id_in_tx(&mut tx, id).await.unwrap();
    assert_eq!(by_id, by_key);
    // Group abandonment resolves by id with or without a live claim.
    for missing in [id + 1, u64::MAX] {
        let found = SqliteAudioExtractOperationRepo::get_by_id_in_tx(&mut tx, missing).await;
        assert_eq!(found.unwrap(), None, "{missing}");
    }
    tx.rollback().await.unwrap();
}
```

2. Run the green command: expect a compile failure naming `get_by_id_in_tx`.
3. Add beside `claimed_for_lease_in_tx`:

```rust
    /// Read one operation and its ordered outputs by row id, claimed or not.
    ///
    /// # Errors
    /// Returns a database error for a corrupt persisted row.
    pub async fn get_by_id_in_tx(
        tx: &mut Transaction<'_, Sqlite>,
        operation_id: u64,
    ) -> Result<Option<AudioExtractOperationRecord>, VoomError> {
        let Ok(id) = i64::try_from(operation_id) else {
            return Ok(None);
        };
        load_record_by_id(tx, id).await
    }
```

4. Run the green command: expect one passing test. Commit
   `feat(store): read an extraction operation by id`.

## Task 2 — control-plane group abandonment

Interfaces: consumes Task 1's reader, `abandon_operation_in_tx(tx, u64, u32, OffsetDateTime)`
(#958), and in `recovery.rs` `read_receiptless_scope_in_tx`, `guard_retired_staging_in_tx`,
`settle_receiptless_in_tx`, `ReceiptlessScope`, plus `finalize::report_from_record(&record,
&Path, Option<CommitRecoveryReport>)`. Produces `pub struct ExtractionGroupAbandonment` and
`ControlPlane::abandon_extraction_group(&self, operation_id: u64, expected_generation: u32)
-> Result<ExtractionGroupAbandonment, VoomError>`, which #960 calls.

Verification (all in `commit/mod_test.rs`, green command
`cargo test -p voom-control-plane --lib abandon_extraction_group`; red for each is a compile
error until step 3, then the named assertion):
- S1 Mode: focused-test. `abandon_extraction_group_releases_every_member_and_the_claim`, over
  operation states `prepared` and `recovery_required`.
- S2 Mode: focused-test. `abandon_extraction_group_refuses_stale_generation_repeat_and_unknown_group`.
- S3 Mode: focused-test. `abandon_extraction_group_refuses_receipt_bearing_or_drifted_member`
  over `applying`, `applied`, a supplemental `outcome_unknown` and a drifted live pin epoch.
- S4 Mode: focused-test. `abandon_extraction_group_reports_contradiction_before_receipt_refusal`:
  member 0 `applying`; member 1 either a retired pin without an epoch advance, or `authorized`
  with `intent_epoch = 2` and no receipt → `DbUnreachable` in both cases.
- S5 Mode: focused-test. `abandon_extraction_group_rejects_corrupt_membership`: unbound output,
  no outputs, operation source moved to another file version, and member 1 receipt nulled after
  `applying` (epoch 2 while `authorized`) → `DbUnreachable`.
- S6 Mode: focused-test. `abandon_extraction_group_rolls_back_when_a_later_member_fails`: a
  `RAISE(FAIL)` trigger on member 1's record update; member 0 and the operation are unchanged.

1. Add the fixture to `mod_test.rs` in two phases, because node authorization demands owner
   completion evidence from a bound extraction member: `stranded_group(cp, dir)` seeds a second
   staged artifact from the same source version (same bytes, as seeding requires), and prepares
   each member at its own target, hiding member 0's live staging pin while member 1 prepares
   (standalone prepare refuses a second live source location); tests then drive node evidence;
   `bind_group(cp, &group, state)` binds both to operation 900 at generation 2 with a claim on
   lease 902. The sketch below shows the combined shape:

```rust
struct StrandedGroup {
    staged: Vec<VerifiedStage>,
    prepared: Vec<PreparedCommit>,
}

async fn stranded_group(cp: &ControlPlane, dir: &Path, state: &str) -> StrandedGroup {
    let first = stage_and_verify_bytes(cp, dir, b"member zero").await;
    let seeded = voom_test_support::staging_seed::seed_staged_artifact(
        cp.pool_for_test(), first.source_file_version_id, &unique_path(dir, "member1.bin"),
    ).await.unwrap();
    std::fs::write(&seeded.staging_path, b"member one").unwrap();
    verify_artifact_with_dispatcher(cp, VerifyArtifactInput {
        artifact_handle_id: seeded.artifact_handle_id,
        staging_root: seeded.staging_path.parent().unwrap().to_owned(),
    }, &StaticDispatcher::success(b"member one".to_vec()), &NoVerifyArtifactHooks)
    .await.unwrap();
    let second = VerifiedStage { artifact_handle_id: seeded.artifact_handle_id,
        artifact_location_id: seeded.artifact_location_id,
        source_file_version_id: seeded.source_file_version_id,
        staging_path: seeded.staging_path };
    let mut prepared = Vec::new();
    for (ordinal, staged) in [&first, &second].into_iter().enumerate() {
        prepared.push(super::prepare::prepare_commit(cp, CommitArtifactInput {
            artifact_handle_id: staged.artifact_handle_id,
            target_path: dir.join(format!("member-{ordinal}.bin")),
            placement_intent: CommitPlacementIntent::Retained,
        }).await.unwrap());
    }
    // rows: media_works/variants/asset_bundles/media_snapshots 900 (as bind_extraction_member),
    // workers/jobs/tickets/leases 902 (as bind_synthesis_producer, lease expires 9999),
    // audio_extract_operations 900 at `state`, dispatch_generation 2, claim on lease 902,
    // recovery columns 'commit_failure' when state = 'recovery_required',
    // and one bound output per member (ordinal, handle, location, verification, record).
    StrandedGroup { staged: vec![first, second], prepared }
}
```

   The commented rows are literal SQL. Reuse `bind_extraction_member`'s first three
   `media_works` / `media_variants` / `asset_bundles` statements and its `media_snapshots`
   statement unchanged (id 900), and `bind_synthesis_producer`'s `workers` / `jobs` / `tickets` /
   `leases` statement with every `901` replaced by `902`. Then:

```sql
INSERT INTO audio_extract_operations (id, operation_key, source_file_version_id,
  source_bundle_id, source_media_snapshot_id, state, dispatch_generation, claim_lease_id,
  claim_token, claim_expires_at, recovery_failure_class, recovery_error_code, recovery_message,
  created_at)
VALUES (900, 'abandon-group', ?1, 900, 900, ?2, 2, 902, 'group-claim', '9999-01-01T00:00:00Z',
  ?3, ?3, ?3, '1970-01-01T00:00:00Z');
-- ?1 source version, ?2 state, ?3 'commit_failure' for recovery_required else NULL
INSERT INTO audio_extract_operation_outputs (operation_id, ordinal, source_snapshot_stream_id,
  source_provider_stream_index, bundle_role, target_path, artifact_handle_id,
  artifact_location_id, verification_id, commit_record_id)
VALUES (900, ?1, 'audio-' || ?1, ?1, 'external_audio', ?2, ?3, ?4, ?5, ?6);
-- once per member: ordinal, record target_path, handle, artifact location, verification, record
```

   Add `async fn operation_state(cp) -> (String, Option<i64>)` reading `state, claim_lease_id`
   for id 900.
2. Write the six tests named above. S1 authorizes member 0 through `simulated_node` /
   `node_authorize` and retires the source version (as
   `abort_commit_releases_retired_source_and_inactive_root_attempts`) so `recover_commit` fails
   first; for `recovery_required` it authorizes both and moves intents and records with
   `mark_recovery_required_in_tx` / `mark_commit_recovery_required_in_tx`. It asserts the
   report's member record ids in ordinal order, `aborted` / `failed` states, retired pins,
   `("abandoned", None)` from `operation_state`, and `ErrorCode::Conflict` from
   `node_report_applying` on member 0. Every refusal test asserts both intents and records keep
   their prior states and `operation_state` is unchanged.
3. Add to `mod.rs` after `CommitRecoveryReport`:

```rust
/// Result of abandoning one stranded extraction group (#959).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionGroupAbandonment {
    pub operation_id: u64,
    pub dispatch_generation: u32,
    /// One failed-record report per member, in output ordinal order.
    pub members: Vec<CommitArtifactReport>,
}
```

   and beside `abort_commit` on `impl ControlPlane`:

```rust
    /// Abandon a whole stranded extraction group at `expected_generation`
    /// (ADR 0139 per member, ADR 0148 for the operation) in one transaction.
    ///
    /// # Errors
    /// `NotFound` for an unknown operation; `Conflict` for another generation or
    /// state, a receipt-bearing or otherwise ineligible member, or staging drift;
    /// a database error for contradictory durable state.
    pub async fn abandon_extraction_group(
        &self,
        operation_id: u64,
        expected_generation: u32,
    ) -> Result<ExtractionGroupAbandonment, VoomError> {
        recovery::abandon_extraction_group(self, operation_id, expected_generation).await
    }
```

   Re-export `ExtractionGroupAbandonment` from `artifact/mod.rs`'s `pub use commit::{…}`.
4. Add to `recovery.rs` after `abort_commit`:

```rust
pub(super) async fn abandon_extraction_group(
    cp: &ControlPlane,
    operation_id: u64,
    expected_generation: u32,
) -> Result<super::ExtractionGroupAbandonment, VoomError> {
    use voom_store::repo::media::audio_extract_operations::{
        AudioExtractOperationState, SqliteAudioExtractOperationRepo,
    };
    let mut tx = begin_read_then_write(&cp.pool, "recovery: abandon_extraction_group").await?;
    let operation = SqliteAudioExtractOperationRepo::get_by_id_in_tx(&mut tx, operation_id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("audio extraction operation {operation_id}")))?;
    if operation.operation.dispatch_generation != expected_generation
        || !matches!(
            operation.operation.state,
            AudioExtractOperationState::Prepared | AudioExtractOperationState::RecoveryRequired
        )
    {
        return Err(VoomError::Conflict(format!(
            "extraction operation {operation_id} is not a prepared or recovery_required group \
             at generation {expected_generation}"
        )));
    }
    if operation.outputs.is_empty() {
        return Err(VoomError::database(format!(
            "prepared extraction operation {operation_id} has no outputs"
        )));
    }
    let mut members = Vec::with_capacity(operation.outputs.len());
    for output in &operation.outputs {
        let record_id = output.commit_record_id.ok_or_else(|| {
            VoomError::database(format!("extraction output {} has no commit", output.id))
        })?;
        let intent = cp
            .artifact_commit_intents
            .get_by_commit_record_in_tx(&mut tx, record_id)
            .await?
            .ok_or_else(|| VoomError::database(format!("extraction commit {record_id} has no intent")))?;
        let scope = read_receiptless_scope_in_tx(cp, &mut tx, &intent).await?;
        if scope.record.source_file_version_id != operation.operation.source_file_version_id {
            return Err(VoomError::database(format!(
                "extraction commit {record_id} source differs from its operation"
            )));
        }
        if scope.location.retired_at.is_some() {
            guard_retired_staging_in_tx(&mut tx, &intent, &scope.prepared_address).await?;
        }
        require_pre_journal_epoch(&intent)?;
        members.push((intent, scope));
    }
    for (intent, scope) in &members {
        require_abandonable_member(intent, scope)?;
    }
    let now = cp.clock().now();
    SqliteAudioExtractOperationRepo::abandon_operation_in_tx(
        &mut tx, operation_id, expected_generation, now,
    )
    .await?;
    let mut reports = Vec::with_capacity(members.len());
    for (intent, scope) in &members {
        let failed = settle_receiptless_in_tx(cp, &mut tx, intent, scope, ArtifactCommitFailure {
            failure_class: FailureClass::CommitFailure,
            error_code: ErrorCode::CommitFailure,
            message: format!(
                "operator abandoned extraction group {operation_id} at generation \
                 {expected_generation}; intent {} aborted", intent.id
            ),
            finished_at: now,
        })
        .await?;
        reports.push(super::finalize::report_from_record(
            &failed, std::path::Path::new(&failed.target_path), None,
        ));
    }
    commit_tx(tx).await?;
    Ok(super::ExtractionGroupAbandonment {
        operation_id,
        dispatch_generation: expected_generation,
        members: reports,
    })
}

/// A receiptless live intent sits at its pre-journal epoch: authorize and group
/// recovery marking each bump it once. A later epoch contradicts a lost receipt.
fn require_pre_journal_epoch(intent: &ArtifactCommitIntent) -> Result<(), VoomError> {
    let expected = match intent.state {
        ArtifactCommitIntentState::Pending => 0,
        ArtifactCommitIntentState::Authorized => 1,
        ArtifactCommitIntentState::RecoveryRequired => 2,
        ArtifactCommitIntentState::Completed | ArtifactCommitIntentState::Aborted => return Ok(()),
    };
    if intent.receipt.is_none()
        && intent.supplemental_receipt.is_none()
        && intent.intent_epoch != expected
    {
        return Err(VoomError::database(format!(
            "receiptless extraction intent {} has epoch {} instead of {expected}",
            intent.id, intent.intent_epoch
        )));
    }
    Ok(())
}

/// ADR 0139 eligibility for one group member. Group recovery marks a receiptless
/// authorized member `recovery_required`, so that state is eligible.
fn require_abandonable_member(
    intent: &ArtifactCommitIntent,
    scope: &ReceiptlessScope,
) -> Result<(), VoomError> {
    if !matches!(scope.record.state, ArtifactCommitState::Pending | ArtifactCommitState::RecoveryRequired)
        || !matches!(
            intent.state,
            ArtifactCommitIntentState::Pending
                | ArtifactCommitIntentState::Authorized
                | ArtifactCommitIntentState::RecoveryRequired
        )
        || intent.receipt.is_some()
        || intent.supplemental_receipt.is_some()
    {
        return Err(VoomError::Conflict(format!(
            "extraction member intent {} is not a receiptless pending, authorized or \
             recovery_required commit", intent.id
        )));
    }
    if scope.location.retired_at.is_none() && scope.location.epoch != intent.staging_location_epoch {
        return Err(VoomError::Conflict(format!(
            "extraction member intent {} staging location epoch changed", intent.id
        )));
    }
    Ok(())
}
```

5. Run the green command: expect all six tests to pass. Run `just fmt-check`, `just lint`.
   Commit `feat(control-plane): abandon a stranded extraction group atomically`.

Rollback: revert the two commits; no schema or persisted vocabulary changes.
