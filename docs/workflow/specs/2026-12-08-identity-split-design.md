# Split voom-store repo/media/identity.rs by aggregate (#1021)

Status: light spec. Pure move; no ADR (no decision meets the ADR trigger).

## Charter

Break the 3.2k-line `crates/voom-store/src/repo/media/identity.rs` into an
`identity/` module directory. No SQL, signature, error, transaction-boundary or
failure-ordering change. The public surface of
`voom_store::repo::media::identity` is unchanged.

## Layout

| File | Contents |
|---|---|
| `mod.rs` | module docs, `pub use` of every submodule, `SqliteIdentityRepo` struct, `new`, `find_live_file_location_at_in_tx`, `Repository` impl |
| `vocab.rs` | `MediaWorkKind`, `ProducedBy`, `IdentityEvidenceTarget`, `LocationProof`, `AliasProof`, `RenameProof` |
| `ingest.rs` | ingest value types, `IngestRepo` and impl, alias/rename helpers |
| `works.rs` | `MediaWork`/`MediaVariant` types, traits, impls, row codecs |
| `assets.rs` | `FileAsset`/`FileVersion` types, traits, impls, row codecs |
| `locations.rs` | `FileLocation` types, `FileLocationRepo`, location inserts and codecs |
| `evidence.rs` | `IdentityEvidence` types, `IdentityEvidenceRepo`, evidence insert and codec |
| `snapshots.rs` | `MediaSnapshot` types, `MediaSnapshotRepo`, codecs |
| `*_test.rs` | the former `identity_test.rs` tests, grouped by aggregate |
| `identity_test_support.rs` | shared test helpers (`fresh`, `create_location`, `create_version`) |

Each submodule is `mod` (private) and re-exported with `pub use`, so every
public path is unchanged. Items that sibling submodules share (row codecs,
`insert_*` helpers, `parse` on vocabularies) widen from private to
`pub(super)`; nothing becomes `pub`.

## Verification

- Test count preserved: 54 tests before and after.
- `cargo test -p voom-store`, `just lint`, `just check-test-layout`, `just ci`.
- No caller outside `identity/` is edited.
