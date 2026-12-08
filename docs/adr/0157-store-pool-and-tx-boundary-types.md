# ADR 0157: Opaque StorePool and StoreTx boundary types in voom-store

## Status

Accepted

## Context

ADRs 0083, 0086 and 0087 make the four named openers in `voom_store::tx` the only way
to open a pool-level transaction. Their signatures take `&sqlx::SqlitePool` and return
`sqlx::Transaction<'static, Sqlite>`, so every caller crate names `sqlx` types and could
bypass the openers' lock-mode and cancellation guarantees by using the raw handle directly.
Issue #1017 moves the boundary to opaque types in a chain of steps; this record is step
one (#1044). Repository signatures (#1045), control-plane callers (#1046, #1047), the
`sqlx` dependency and guard (#1019) and repo pool fields (#1028) follow.

## Decision

1. `voom-store` exports `StorePool` (owns a `SqlitePool`) and `StoreTx<'a>` (owns a
   `Transaction<'a, Sqlite>`). Neither exposes a `sqlx` type in an inherent method
   signature except the transitional items in point 4.
2. `begin_read_then_write`, `begin_write_first`, `begin_read_only` and
   `begin_serialized_read` take `&StorePool` and return `StoreTx<'static>`. `begin_savepoint`
   takes `&mut StoreTx` and returns `StoreTx`. Lock modes (`BEGIN IMMEDIATE` for the first
   and last, deferred `BEGIN` for the other two), the detached-open cancellation design of
   ADR 0087, SQL text and error mapping are unchanged.
3. `StoreTx` offers `commit`, `rollback` and `savepoint`. Their error is the opaque
   `StoreTxError`, which displays as the underlying driver error and converts into the
   boxed source of `VoomError::database_context`, so the downcastable source chain and the
   rendered message stay byte-identical. `StoreTxError` is deliberately not a `std::error::Error`
   (that would conflict with the `From` impl that keeps the source a `sqlx::Error`); a caller
   that needs the driver error uses the transitional `StoreTxError::as_raw`. `StoreConn<'c>` is an opaque borrowed connection
   handle obtained from `StoreTx::conn`.
4. Transitional raw accessors keep not-yet-migrated callers compiling: `StorePool::wrap`
   and `StorePool::as_raw`, `Deref`/`DerefMut` from `StoreTx` to the raw transaction,
   `StoreTx::into_raw`, `StoreTxError::as_raw`, `StoreConn::from_raw` and `StoreConn::as_raw_mut`. Each is
   documented transitional; #1019 removes them once no caller needs them.
5. ADRs 0083, 0086 and 0087 each gain a `## Later decision:` section naming `StorePool` and
   `StoreTx` as the boundary types their rules now apply to. Their decisions are unchanged.

## Consequences

- Any caller still on the raw types goes through a greppable transitional item, so each
  later step in the chain has a mechanical completion measure.
- `Deref` makes `&mut tx` coerce to `&mut Transaction` at existing `*_in_tx` call sites;
  `&mut *tx` on an owned `StoreTx` yields the raw transaction rather than the connection, so
  the roughly 70 such sites (`rg -n '&mut \*[a-z_]*tx\b' crates -g '*.rs'`) are rewritten to
  `&mut **tx` where the compiler requires. A commit or rollback error that a caller binds as
  `sqlx::Error` (for example `crates/voom-cli/tests/support/owner_node.rs`) or converts with
  `?` needs `StoreTxError::as_raw` or an explicit `map_err`. `Deref` uses are not greppable;
  #1045 finds them by removing the impl and fixing the compile errors.
- `StorePool::wrap` clones the pool handle (an `Arc` increment) at each not-yet-migrated
  call site; this cost disappears when repositories hold `StorePool` (#1028).
- `check-transaction-openers` still matches the same syntax; its update belongs to #1019.

## Considered & rejected

- **Explicit accessor only, no `Deref`.** verified: `rg -n '&mut \*tx|&mut tx|tx\.(commit|rollback)' crates -g '*.rs' | wc -l`
  on `main` at 2858a825 prints 1511 uses of an opened transaction, each needing an accessor call before #1045 changes the repository
  signatures they feed.
- **Return `VoomError` from `commit` and `rollback`.** verified: `rg -n '\.commit\(\)|\.rollback\(\)' crates -g '*.rs' | wc -l`
  on `main` at 2858a825 prints 369 call sites that map the error with their own context string; a context argument
  would change every one and alter existing messages.
- **Keep the raw openers beside new ones.** judgment: two paths for the same lock-mode
  contract recreates the bypass this decision exists to close.
- **Do nothing.** judgment: leaves every caller crate coupled to `sqlx` and the chain's later
  steps with nothing to migrate to.
