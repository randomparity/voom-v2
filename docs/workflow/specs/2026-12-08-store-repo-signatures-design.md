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
crate-internal accessors (`StorePool::into_inner`, `StoreTx::raw_conn`), not the
`# Transitional` public items; voom-store unit tests, integration tests and
`test_support` fixtures; the minimum type plumbing in every dependent crate whose code no longer compiles (`voom-control-plane`, `voom-api`,
`voom-test-support`, `voom-cli`, `voom-fakes`, `voom-node-agent`; `voom-artifact` only if a hit
appears). The plumbing wraps a pool with `.into()` at constructor calls, rewrites
`&mut *tx` to `&mut tx` at `*_in_tx` calls, and re-types a helper's `&mut sqlx::Transaction`
parameter to `&mut StoreTx<'_>` only where that helper forwards its handle to a repository
`*_in_tx` method (a raw `Transaction` cannot become a `StoreTx`). Re-typing changes no body
logic beyond the extra deref the compiler requires.

Out (owners): control-plane call-site migration proper (#1018, #1046, #1047); removing the
transitional accessors and `Deref` (#1019); repository `pool` fields (#1028); any SQL,
lock-mode, transaction-boundary or error-mapping change (none).

Ownership: repository policy stays in the repo modules. Repositories keep their private
`pool: SqlitePool` field (#1028 owns the field); constructors unwrap the argument with the
crate-internal accessor. Private helpers that only run SQL keep taking a raw `&mut Transaction` or
`&mut SqliteConnection`, fed by `StoreTx::raw_conn`; private helpers that call a public
`*_in_tx` method take `&mut StoreTx` too. No compatibility path is added.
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
