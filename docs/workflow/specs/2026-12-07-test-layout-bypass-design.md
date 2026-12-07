# Close the test-module layout bypass (#1007)

Authority: #1007 `WORK:SCOPE` `q1007-0db2f325`; governed by ADR 0004 and 0012.

## Problem

`artifacts/mod.rs` loads a 3,348-line `artifacts/tests.rs` through a bare `#[cfg(test)] mod tests;`.
The layout guard cannot see it, the paused-time guard scans only `*_test.rs` and `tests/`, and
Sonar counts it and `*_test_support.rs` helpers as production. The layout guard's ast-grep
patterns ignore attributes and visibility (ast-grep 0.45.0): check 2 matches any bare `mod x;`,
and check 1 misses `#[cfg(test)] pub(crate) mod t { }`.

## Scope

1. Split `tests.rs` into `mod_test.rs` (shared `pub(super)` fixtures, cross-cutting tests) and
   `handles_test.rs`, `verification_test.rs`, `commits_test.rs`, `evidence_test.rs`, each with
   its sibling's method tests, linked by `#[cfg(test)] #[path] mod tests;`. Bodies move unchanged.
2. `check-test-layout.sh` matches `mod_item`s of any visibility through ast-grep rules whose
   `follows` is bounded to the item's contiguous attribute/comment run. A *test gate* is
   `cfg(test)` or `cfg(all(.., test, ..))`. Check 1 rejects test-gated inline modules. Check 2
   requires a test gate and `#[path = "<base>_test.rs"]` on one item. New check 3: a test-gated
   `mod NAME;` passes only with a `#[path]` ending `_test.rs`/`_test_support.rs`, a
   `*_test_support` name, or (the approved shim) a module file, resolved by Rust's rules, that
   has a sibling `<stem>_test.rs` and is listed in Sonar's test inclusions.
3. `check-paused-time-db.sh` scans every `.rs` under `crates/*/src/` and `crates/*/tests/`.
   Rejected: only adding `*_test_support.rs` (shims stay unguarded). Green on `6d235b29`.
4. In both guards an ast-grep failure exits 2, distinct from a match.
5. Sonar: `*test_support*.rs` replaces `test_support.rs`, and the three shims are listed, in
   test inclusions and coverage/CPD exclusions.
6. New `check-test-layout-selftest.sh` (bash 3.2/BSD-portable like its sibling), in
   `source-checks` and a pre-commit hook; AGENTS.md Testing layout names check 3.

No ADR: both guards keep their ADR's decision; selftests pin the widened scope.

### Failure model

1. **Actors and deployments:** contributors and agents committing locally (prek); CI `just source-checks` on Linux and macOS.
2. **Invariants and assets at stake:** no test-gated module under `crates/*/src/` escapes the guards; no test lost in the split.
3. **Accepted failure classes:**
   - `cfg(any(test, feature))` modules: not test-only; all are named `*test_support*`, which Sonar classifies.
4. **Covered elsewhere:** unresolved module files — cargo.

## Success

- `artifacts/tests.rs` is gone; the voom-store test count is unchanged and all pass.
- Both guards pass on the branch; the layout guard fails on `main`'s `tests.rs` shape.

## Validation

- Split: `focused-test` — `cargo test -p voom-store --all-features repo::media::artifacts` passes
  the same count before and after (red: a dropped test lowers it).
- Checks 1–3: `focused-test` — `check-test-layout-selftest.sh` rejects bare `#[cfg(test)] mod tests;`,
  `#[cfg(test)] pub(crate) mod x;`, `#[cfg(test)] pub(crate) mod t { }`, a non-`_test.rs` `#[path]`,
  a `_test.rs` sibling with only a bare `mod x;`, an unlisted shim; accepts `pub(super)` and
  `cfg(all(test, target_os))` links, `*_test_support`, listed shims in `lib.rs` and `foo.rs`, ungated modules. Red: the
  current script accepts the rejects.
- Paused-time: `focused-test` — selftest case `crates/x/src/helper.rs` with pause+pool exits 1.
- Wiring: `focused-test` — `just --dry-run source-checks` lists the selftest.
- Sonar globs, AGENTS.md: `task-test-not-applicable` — no local consumer reads them (shim listing: above).
