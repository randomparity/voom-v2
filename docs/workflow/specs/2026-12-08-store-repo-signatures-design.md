# voom-store repository signatures on StorePool and StoreTx (issue #1045)

Decision record: [ADR 0157](../../adr/0157-store-pool-and-tx-boundary-types.md); no new ADR.

## Problem

After #1044, repository constructors still take `sqlx::SqlitePool` and `*_in_tx` methods still
take `&mut sqlx::Transaction<'_, Sqlite>`, so every caller names `sqlx` types to use a
repository. This step moves those signatures onto the boundary types.

## Scope

In: every `Sqlite*Repo::new` and repo-level constructor in `crates/voom-store/src/repo/**`
takes `StorePool`; every public `*_in_tx` method (trait declarations, implementations, and
inherent methods) takes `&mut StoreTx<'_>`; implementations reach `sqlx` through two
crate-internal accessors (`StorePool::into_inner`, `StoreTx::raw_mut`), not the
`# Transitional` public items; voom-store unit tests, integration tests and
`test_support` fixtures; the minimum type plumbing in `voom-control-plane`, `voom-artifact`,
`voom-api`, `voom-test-support` (wrapping a pool with `StorePool::wrap`/`.into()` at
constructor calls, `&mut **tx` / `&mut tx` at `*_in_tx` calls) needed to compile.

Out (owners): control-plane call-site migration proper (#1018, #1046, #1047); removing the
transitional accessors and `Deref` (#1019); repository `pool` fields (#1028); any SQL,
lock-mode, transaction-boundary or error-mapping change (none).

Ownership: repository policy stays in the repo modules. Repositories keep their private
`pool: SqlitePool` field (#1028 owns the field); constructors unwrap the argument with the
crate-internal accessor. Private helpers that take a raw `&mut Transaction` or
`&mut SqliteConnection` stay, fed by `StoreTx::raw_mut`; no compatibility path is added.
`Deref` on `StoreTx` stays for out-of-crate callers; it is removed temporarily during the
work to find in-crate uses, then restored.

### Failure model

1. Actors: workspace developers and CI compiling crates; runtime behaviour is unchanged.
2. Invariants: SQL text, lock modes (ADR 0083/0086), cancellation safety (ADR 0087),
   error mapping and transaction boundaries are byte-identical.
3. Accepted: callers outside voom-store still reach raw types through the transitional
   accessors until #1018/#1019; `StorePool::wrap`/`.into()` clones the pool `Arc` per
   constructor call.
4. Covered elsewhere: opener bypass detection (`scripts/check-transaction-openers.sh`, #1019).

## Success

1. No `pub` item under `crates/voom-store/src/repo/` names `sqlx::SqlitePool` or
   `sqlx::Transaction` in a constructor or `*_in_tx` signature
   (`rg -n 'Transaction<|SqlitePool' crates/voom-store/src/repo -g '!*_test.rs'` shows only
   private fields, private helpers and read-only pool helpers).
2. Constructors take `StorePool`; `*_in_tx` take `&mut StoreTx<'_>`.
3. The workspace builds with all targets; voom-store tests pass unchanged in behaviour.
4. `just ci` is green.

## Validation

- Signature change: `task-test-not-applicable` — a type-level, behaviour-free change; the
  observation is the compiler plus the existing voom-store repository test suites, which
  exercise every constructor and `*_in_tx` method through the new types.
- Behaviour preservation: `focused-test` `cargo test -p voom-store` (green before and after).
- Callers: `cargo build --workspace --all-targets --all-features` then `just ci`.
