# Split voom-store repo/media/identity.rs by aggregate (#1021)

## Problem

`crates/voom-store/src/repo/media/identity.rs` is 3.2k lines holding the value types, the
repository traits, `SqliteIdentityRepo` and the row codecs for five aggregates, so a change
to one aggregate touches a file covering all of them.

## Scope

A pure move into an `identity/` module directory; no SQL, signature, error, transaction or
failure-ordering change, and no ADR (no decision meets the ADR trigger).

- `mod.rs`: module docs, `pub use` of every submodule, `SqliteIdentityRepo`, `Repository` impl.
- `vocab.rs`, `ingest.rs`, `works.rs`, `assets.rs`, `locations.rs`, `evidence.rs`,
  `snapshots.rs`: types, traits, impls and codecs per aggregate.
- Former `identity_test.rs` tests move to sibling `*_test.rs` files per aggregate; shared
  helpers go to `identity_test_support.rs`.
- Items shared between submodules widen from private to `pub(super)`; nothing becomes `pub`.
- One non-move edit: the shared test helper `create_location` opens its transaction through
  `begin_write_first` because `check-transaction-openers` does not exempt the new support file.

## Success

- `voom_store::repo::media::identity` exports the same public paths; no caller is edited.
- Every submodule is under about 800 lines.
- The 54 tests of the old `identity_test.rs` exist unchanged in behavior.

## Validation

- Contract: public re-export surface and moved bodies = `task-test-not-applicable` (pure
  relocation; the unchanged compile of all workspace callers and the existing behavioral
  tests are the proof).
- Contract: test-layout and transaction-opener structure = existing guards
  (`just check-test-layout`, `just check-transaction-openers`).
- Run `cargo test -p voom-store identity`, `just lint`, `just ci`.
