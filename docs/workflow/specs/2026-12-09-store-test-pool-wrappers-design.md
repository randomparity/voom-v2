# Move store pool wrappers into test support

## Problem

Issue #1133 identifies pool wrappers on the identity and artifact repositories used only
by tests. The repository's `record_discovered_file` wrapper has no callers. Production
uses the transaction-aware ingest and rename operations through the control plane.

## Scope

For #1133, move the listed identity and artifact pool wrappers into extension traits
under the existing gated `voom_store::test_support` module. Import those traits in the
store, control-plane, and CLI test callers. Shared receiver syntax preserves the test
operations and transaction boundaries. Delete the unused `record_discovered_file` wrapper.
Use gated crate-private pool access and the existing row decoders for reads.

Explicit transactions at each test call site would repeat opener and commit policy.
Keeping inherent methods under a feature would leave fixture operations on the
repository types. The test-support traits put those operations under the fixture owner.

### Failure model

- **Actors and deployments** — workspace tests and shipped store, control-plane, and CLI builds.
- **Invariants and assets at stake** — opener mode and context, success-only commit, rollback
  on error, SQL predicates and ordering, checked decoding and error context, and event order.
- **Accepted failure classes** — none.
- **Covered elsewhere** — further pool encapsulation, #1019. CLI dispatch and control-plane
  field consolidation, #1025 and #1028.

## Success

The method list in #1133 is absent from the inherent repository API, and the relocated
methods are available to tests only. The unused ingest wrapper has no replacement.
Existing `*_in_tx` forms, production-used pool methods, and caller-owned transactions
keep their behavior. The standalone reads keep SQL, decoding and diagnostics, including
the live evidence filter, handle corruption, and the original checked-conversion
context in the four bindings that convert oversized IDs before SQL runs.

## Validation

- **focused-test** — from the root, audit declarations with this search. Expect 14 inherent
  methods on base and only the trait and impl declarations in gated test support after the move.

  ```sh
  rg -n '\bfn (create_file_(asset|version)|create_media_(work|variant)|record_discovered_file|reconcile_rename|get_identity_evidence|list_(live_)?identity_evidence_by_target|create_handle|record_location|retire_location|record_lineage|get_handle)\(' crates/voom-store/src
  ```

  Inspect both trait exports under the existing test gate in `voom-store/src/lib.rs`.
  Run `cargo check -p voom-store --lib --no-default-features`.
- **focused-test** — `cargo test -p voom-store --lib pool_reads_keep_oversized_id_context`
  checks the original Database context for oversized IDs. A relocated `module_path!()`
  in a moved read must cause this test to fail.
- **task-test-not-applicable** — this move makes no new SQL, transaction, or event behavior
  claim. Compare the old and relocated openers, commit and error paths, SQL, and decoders.
  Run existing store, control-plane, and CLI tests to exercise those preserved paths.
  Run `just ci` before push.
