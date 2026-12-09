# voom-control-plane lib.rs and cases/** on StorePool and StoreTx (issue #1046)

Decision record: [ADR 0157](../../adr/0157-store-pool-and-tx-boundary-types.md); no new ADR.

## Problem

`ControlPlane` stores a raw `sqlx::SqlitePool`, `open_with_pool*` take one, and
`cases/execution/remote_execution/acquire/locality.rs` takes `&mut Transaction<'_, Sqlite>`, so
`lib.rs` and `cases/**` cannot stop naming `sqlx`. #1045 moved the repository signatures onto
`StorePool` / `StoreTx`; this step moves the control-plane entry points that sit on top of them.

## Scope

In:

- `ControlPlane.pool` becomes `StorePool`; `open_with_pool` and `open_with_pool_and_rng` take
  `StorePool`; `ControlPlane::open` converts the pool `connect` returns with `.into()`.
  Repository constructors receive `pool.clone()`.
- `resolve_ticket_owner_locality_in_tx` takes `&mut StoreTx<'_>` and reaches its connection
  with `StoreTx::conn`.
- Minimum plumbing so the workspace compiles: `.into()` at every `open_with_pool*` call
  (tests, `voom-api`, `voom-test-support`, `voom-fakes`); `&StorePool::wrap(&cp.pool)` becomes
  `&cp.pool` wherever the crate reads the field (including non-test code in `artifact/`,
  `scan/`, `workflow/` and `local_worker.rs`, which only drop the wrap or an import);
  the raw-pool reads that remain use `StorePool::as_raw` because the voom-store function takes
  an `sqlx` handle: `probe_schema` and the `#[cfg(test)]` `seed_test_storage_root` in
  `open_with_pool_and_rng`, `ControlPlane::health`, and `resolve_file_locations` in
  `tool_preflight.rs`; sibling test files reach the raw pool for SQL fixtures through the
  `#[cfg(test)]` `ControlPlane::pool_for_test`, now defined in `lib_test.rs`.

Out (owners): `artifact/`, `scan/`, `workflow/` beyond the plumbing above (#1047); dropping the
`sqlx` dependency and the shell guard (#1019); collapsing repository `pool` fields (#1028);
any SQL, lock-mode, transaction-boundary, savepoint, commit/rollback or error-classification
change (none).

Ownership: the opener helpers stay in `voom_store::tx` (ADR 0086); no policy moves. `HealthPlane`
keeps its raw pool (#1047/#1019).

### Failure model

1. Actors: workspace developers and CI compiling crates; runtime behaviour is unchanged.
2. Invariants: SQL text, lock modes (ADR 0083/0086), cancellation safety (ADR 0087), error
   mapping and transaction boundaries are byte-identical; each opener call stays on the same
   helper.
3. Accepted: `ControlPlane::open_with_pool*` is a public signature change; callers pass
   `pool.into()` until #1019 removes the transitional `From<SqlitePool>`.
4. Covered elsewhere: raw `sqlx` use in artifact/scan/workflow (#1047).

## Success

1. `rg -n 'sqlx|SqlitePool|Transaction<' crates/voom-control-plane/src/lib.rs
   crates/voom-control-plane/src/cases -g '!*_test.rs'` matches only the `_sqlx_migrations`
   string in an error message.
2. The workspace builds with all targets and all features.
3. `just ci` is green; existing tests pass apart from fixture-type plumbing.

## Validation

- Type migration: `task-test-not-applicable` — behaviour-free; the compiler plus the existing
  control-plane and store suites exercise every call.
- Behaviour preservation: `focused-test` `cargo nextest run -p voom-control-plane` (green).
- Whole branch: `just ci`.
