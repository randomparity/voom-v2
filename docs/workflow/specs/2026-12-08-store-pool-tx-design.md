# StorePool and StoreTx boundary types (issue #1044)

Decision record: [ADR 0157](../../adr/0157-store-pool-and-tx-boundary-types.md).

## Problem

`voom-store` openers and `begin_savepoint` take and return raw `sqlx` types, so caller crates
name `sqlx::SqlitePool` and `sqlx::Transaction`, and `artifact_access_resolution.rs` names
`sqlx::SqliteConnection`. This step adds the opaque boundary types and moves the openers onto
them. Repository signatures are the next step (#1045).

## Scope

In: `StorePool` and `StoreTx<'a>` in `crates/voom-store/src/{pool,tx}.rs`, re-exported from
`lib.rs`; the four openers and `begin_savepoint` on them; opaque `StoreTxError` and
`StoreConn<'c>`; transitional raw accessors (ADR 0157 point 4); mechanical opener call-site
edits in each workspace file that calls an opener (`voom-store`, `voom-control-plane`, and
`crates/voom-node-agent/tests/primary_audio_compatibility.rs`; `voom-test-support` and
`voom-artifact` only if a hit appears) and the two
`StoreTxError` sites in `crates/voom-cli/tests/support/owner_node.rs`; the private
`&mut Transaction` parameters that feed `begin_savepoint` (`artifact/commit/intent.rs`,
`scan/sessions.rs`); the
`StoreConn` use in `workflow/plan/artifact_access_resolution.rs`; ADR 0157, its index row and
the `Later decision` sections of ADRs 0083, 0086, 0087.

Out (owners): repository constructors and `*_in_tx` signatures (#1045); control-plane
`open_with_pool` callers (#1046); artifact/scan/workflow callers (#1047); dropping the
`sqlx` dependency and updating `check-transaction-openers` (#1019); repo pool fields (#1028).

Ownership: the opener policy stays in `voom-store/src/tx.rs`; callers keep delegating to it.
Each caller migrates only to wrap its pool with `StorePool::wrap` and, where it hands the
transaction to a function taking a raw connection, to use the transitional accessor. No
compatibility path is retained beyond the listed transitional items.

### Failure model

1. Actors and deployments: workspace developers and CI compiling the crates; the `voom`
   CLI, API server and node agent running the unchanged SQL against local SQLite.
2. Invariants: `BEGIN IMMEDIATE` versus deferred `BEGIN` per opener (ADR 0083/0086);
   cancelled open never strands the write lock (ADR 0087); commit/rollback error messages and
   downcastable `sqlx::Error` source (`VoomError::database_context`).
3. Accepted: a caller can still reach the raw handle through the transitional accessors, until
   #1019; `StorePool::wrap` clones the pool `Arc` per call, negligible and removed by #1028.
4. Covered elsewhere: opener bypass detection by `scripts/check-transaction-openers.sh`
   (ADR 0086; updated by #1019).

## Success

1. `StorePool` and `StoreTx<'a>` exist and `commit`, `rollback`, `savepoint` are inherent
   methods of `StoreTx`; no inherent signature on `StorePool`, `StoreTx`, `StoreTxError` or
   `StoreConn` names a `sqlx` type except these transitional items: `StorePool::as_raw`,
   `StoreTx::into_raw`, `StoreTxError::as_raw`, `StoreConn::from_raw`, `StoreConn::as_raw_mut`,
   and the `Deref`/`DerefMut` impls of `StoreTx`.
2. The four named openers take `&StorePool` and return `StoreTx`; `begin_savepoint` takes
   `&mut StoreTx`; lock mode per opener and cancellation behaviour are as before.
3. `artifact_access_resolution.rs` no longer imports `sqlx`.
4. Transitional accessors are each documented transitional and name #1019 as remover.
5. A commit or rollback error renders and downcasts to the same `sqlx::Error` as before.
6. ADR 0157, index row (Status `Accepted`), and the three `Later decision` sections exist.
7. No SQL text, transaction boundary or error-mapping change; `just ci` is green.

## Validation

- Opener lock modes and cancellation: `focused-test` existing `crates/voom-store/tests/cancelled_begin_releases_write_lock.rs`,
  ported to `StorePool`/`StoreTx`; green: `cargo test -p voom-store --test cancelled_begin_releases_write_lock`.
- `StoreTx` commit/rollback/savepoint and error source: `focused-test` new sibling file
  `crates/voom-store/src/tx_test.rs` (red: items missing; green: `cargo test -p voom-store tx`),
  including the source downcast to `sqlx::Error` and `Display` equality.
- `StoreConn` from `StoreTx::conn`: `focused-test` new case in `tx_test.rs` running a query
  through the transitional accessor on the borrowed handle.
- Caller edits (269 opener sites in 79 files, about 71 `&mut *tx` rewrites, the savepoint
  parameter chains, two `StoreTxError` handlers): `task-test-not-applicable` — the edits wrap or
  re-type values with no behavioural change, so no task-specific test could fail; the
  observation is `cargo build --workspace --all-targets --all-features` plus the unchanged
  `cargo test -p voom-store` and `just test`.
- ADR and index: `focused-test` `just check-adr-index`.
- No `sqlx` type outside transitional items: `task-test-not-applicable` — a compile-time
  property of signatures; checked by `rg -n 'sqlx' crates/voom-store/src/tx.rs crates/voom-store/src/pool.rs`
  with every hit either in a body or on a `# Transitional` item.
