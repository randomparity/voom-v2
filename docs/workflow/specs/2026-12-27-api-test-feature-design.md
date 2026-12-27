# Isolated API tests for #1352

## Problem

Cargo compiles the cutoff integration target before applying the scan filter.
Its event count needs a control-plane accessor that default builds keep crate-private.
Workspace feature unification can hide the missing feature.

## Scope

Request the existing `voom-control-plane/test` feature through the API crate’s
dev-dependencies, following the node agent. No ownership or caller change is needed.
Gating the cutoff test would lose coverage. Enabling the feature by default would
expose test access in ordinary builds.

### Failure model

- Developers and CI run isolated API tests and default builds.
- Keep the cutoff assertions active and production repository access restricted.
- A missing toolchain may prevent compilation because setup is a prerequisite.
- Workspace-wide regression coverage belongs to `just ci`.

### Threat model

No new trust boundary. Only trusted test builds gain access to repository helpers.
Cargo resolver 3 separates dev features from normal builds. A misplaced feature
would widen Rust API visibility, detectable in the feature graph. Remote clients
cannot select build features. Compromised build tools are outside this change
because it relies on the existing trusted toolchain.

## Success

The scan filter runs matching tests, the cutoff test passes, and the default
production dependency graph and access restrictions stay unchanged.

## Validation

- Mode: focused-test. Expect E0624 at `events()` in `tests/server_cutoff.rs`
  before the fix. Run `cargo test -p voom-api scan` and
  `cargo test -p voom-api --test server_cutoff` with nonzero passing counts.
- Mode: focused-test. Compare `cargo tree --locked -p voom-api -e normal,build -f '{p} {f}'`
  before and after. Fail on a difference or a control-plane test feature.
  Check the diff for unchanged visibility and test sources.
