# Seal store raw SQLx accessors (#1139)

## Authority and outcome

Issue #1139 and WORK:SCOPE token `q1139-cea2f869` govern this change.
Operator approval: 2026-12-20 03:31 UTC, "Approve all ten as shown",
including typed pool opening and production caller migration.
Exclusions: empty, narrowed from issue: none.
ADR 0157 is accepted and already selects opaque store handles; this change
finishes its transitional-accessor removal without a new architecture decision.

## Design

`StorePool::connect(&str) -> Result<StorePool, VoomError>` becomes the production
pool-opening interface, delegating to the existing no-create implementation.
The free raw `connect` function and its root export remain test-only, so existing
SQLx fixtures do not force a broad test rewrite. `StorePool::wrap`,
`From<SqlitePool>`, `StoreTx::into_raw`, `StoreTxError::as_raw`, and the transaction
`Deref`/`DerefMut` implementations become test-only alongside existing raw hooks.
Store internals retain a crate-private `wrap` in production and use `raw_pool`/`raw_conn`.
The three internal From calls in leases/workflow_progress use that private wrap.
This change explicitly enables the store test feature in the test-support manifest.
The staging seed retains its raw fixture API; its public wrap stays test-only.

Production pool users in ControlPlane, HealthPlane and the API server call the
associated typed constructor and pass the resulting handle directly.
The migration runner retains its raw private pool parameter, wraps a typed
handle privately for the existing named opener, and uses `raw_conn` explicitly
for migration operations. No SQL, lock mode, cancellation mechanism, transaction
ownership, migration ordering, schema validation or diagnostic string changes.

Alternatives: returning StorePool from the existing free function forces changes
through existing raw fixtures without improving the production boundary. Keeping
that function publicly raw leaves the same bypass even after gating wrap/From.
Deleting fixture accessors would force unrelated fixture rewrites.

## Success

C1: default production store API has no public typed-to-raw or raw-to-typed
accessor among the enumerated pool, transaction, connection and error hooks.
C2: staging seed compiles using its explicitly enabled test compatibility surface.
C3: migration production code compiles with Deref and From disabled.
C4: existing migration, pool, transaction, health and CLI smoke behavior passes.
C5: production store/control-plane/API/CLI builds exclude test feature unification;
workspace default and all-feature verification plus `just ci` pass.

## Failure model

Deployments: local CLI and bounded API server; their Rust callers are trusted.
Assets: production pool/transaction opacity, migration ordering and diagnostics.
Covered elsewhere: existing pool/init/tx tests own no-create, lock and source-chain proof.

- Prevent: a remaining raw production escape, caught by default-feature rustdoc
  compile-fail examples and isolated production builds.
- Detect: accidental migration or diagnostics regression, through existing
  migration/transaction/pool tests and the smoke user path.
- Recover: revert the encapsulation change; there is no persisted-state change.
- Accept: code explicitly enabling the documented test feature can use raw
  fixtures; adversarial source editing and future APIs are outside this boundary.

## Threat model

The typed Rust boundary narrows raw SQLx access for trusted application code.
The test-support manifest explicitly opts fixture code into raw access; no production
crate enables that feature. No network or persisted input boundary is added or widened.
Existing URL parsing and diagnostics remain controlled by the unchanged pool opener.
Source-editing adversaries and explicitly test-feature builds are outside opacity guarantees.

## Validation

Compile-fail examples separately exercise wrap, From, raw free connect, into_raw,
as_raw, transaction Deref/DerefMut, existing pool/connection raw borrowing and
connection construction without test features. A controlled public-accessor
violation must make the associated compile-fail example unexpectedly compile.
The examples are disabled when the test feature intentionally exposes these APIs.
Existing tests cover no-create opening, migration lock ownership and errors,
transaction rollback/savepoints/cancellation and driver error source identity.
Production build checks must run individual packages with `--lib`/`--bins`,
not workspace test targets that unify the test feature.

Build with `cargo build -p voom-store --lib`. Extract the default-only rustdoc
examples into a temporary Markdown file and run `rustdoc --test` with explicit
`--extern` paths for that build's StorePool, SQLx and core rlibs and dependency
search path. Include a positive typed-opening example to prove linkage. Cargo's
ordinary doc-test graph enables the fixture feature; `cargo rustdoc --test` uses
check-only dependency metadata, so neither substitutes for this isolated proof.
