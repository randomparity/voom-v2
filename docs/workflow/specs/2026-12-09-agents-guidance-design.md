# AGENTS.md guidance corrections (#570)

## Problem

Eight audited guidance items have stale or incomplete descriptions. Current main
already partially fixes migration embedding and CI grouping.

## Scope

Correct AGENTS.md against the live repository, starting with migration guidance.
Use canonical justfile, hook configuration and ErrorCode pointers rather than
copied enumerations. Describe delegation as sharing command text, while hook
and CI membership remain independently selected. Explain include_str! plus Migration::new and why sqlx macros
are avoided. Clarify envelope null fields and next_cursor using ADR 0031; point
transitional ownership to the remaining acceptance issue #425. Document separate
cargo-insta installation. This is one prose unit; no ownership transition occurs.

Approved exclusions: setup changes excluded (the separate install option satisfies
#570); crate-map additions belong to #569. Narrowed from issue: none.
No runtime, dependency or setup behavior changes; no ADR is warranted.

### Failure model

- Actors/deployments: contributors and agents following repository guidance.
- Invariants/assets: accurate documented commands, migration supply-chain choice,
  public CLI field descriptions and existing architecture ownership.
- Accepted classes: future artifact changes can stale prose; canonical pointers
  reduce copied lists, without promising automatic synchronization.
- Other owners: #569 owns crate-map additions; #425 owns byte-blind acceptance.

## Success

Items 1–8 of #570 are corrected or confirmed against current artifacts. Migration
wording is changed first. CI, hook and error-code membership use source pointers;
CLI pagination and null serialization match Envelope. Snapshot review names its
separate install prerequisite. No new unverifiable factual claim is introduced.

## Validation

- task-test-not-applicable: migration, CI/hook, error-code, transitional ownership,
  envelope and snapshot-tool prose. No executable behavior changes; wording tests
  would mirror prose. Compare each of the eight items directly with migrator.rs,
  Cargo.toml, justfile, .pre-commit-config.yaml, error.rs, envelope.rs, ADR 0031,
  issue #425 and setup recipe. Run just source-checks early and just ci before push.
