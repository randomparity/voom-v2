# Plan: abandon an extraction group on target-absent evidence (#983)

Goal: `abandon_extraction_group` admits a member whose owner's latest re-observation found its
target absent with no temp sibling, so that stranded groups can be retired and re-extracted.

Architecture: one eligibility predicate in `require_abandonable_member` changes. The rest of
the #959 transaction (fence, contradiction pass, `abandon_operation_in_tx`,
`settle_receiptless_in_tx`) is reused unchanged. The runbook documents the operator flow.

Tech stack: Rust workspace, `sqlx` SQLite, `tokio` tests, `insta` CLI snapshots.

Expected implementation size: 150–250 changed lines (L) — one predicate, two control-plane
tests, one snapshot line and runbook prose. This is below the frozen L band because Option A
reuses the #959 transaction.

Spec: [2026-12-01-abandon-target-absent-group-design.md](../specs/2026-12-01-abandon-target-absent-group-design.md);
ADR: [0151](../../adr/0151-abandon-group-on-target-absent-evidence.md).

## Global Constraints

- Branch `fix/abandon-target-absent-group-983`, base `main`. No migration, schema, event or
  protocol change.
- Tests live in the sibling `mod_test.rs`. Do not pair paused tokio time with a real pool.
  Open transactions only through `voom_store::tx` helpers.
- Guardrails: `cargo test -p voom-control-plane abandon_extraction_group`,
  `cargo test -p voom-cli --test artifact_envelope abandon_extraction_group`, `just fmt-check`,
  `just lint`, `just source-checks`, and a final `just ci`.
- Do not touch `crates/voom-control-plane/src/cases/execution/remote_execution/acquire.rs`
  (sibling #982).

## File map

| File | Change | Owns |
|---|---|---|
| `crates/voom-control-plane/src/artifact/commit/recovery.rs` | modify `require_abandonable_member` | member eligibility (S1–S3) |
| `crates/voom-control-plane/src/artifact/commit/mod_test.rs` | add a test, extend refusal cases | S1–S3 evidence |
| `crates/voom-cli/tests/snapshots/artifact_envelope__artifact_abandon_extraction_group_refusals_change_nothing.snap` | refusal text | S4 |
| `docs/runbooks/operator-node-agent.md` | flow, refusal row, manual procedures | criterion 5 |

## Task 1 — admit target-absent members

**Interfaces.** Consumes `RESOLVED_NOT_APPLIED_REASON` and `CommitReceipt` (both already
imported in `recovery.rs`) and these test helpers in `mod_test.rs`: `fixture`, `simulated_node`,
`stranded_group`, `bind_group(cp, group, state)`, `mark_group_recovery_required`,
`member_states`, `operation_state`, `node_authorize`, `node_report_applying`,
`node_report_outcome(cp, node, intent, CommitOutcomeEvidence)`. Nothing later depends on it.

**Verification.**

- S1/S2 — Mode: focused-test. New `abandon_extraction_group_admits_target_absent_member`.
  Before the change it is red: `abandon_extraction_group` returns `Conflict` "is not a receiptless
  …". Green: `cargo test -p voom-control-plane abandon_extraction_group_admits_target_absent_member`.
- S3 — Mode: focused-test. Extended `abandon_extraction_group_refuses_receipt_bearing_or_drifted_member`
  with cases `applying`, `applied`, `supplemental_applied`, `supplemental_mismatched`,
  `temp_sibling`, `staging_drift`. Red under the controlled faults F1–F3 of step 6, each naming
  the cases it turns red. Green: `cargo test -p voom-control-plane
  abandon_extraction_group_refuses_receipt_bearing_or_drifted_member`.
- S4 — Mode: focused-test. `cargo test -p voom-cli --test artifact_envelope
  artifact_abandon_extraction_group_refusals_change_nothing` fails on the old snapshot text,
  then passes after `cargo insta accept`.

**Steps.**

1. Add the test in `mod_test.rs` after `abandon_extraction_group_releases_every_member_and_the_claim`:

```rust
/// A node that stopped mid-promotion leaves member 1 with an `applying` receipt; the
/// owner's re-observation then finds neither member's target nor a temp sibling (ADR 0151).
#[tokio::test]
async fn abandon_extraction_group_admits_target_absent_member() {
    let (cp, _db, dir) = fixture().await;
    let node = simulated_node(&cp).await;
    let group = stranded_group(&cp, dir.path()).await;
    for member in &group.prepared {
        node_authorize(&cp, &node, member.intent_id).await.unwrap();
    }
    node_report_applying(&cp, &node, group.prepared[1].intent_id)
        .await
        .unwrap();
    mark_group_recovery_required(&cp, &group).await;
    let target_absent = || {
        CommitOutcomeEvidence::OutcomeUnknown(OutcomeUnknownEvidence {
            reason: RESOLVED_NOT_APPLIED_REASON.to_owned(),
        })
    };
    for member in &group.prepared {
        node_report_outcome(&cp, &node, member.intent_id, target_absent())
            .await
            .unwrap();
    }
    bind_group(&cp, &group, "recovery_required").await;

    let report = cp.abandon_extraction_group(900, 2).await.unwrap();

    assert!(report.members.iter().all(|m| m.state == ArtifactCommitState::Failed));
    let terminal = ("aborted".to_owned(), "failed".to_owned(), true);
    assert_eq!(member_states(&cp, &group).await, vec![terminal.clone(), terminal]);
    assert_eq!(operation_state(&cp).await, ("abandoned".to_owned(), None));
    let reserved: Vec<i64> = sqlx::query_scalar(
        "SELECT target_reserved FROM audio_extract_operation_outputs \
         WHERE operation_id = 900 ORDER BY ordinal",
    )
    .fetch_all(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(reserved, vec![0, 0], "released targets admit a re-plan (ADR 0150)");
    // A late re-observation reaches an aborted intent and is refused.
    let late = node_report_outcome(&cp, &node, group.prepared[1].intent_id, target_absent())
        .await
        .unwrap_err();
    assert_eq!(late.error_code(), ErrorCode::Conflict);
}
```

2. Run it; expect `Conflict` "extraction member intent … is not a receiptless …" (red).
3. Replace `require_abandonable_member` in `recovery.rs` with:

```rust
/// ADR 0139 eligibility for one group member, widened by ADR 0151. Group recovery
/// marks a receiptless authorized member `recovery_required`, so that state is eligible.
/// A receipt-bearing member is eligible only while its owner's latest re-observation
/// (the supplemental slot, written only on a `recovery_required` intent) found its
/// target absent with no temp sibling.
fn require_abandonable_member(
    intent: &ArtifactCommitIntent,
    scope: &ReceiptlessScope,
) -> Result<(), VoomError> {
    let receipt_evidence_allows = match (&intent.receipt, &intent.supplemental_receipt) {
        (None, None) => true,
        (_, Some(CommitReceipt::OutcomeUnknown(unknown))) => {
            unknown.reason == RESOLVED_NOT_APPLIED_REASON
        }
        _ => false,
    };
    if !matches!(
        scope.record.state,
        ArtifactCommitState::Pending | ArtifactCommitState::RecoveryRequired
    ) || !matches!(
        intent.state,
        ArtifactCommitIntentState::Pending
            | ArtifactCommitIntentState::Authorized
            | ArtifactCommitIntentState::RecoveryRequired
    ) || !receipt_evidence_allows
    {
        return Err(VoomError::Conflict(format!(
            "extraction member intent {} is not abandonable: it must be a pending, authorized \
             or recovery_required commit that is receiptless or whose latest re-observation \
             found its target absent with no temp sibling (state {}, receipt {:?}, \
             supplemental {:?})",
            intent.id,
            intent.state.as_str(),
            intent.receipt.as_ref().map(CommitReceipt::kind_str),
            intent.supplemental_receipt.as_ref().map(CommitReceipt::kind_str),
        )));
    }
    if scope.location.retired_at.is_none() && scope.location.epoch != intent.staging_location_epoch
    {
        return Err(VoomError::Conflict(format!(
            "extraction member intent {} staging location epoch changed",
            intent.id
        )));
    }
    Ok(())
}
```

4. Run the new test: green.
5. In `abandon_extraction_group_refuses_receipt_bearing_or_drifted_member`, replace the loop
   list and the `_ =>` arm. Add these cases. For each `supplemental_*` and `temp_sibling` case:
   authorize, `node_report_applying`, move the intent to `recovery_required` in a
   `begin_write_first` transaction (as the old arm did), then `node_report_outcome` with
   `Applied(AppliedEvidence { observed: voom_test_support::commit_node::observed_facts(b"member zero") })`,
   `Mismatched(MismatchedEvidence { reason: "target exists with different bytes".into(), observed: None })`
   or `OutcomeUnknown(OutcomeUnknownEvidence { reason: format!("{RESOLVED_NOT_APPLIED_REASON}_variant_target_absent_with_temp_sibling") })`.
   The expected member-1 intent state is `recovery_required` for those three cases and
   `authorized` otherwise; every case still expects `Conflict` and no change.
6. Run the extended test: green. Then prove each refusal arm bites, one controlled fault at a
   time in `receipt_evidence_allows`, running the extended test under each and reverting it:
   - F1: the `OutcomeUnknown` arm returns `true` for any reason. Expect `temp_sibling` red.
   - F2: insert `(_, Some(_)) => true,` before `_ => false` (any supplemental admitted). Expect
     `supplemental_applied`, `supplemental_mismatched` and `temp_sibling` red.
   - F3: the whole `match` is replaced by `true`. Expect `applying` and `applied` red as well.
   Record which cases went red under each fault, then rerun the unfaulted test: green.
7. Run the CLI test; it fails on the snapshot message. `cargo insta accept`, rerun: green.
   The new message reads `… (state authorized, receipt Some("applying"), supplemental None)`.
8. `just fmt-check`, `just lint`. Commit `fix(control-plane): abandon a group on target-absent evidence`.

## Task 2 — runbook

**Verification.** Runbook — Mode: task-test-not-applicable. Operator prose with no executable
consumer.

Steps: leave the agent running for one poll after the refusal, then stop it. Replace the
receipt-refusal row so it routes by supplemental kind instead of pointing at `recover-commit`.
Add the `mismatched` and mixed-`applied` manual procedures and the temp-sibling note, linking
ADR 0151. Commit `docs(runbook): route extraction-group receipt refusals`.

## Deferrals

None.
