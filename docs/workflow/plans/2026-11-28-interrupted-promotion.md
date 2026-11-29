# Interrupted promotion implementation

Expected implementation size: 2250–2350 changed lines (M) — promotion state branches,
shared canonicalization, and fault/retry, stable multi-output layout, and filesystem trust regressions.
The earlier range undercounted complete fixtures and retained-source test updates;
the measured implementation remains within the same components and contracts.
The final audit cuts add read-only probing and reused-source guard fixtures;
these narrow historical behavior within the corrected forecast. The branch review
adds parent-identity, removed-directory, legal-name and absent-ancestor regressions;
this remains the same approved components and the optional filesystem sibling tests.
The operator-authorized five-finding settlement adds canonical rooted commit evidence,
unmatched-tip liveness, nested-root aliases, search-only parent identity, and
nonblocking optional cleanup regressions. This is a factual forecast correction;
the same production and sibling-test surfaces and two-candidate bound apply.
The subsequent authorized caller correction restores strict ordinary input lookup
and limits immutable evidence and matched recordless absence to the scoped batch;
its admission, retirement and scanned-original regressions use the same test surface.
The authorized layout settlement adds vacated-name preservation and mixed-operation
first-pass/candidate-agreement regressions, retaining the same components and bounds.
The literal/normalized configured-prefix matrix adds existing/missing leaves in both
creation modes and verifies descendant and escape refusal on the updated main base.
The final path-validation correction uses ordinary negative-path fixtures for
unresolved traversal and unused NotFound discovery, including retained current-tip
validation when every unused pair is skipped. No exploit demonstration is used.
The security settlement adds no-follow and existing-only partial-open guards,
pre-creation placement eligibility, and metadata-size rejection before hashing.
The same components and two historical candidates apply. The final source-I/O
error-code regression brings the measured Rust change to 2264 lines; this
factual range adjustment adds no scope or design denominator.
Fixed design denominator: 250 changed lines (M), from #688's live scope assessment.

## File map

- `artifact/fs.rs`: shared path validation; add promotion-only optional-leaf validation.
- `operation_source.rs`: rooted path/address checks; route promotion paths through the
  optional-leaf helper, keeping strict new-leaf staging and other operations unchanged; validate the raw
  rooted output directory before creating parents.
- `workflow/coordinator/promotion.rs`: transitional publication and placement; retain
  sources until commit, verify historical absent-source destinations, fail closed.
- Matching sibling tests: contract regressions; docs/spec/ADR 0143: approved decision.
No ownership transition or direct caller migration; #528 removes the exception later.

## One coupled implementation task

1. Extend the placement fault test with entrypoint retry; reproduce rejection before
   fixing source and target resolution. Add historical missing-source identity fixtures.
2. Introduce the optional-leaf validator and rooted promotion path resolver. Output
   target resolution accepts existing regular destinations for proof classification.
3. Recover original sidecar layout from validated immutable commit target paths and
   include already placed scoped siblings in common-directory calculations. Add
   a partially placed two-sidecar regression for both historical and retained-source retries.
4. Retain sources in low-level publication. Reject source inspection errors and unsafe
   file types; keep byte equality for source-present retries. Add historical verification
   in orchestration using durable location/version and existing observer only on NotFound.
5. Reject equal source/destination entries and multiply linked copy temps before
   truncation; unsupported link-count inspection fails closed. Reclaim the historical
   location-specific partial only with locked same-inode proof against the verified
   destination. Use noncreating read-only inspection before locking an associated
   partial; preserve unassociated partials. Historical probes create no directories
   and never unlink a source pathname that was absent at entry. Resolve absent
   working-directory ancestors without creation, compare parent directory identity,
   and preserve uninspectable optional historical partials with a warning. Keep source-present reserved
   namespace semantics. Derive stable and legacy historical candidates and require a
   unique identity match; propagate unexpected working-directory discovery failures.
6. Commit address/placement together, then best-effort source removal. Update low-level
   tests to express retained-source publication, not premature deletion.

Verification inventory:

- focused-test C1: promotion_test.rs historical recovery entrypoint case; expected red
  source-unavailable/new-leaf refusal; green `cargo test -p voom-control-plane promotion`.
- focused-test C2/C4: placement_failure_rolls_back_the_address_repoint extended retry;
  expected red premature source deletion; same green command plus existing contention tests.
- focused-test C3: historical mismatched bytes, directory/symlink targets, non-NotFound
  source inspection errors, raw output-directory aliases/escapes, equal entries,
  foreign-linked partial sentinel, associated/unassociated historical partials,
  stable/legacy ambiguity, working-directory ENOTDIR and rooted containment fixtures; expected red unsafe adoption or
  unavailable historical handling; green promotion and operation_source sibling suites.
- task-test-not-applicable: human-readable spec/plan/ADR; no executable consumer checks
  their prose semantics. Existing ADR-index guard validates the coupled index structurally.

## Guardrails and handoff

Use Cast: task branches share the same publication/recovery contract. Focused tests,
`just fmt`, hooks, and final `just ci`. Independent full-branch gauntlet and security
reviews follow. Integrated main 7a34ee36 before the final confirming review, preserving upstream
ADR 0139 and renumbering this unlanded decision to the root-assigned ADR 0143. BASE_BRANCH main; branch feat/resumable-promotion-688. Claim q688-f933551b.
No deferrals or open findings at design entry. Required final state is reviewed exact-head
MERGE-READY; leave merge and cleanup to the campaign operator.
