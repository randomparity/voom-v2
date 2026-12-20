# Remove unused scan-worker secrecy dependency (#1140)

## Problem

The scan worker declares an unused `secrecy` development dependency.
Issue #1140 requests its removal and a green CI suite.

## Scope

Remove the scan worker's development dependency declaration and regenerate
its lockfile edge through Cargo. Retain other crates' legitimate dependencies.
This is one dependency cleanup unit; no ownership transition or caller migration
is needed. Keeping the unused edge provides no behavior and fails the criterion;
removing the workspace dependency would exceed the requested surface.

### Failure model

The deletion could break a hidden test import or leave the lockfile stale.
All-target, all-feature compilation and locked metadata check these risks.
No runtime behavior or persisted data contract changes.

## Success

The scan worker no longer declares or resolves a direct `secrecy` dependency.
It builds with all targets and features, and `just ci` passes (#1140).

## Validation

`focused-test`: assert with Python `tomllib` that the scan worker manifest's
`dev-dependencies` and the lockfile's scan-worker dependencies omit `secrecy`.
Expected red: the existing declaration and lock edge fail the assertion.
Green: run the same assertion after removal and Cargo lockfile regeneration.
Run `cargo build -p voom-scan-worker --all-targets --all-features`,
`cargo metadata --locked --no-deps --format-version 1`, `just fmt-check`,
`just lint`, configured commit hooks, and `just ci`.
