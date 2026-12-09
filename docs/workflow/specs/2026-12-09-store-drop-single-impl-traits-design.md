# Drop single-implementor store traits (#1027)

## Problem

Twelve `#[async_trait]` repository traits in `voom-store` each have one
implementor, so every call boxes a future with no polymorphism. Three pool
wrappers have no caller anywhere.

## Scope

- Convert `EventRepo`, `IngestRepo`, `MediaWorkRepo`, `MediaVariantRepo`,
  `FileAssetRepo`, `FileVersionRepo`, `FileLocationRepo`,
  `IdentityEvidenceRepo`, `MediaSnapshotRepo` into inherent `pub async fn`
  methods on `SqliteEventRepo` / `SqliteIdentityRepo`; keep method bodies.
- Delete `ArtifactHandleRepo`, `ArtifactVerificationRepo`, `ArtifactCommitRepo`
  and their impls; those impls only delegated to inherent `SqliteArtifactRepo`
  methods.
- Delete the callerless `get_file_asset`, `list_media_works`,
  `list_media_variants`.
- Callers: drop trait imports; `&dyn FileLocationRepo` becomes
  `&SqliteIdentityRepo`; the commit pipeline's `R: ArtifactCommitRepo`
  becomes `&SqliteArtifactRepo`. Remove the object-safety test, the
  `async-trait` dependency of `voom-store`, and mark the superseded
  identity-capabilities spec.
- No second implementor exists (checked with `rg "impl <Trait> for"`), so
  none is kept.
- Retained: wrappers with non-test callers (e.g. `latest_ticket_failure`),
  and pool wrappers called only from tests; they are test fixtures and removing them is
  separate work. Historical specs under `docs/specs/` naming the traits stay.

### Failure model

- Actors: developers and CI building the workspace; no runtime actor changes.
- Invariants: SQL, transaction ownership, event ordering, error mapping.
- Accepted: none beyond compile-time breakage, caught by `just ci`.
- Covered elsewhere: test-only wrapper removal, owner pending orchestrator.

## Success

- No `#[async_trait]` remains in `voom-store`.
- Workspace builds with zero warnings; method bodies unchanged.
- The three callerless wrappers are gone.

## Validation

- Contract: trait removal and caller migration. `task-test-not-applicable`:
  a compile-time change; `cargo check --workspace --all-targets` and the
  existing repo tests fail if any call or bound breaks.
- Contract: callerless wrapper deletion. `task-test-not-applicable`: `rg`
  shows no reference; compilation fails if one exists.
- Contract: unchanged runtime behavior. `focused-test`: existing
  `cargo test -p voom-store` suites, red only on regression; `just ci` green.
