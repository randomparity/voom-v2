# Implement named receiptless intent abandonment

Goal: release an explicitly named stuck receiptless commit without a successor.
Architecture: recovery orchestration composes existing typed store APIs inside a
caller-owned immediate transaction. CLI selects this path through an optional
intent ID; ordinary recovery stays unchanged. Stack: Rust, tokio, sqlx, clap.
Expected implementation size: 600–1400 changed lines (M) — typed service/CLI entry points, extraction and staging guards, bounded address lookup, and lifecycle/corruption/concurrency fixtures.
The original forge build fit its forecast. Subsequent branch-review fixes add
receipt-loss and numeric-boundary regressions under the unchanged surface and M/250 denominator.
Security settlement adds live-pin consistency, diagnostic ordering and an indexed
replacement lookup with focused contract coverage. The approved direct-retirement
and cold-resume assertions add routine lifecycle coverage under the same M/250 denominator.

## Global Constraints

Preserve typed IDs, SQLite corruption diagnostics, immediate caller-owned
transactions, sibling unit tests, and the existing CLI envelope/error contract.
No migrations, dependencies, payload changes or control-plane byte operations.
Exclusions: placement redesign (#677), root-retirement policy (#678), node migration (#528),
extraction-group abandonment (#927), authorization-drift terminal-intent cleanup (#928).

## File map and ownership

- `crates/voom-control-plane/src/artifact/commit/recovery.rs`: add abort-only
  orchestration, using existing store CAS/record/identity APIs.
- Its parent `mod.rs`: public typed `abort_commit` method; `mod_test.rs`: lifecycle
  and fencing regressions. Existing callers retain `recover_commit` unchanged.
- `crates/voom-cli/src/cli.rs` and `commands/media/artifact.rs`: parse and dispatch
  optional named intent, preserving existing presentation. Sibling parser tests
  and integration tests where routing requires them.
- `crates/voom-store/src/repo/media/audio_extract_operations.rs` and sibling
  tests: add `has_extraction_binding_for_abort_in_tx(tx, commit_id, handle_id,
  verification_id) -> Result<bool, VoomError>`. Query outputs by any of the three
  typed IDs; LEFT JOIN parents; decode all matched numeric fields before validating
  identity completeness. A missing parent or inconsistent binding is Database,
  a coherent binding returns true. Existing full-operation API stays unchanged.
- `crates/voom-store/src/repo/media/identity.rs` and sibling tests: add one
  transaction-local rooted-address lookup returning the fully decoded location,
  using the existing unique live-address index without filtering source retirement.
- ADR 0139 and coupled index row explain the decision. No caller migration,
  obsolete paths or independent policy owners introduced.

## Task 1: release the named intent safely

Interfaces: new public async `ControlPlane::abort_commit(&self,
artifact_handle_id: ArtifactHandleId, intent_id: ArtifactCommitIntentId)
-> Result<CommitArtifactReport, VoomError>` delegates to recovery. Consume existing
`require_intent_in_tx`, `get_commit_record_in_tx`, `get_file_location_in_tx`,
`has_extraction_binding_for_abort_in_tx`, `mark_aborted_in_tx`, `mark_commit_failed_in_tx`,
`find_live_file_location_at_in_tx`, `retire_file_location_in_tx`, `report_from_record`
and `commit_tx`.

Verification:
- Mode: focused-test. `abort_commit` cases in `mod_test.rs`: retired source/root
  release and failed report, no successor; expected red is missing API, then
  existing recover's prepare failure before implementation. Green command:
  `cargo test -p voom-control-plane artifact::commit::tests::abort_commit`.
- Mode: focused-test. Same cases exercise stale/wrong IDs, receipt guard and
  corrupt/missing staging, repointed epoch, substituted source address,
  orphaned group membership, a cleared commit link with intact handle/verification,
  and substituted retired predecessor with live successor, timestamp-only retirement
  without an epoch advance (also with a receipt), later-live pin substitution
  by a later observation or equal-time proof-bearing row,
  direct-retirement timestamp contradiction versus an intervening update,
  plus injected failure rollback. An already-retired pin permits a live
  different-version occupant at its former address without mutating that occupant.
  Red is unintended
  mutation/acceptance when the corresponding guard is removed. Same command.
- Mode: focused-test. `abort_commit_preserves_applying_fence_when_its_receipt_was_lost`
  rejects an authorized epoch beyond its receiptless pre-journal epoch; red is
  successful abandonment after a persisted applying acknowledgement was erased.
  `cargo test -p voom-control-plane abort_commit_preserves_applying_fence_when_its_receipt_was_lost --lib`.
- Mode: focused-test. Store sibling test `abort_membership_rejects_orphaned_output`:
  missing operation parent must be Database rather than None, with each commit,
  handle and verification key also tested as the sole match. Red is Ok(None);
  green command `cargo test -p voom-store abort_membership`.
- Mode: focused-test. Store rooted-address lookup retains a live location despite
  source-version retirement, rejects malformed matched-row data before classification,
  and excludes retired locations. Command:
  `cargo test -p voom-store live_rooted_location_lookup --lib`.
  Check the query plan against the migrated schema for use of the unique address index.
- Mode: task-test-not-applicable. ADR/spec rationale is human prose without an
  executable consumer; run the existing ADR structural guard, no prose snapshot.

Steps: write focused failing cases and run them; add the typed method and helper
following the spec's ordered transaction, with staging reads before mutation;
rerun focused cases and existing `recovery` cases. Commit with mandatory hooks.
The helper returns Conflict for unsafe state, Database for missing commit/staging
rows or matching extraction-output parents, and propagates repository corruption
errors. Verify the staged rooted address against the prepared report and use the
pinned staging epoch for a live retirement. For an already-retired row, require an
epoch above the prepared epoch before business refusals, and use one full-row
lookup at the prepared rooted address through the existing unique index to reject
a same-source live replacement;
skip a second retirement only once that check passes. For an unchanged live pin,
reject an observation time different from the intent request; equality supplies
consistency evidence only and is not unique identity. Reject any proof on the pin
before eligibility because prepare writes none. Direct retirement retains the
prepared observation at epoch plus one; later epochs may follow an address update.
Use the returned failed record
for its report. Document exact generation discovery in the spec. Any failure drops the transaction and rolls all writes back.

## Task 2: expose explicit CLI selection

Interfaces: `ArtifactCommand::RecoverCommit` adds `abort_intent: Option<u64>`.
The command handler accepts that option and matches it: Some(id) calls
`abort_commit(ArtifactHandleId(handle), ArtifactCommitIntentId(id))`; None calls
`recover_commit(ArtifactHandleId(handle))`. Feed either result through existing
`CommitArtifactData::from` and envelope emission.

Verification:
- Mode: focused-test. Sibling CLI parser test accepts explicit named intent,
  retains None without flag, accepts the SQLite maximum and rejects malformed
  or out-of-range IDs; expected red is unknown
  `--abort-intent`. `cargo test -p voom-cli abort_intent` is the green command.
- Mode: focused-test. CLI integration case on prepared receiptless fixture asserts
  exit 0, exactly one stdout envelope, status ok, data.artifact.state failed,
  and released durable intent. A fresh artifact show must select the original commit
  by ID and expose its failed state and operator reason naming the original intent,
  without freezing the full sentence. The original expected red is ordinary
  recovery preparing a successor. The out-of-range integration case must emit
  BAD_ARGS and exit 1 before opening a missing database. `cargo test -p voom-cli abort_intent`.

Steps: write/run regressions; implement option and deterministic dispatch; rerun
focused tests and control-plane recovery regressions; run `just ci` and hooks.
No rollback migration: remove the additive API/flag if reverting, leaving terminal
facts intact. Review whole diff/security, simplify, push and wait for remote CI.
