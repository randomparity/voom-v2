# Close the test-module layout bypass (#1007)

Authority: #1007 `WORK:SCOPE` `q1007-0db2f325`; governed by ADR 0004 and 0012.

## Problem

`artifacts/mod.rs` loads a 3,348-line `artifacts/tests.rs` through a bare `#[cfg(test)] mod tests;`.
The layout guard cannot see it, the paused-time guard scans only `*_test.rs` and `tests/`, and
Sonar counts it and `*_test_support.rs` helpers as production. The guard's ast-grep
patterns also ignore their attributes: `#[cfg(test)] #[path = "x_test.rs"] mod $M;` matches a bare
`mod plain;` (ast-grep 0.45.0), so check 2 passes on any module declaration.

## Scope

1. Split `tests.rs` into `mod_test.rs` (shared `pub(super)` fixtures, cross-cutting tests) and
   `handles_test.rs`, `verification_test.rs`, `commits_test.rs`, `evidence_test.rs`, each with
   its sibling's method tests, linked by `#[cfg(test)] #[path] mod tests;`.
   Bodies move unchanged.
2. `check-test-layout.sh`: bind attributes with an ast-grep rule (`follows` bounded to the
   contiguous attribute/comment run). Check 2 then requires a real `#[cfg(test)]` and `#[path]`.
   New check 3: an external `mod NAME;` gated by `cfg(test)` or `cfg(all(.., test, ..))` must
   have a `#[path]` ending `_test.rs` or `_test_support.rs`, or be named `*_test_support`, or load
   a module file whose sibling `<stem>_test.rs` exists (the approved shim shape). Check 1 is unchanged.
3. `check-paused-time-db.sh` scans every `.rs` under `crates/*/src/` and `crates/*/tests/`.
   Rejected: adding only `*_test_support.rs` (leaves cfg(test) shims like `process_supervisor.rs`
   unguarded). The whole-tree scan is green on `6d235b29`.
4. Sonar: replace `test_support.rs` with `*test_support*.rs` in test inclusions and coverage/CPD exclusions.
5. New `check-test-layout-selftest.sh`, wired as a `just` recipe in `source-checks` and a
   pre-commit hook; AGENTS.md Testing layout names check 3.

No ADR: both guards keep their ADR's decision; selftests pin the widened scope.

### Failure model

1. **Actors and deployments:** contributors and agents committing locally (prek hooks); CI `just source-checks` on Linux and macOS.
2. **Invariants and assets at stake:** no test-gated module under `crates/*/src/` escapes the guards; no test lost in the split.
3. **Accepted failure classes:**
   - `cfg(any(test, feature))` modules: not test-only; all are named `*test_support*`, which Sonar classifies.
   - Nested inline-module path resolution: check 1 forbids inline modules under `src/`.
   - Shim modules (approved exclusion) stay Sonar "production"; they are compiled only in tests.
4. **Covered elsewhere:** inline `mod {}` bodies — check 1; unresolved modules — cargo.

## Success

- `artifacts/tests.rs` is gone; the voom-store test count is unchanged and all pass.
- Both guards pass on the branch; the layout guard fails on `main`'s `tests.rs` shape.
- Selftests prove the accept and reject cases below.

## Validation

- Split: `focused-test` — `cargo test -p voom-store --all-features repo::media::artifacts` reports the
  same passed count before and after (red: a dropped test lowers it).
- Check 2/3: `focused-test` — `check-test-layout-selftest.sh` cases: reject bare `#[cfg(test)] mod tests;`,
  reject `#[path]` to a non-`_test.rs`, reject a `_test.rs` whose sibling has only a bare `mod x;`;
  accept linked `_test.rs`, `*_test_support`, `cfg(all(test, ..))`, the shim shape, ungated modules.
  Red: the current script accepts the reject cases.
- Paused-time scope: `focused-test` — selftest case `crates/x/src/helper.rs` with pause+pool exits 1 (red on the current script).
- Sonar globs: `task-test-not-applicable` — no local consumer of the file exists; SonarCloud analysis is the observer.
