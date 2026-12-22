# SQLx dependency guard self-test

## Scope

Issue #1145: extract the existing metadata policy into
`scripts/check-control-plane-sqlx-dev-only.sh`, reading metadata from stdin.
The production recipe retains `cargo metadata --format-version 1 --no-deps --locked`
and pipefail. Remove the inline filter. Keep its exact package-count check,
SQLx prefix policy, non-dev rejection, and actionable diagnostics.
Add a fixture self-test script and recipe, run from source-checks. Both hooks
cover the guard family and justfile; the production hook retains manifest coverage.

### Failure model

- Actors and deployments: developers and CI running just/prek on GNU or BSD systems.
- Invariants and assets: normal/build SQLx dependencies remain forbidden;
  tool failures never become successful guard runs; tests exercise production policy.
- Accepted failure classes: none within the specified metadata/filter boundary.
- Covered elsewhere: Cargo validates workspace manifests; existing CI verifies Rust.

## Success

The real guard rejects normal SQLx and SQLx-prefixed build dependencies,
accepts dev-only SQLx and unrelated normal dependencies, and rejects missing
or duplicate target packages. Malformed metadata and failed jq/Cargo remain failures.
Self-tests and the production guard run through just and selected prek paths;
just ci passes. No unrelated hook changes.

## Validation

One Cast unit. Focused evidence: run fixture self-test red before extraction,
then green; temporarily make the shared guard pass everything and confirm the
self-test fails, restoring it afterward. Include missing/duplicate package and
invalid JSON cases. Stub Cargo failure to prove the recipe propagates it.
Verify source-checks dependency and hook path selection through just/prek.
Run shellcheck, fmt-check and lint; normal commit hooks; final just ci before push.
