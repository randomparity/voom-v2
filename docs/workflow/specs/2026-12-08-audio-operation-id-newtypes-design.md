# Audio operation and attempt ID newtypes (issue #1048)

No new ADR; no migration. Parent: #1020. Follow-up owner for the shared claim/attempt module: #1049.

## Problem

`audio_extract_operations.rs` and `audio_synthesis_operations.rs` pass operation and dispatch-attempt
identifiers as bare `u64`, so the compiler cannot catch an extraction ID used where a synthesis ID or
an attempt ID is expected. `AGENTS.md` requires domain newtypes to survive repository and
orchestration boundaries.

## Scope

In:

- `voom-core` defines four IDs with `define_id!`: `AudioExtractOperationId`,
  `AudioSynthesisOperationId`, `AudioExtractDispatchAttemptId`, `AudioSynthesisDispatchAttemptId`
  (one attempt type per family, so an extraction attempt cannot be passed for a synthesis attempt).
- Both repositories type the operation row `id`, every `operation_id` and `attempt_id` field and
  parameter, and the helper return types that yield an operation ID. Raw `i64` values stay inside
  private SQL helpers; decoding wraps the checked `u64_from_i64` result.
- Direct callers change only their ID types: the control-plane commit and publication modules,
  `voom-worker-protocol` `CommitGroupIdentity` and `CommitGroupCompleteOutcome` (`operation_id`),
  the node-agent group-completion client and driver, `voom-cli`/`voom-api` boundary
  conversions, and the tests of all of these.

Out (owners): the shared claim/attempt module (#1049); other `u64` fields in these files (output,
companion, lineage, bundle member, asset IDs, synthesis `worker_id`) stay as they are; HTTP and CLI
parsing keep `u64` and wrap at the call site.

## Invariants

SQL text, schema, error variants and messages, and serialized payloads are unchanged. The IDs use
`#[serde(transparent)]`, so `CommitGroupIdentity`, `CommitGroupCompleteOutcome` and the CLI envelope
serialize the same bytes. `Display` prints the inner number, so interpolated messages and routes
are unchanged. The `Debug` output of the retyped worker-protocol structs now prints the newtype
wrapper; it is diagnostic text, not a payload.

### Failure model

1. Actors: developers and CI; runtime behaviour is unchanged.
2. Invariants: as above, plus the corrupt-storage checks (`u64_from_i64`, zero-ID rejection) run
   in the same order and with the same field labels.
3. Accepted: IDs are unvalidated on construction (existing `define_id!` contract).
4. Covered elsewhere: the claim/attempt vocabulary shared by both repositories (#1049).

## Success

1. No `operation_id: u64` or `attempt_id: u64` remains in either repository file, and neither
   repository's operation or attempt `id` is a bare `u64`.
2. `cargo check --workspace --all-targets` is clean; the existing voom-store, control-plane,
   worker-protocol, node-agent, api and cli tests pass without changing their expectations.
3. `just ci` is green.

## Validation

- Type change: `task-test-not-applicable` -- behaviour-free; the compiler plus the existing
  repository and control-plane tests, including the CLI snapshot for
  `artifact_abandon_extraction_group`, observe it.
- Wire stability: `focused-test` `cargo nextest run -p voom-worker-protocol -p voom-cli`.
