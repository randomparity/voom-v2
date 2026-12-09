# voom-control-plane artifact/, scan/, workflow/ off raw sqlx handles (issue #1047)

Decision record: [ADR 0157](../../adr/0157-store-pool-and-tx-boundary-types.md); no new ADR.

## Problem

After #1045 and #1046, the only production code in `artifact/`, `scan/` and `workflow/` that
reaches a raw driver handle is `workflow/plan/artifact_access_resolution.rs`: it calls
`StoreConn::as_raw_mut` to feed `resolve_storage_root`, `resolve_file_location` and
`resolve_active_incarnation`, which are generic over `sqlx::Executor`.

## Scope

In:

- The three voom-store resolvers (`repo/execution/artifact_access_resolution.rs`) take
  `&mut StoreConn<'_>`; their SQL is untouched and runs on `StoreConn`'s connection through a
  new `pub(crate)` accessor in `tx.rs`.
- `resolve_artifact_access` passes its `StoreConn` straight through; no `as_raw_mut` call.
- `StoreConn::from_raw` and `StoreConn::as_raw_mut` become `#[cfg(any(test, feature = "test"))]`;
  the only remaining callers are test code.
- Test helpers in both `_test.rs` files wrap the pool or transaction in a `StoreConn`.
- `HealthPlane` (`health.rs`, the last non-test `sqlx` import, handed to #1047 by #1046) holds a
  `StorePool`; `from_pool` takes one and `voom-api` callers pass `.into()`.
- `probe_schema` and `resolve_file_locations` take `&StorePool` (the former delegates to a
  crate-private raw variant that `init` and in-crate tests use); `StorePool::as_raw` is gated to
  `cfg(any(test, feature = "test"))` with a `pub(crate)` `raw_pool` for the store itself. The
  control-plane callers (`lib.rs`, `health.rs`, `tool_preflight.rs`) drop `as_raw`.

Out (owners): `StorePool::wrap` and `From<SqlitePool>` (non-test callers: repositories, `connect`;
#1019/#1028); `StoreTx` `Deref`/`into_raw`, `StoreTxError::as_raw` (non-test callers remain;
#1019); dropping the `sqlx` dependency (#1019); any SQL, lock-mode, transaction-boundary or
error-classification change (none).

Ownership: no policy moves; the resolvers stay in `voom-store`. Obsolete path removed: the
non-test raw accessors on `StoreConn`, kept as test-only helpers; ADR 0157 still holds.

### Failure model

1. Actors: workspace developers and CI compiling crates; runtime behaviour is unchanged.
2. Invariants: resolver SQL, row validation and `AccessResolutionError` classification are
   byte-identical; resolution still runs on the caller's connection, so it observes the caller's
   transaction.
3. Accepted: the three resolvers are a public `voom-store` signature change; the only external
   callers are in this workspace (pre-release, no published consumers).
4. Covered elsewhere: remaining raw conversions listed under Out (#1019, #1028).

## Success

1. `rg -n 'sqlx|SqlitePool|SqliteConnection|as_raw' crates/voom-control-plane/src/{artifact,scan,workflow} -g '!*_test.rs'` has no match; elsewhere in the crate only error-message strings name `sqlx`.
2. `StoreConn::from_raw`, `as_raw_mut` and `StorePool::as_raw` do not exist without `test` or `cfg(test)`.
3. The existing resolver tests (store and control-plane) pass unchanged in assertions,
   including resolution inside a caller transaction.
4. `just ci` is green.

## Validation

- Resolver signatures and accessor gating: `focused-test`: the store tests
  `test_resolution_composes_inside_a_caller_transaction` and the control-plane
  `artifact_access_resolution` tests; red is a compile failure once the accessor is gated and
  the resolvers still take a raw executor; green is
  `cargo nextest run -p voom-store artifact_access_resolution` and
  `cargo nextest run -p voom-control-plane artifact_access_resolution`.
- Release-build gating: `focused-test`: `cargo check -p voom-control-plane --all-targets` and
  `cargo check -p voom-store` without the `test` feature compile.
- Whole branch: `just ci`.
