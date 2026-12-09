# Audio operation shared claim/attempt module (#1049)

## Problem

`audio_extract_operations.rs` and `audio_synthesis_operations.rs` each define the same
claim struct (`NewAudioExtractClaim` / `NewAudioSynthesisClaim`, identical fields), the same
four-state dispatch-attempt status enum with a `parse` that differs only in its table name,
and the same checked helpers: 29 `u64_from_i64(row.try_get(..)..)` row decodes (15 extract,
14 synthesis), `optional_u64`/`optional_id`, and 24 lease-id bind conversions wrapped in
`concat!(module_path!(), stringify!(..))` contexts. Fixes must be applied twice.

## Scope

Current owner: each repo module. Intended owner: new sibling
`crates/voom-store/src/repo/media/audio_operation_shared.rs` (private `mod` in `media/mod.rs`;
`pub` types reached through the aliases, `pub(super)` helpers). Per-operation SQL, schema, transactions, error variants,
and failure ordering stay in the two repo modules.

- `NewAudioOperationClaim` and `AudioDispatchAttemptStatus` (with `as_str`,
  `parse(column_label, value)`) are defined once. Each repo module keeps its public name as
  a `pub type` alias (`NewAudioExtractClaim`, `AudioSynthesisDispatchAttemptStatus`, ...).
  Callers in `voom-control-plane` compile unchanged; the aliases are the retained
  compatibility path, protecting the public `voom_store::repo::media::*` paths (criterion 2).
- Shared row helpers: `row_u64`, `row_u32`, `optional_row_u64`, `lease_id_param`. They take the
  repo's `fn(sqlx::Error) -> VoomError` mapper and a `table.column` label. They return
  primitives only; typed IDs (`AudioExtractOperationId`, `AudioSynthesisOperationId`,
  attempt IDs, `WorkerId`, `LeaseId`) are constructed by the caller at the decode site.
  No intermediate struct flattens IDs.
- The remaining ~65 non-lease `i64_from_u64(.., concat!(..stringify!..))` bind conversions
  stay as they are; no generic bind helper is added. `as_str` is public on the shared enum
  (it exists on synthesis today); the extract alias gains it as additive surface.
- The abort-membership check and `require_unreserved_targets` in the extract repo hold the
  operation id as `AudioExtractOperationId` instead of bare `u64` (criterion 4).
- Obsolete paths removed: both private `parse` for the attempt status; synthesis `optional_u64` is a
  one-line wrapper over the shared helper, the 29 row-decode and 24 lease-bind `stringify!` context blocks. Deliberately unchanged: claim validation
  (`is_empty` vs `trim`, different messages), all SQL, `worker_id` typing (excluded).
- Exclusion: synthesis attempt `worker_id` -> `WorkerId` (parent #1020).

### Failure model

- Actors: operators and CI running the control plane against a local SQLite store.
- Invariants: claim compare-and-set and failure ordering; corrupt rows stay `Database` errors,
  never domain absence (AGENTS.md refactoring guardrails).
- Accepted: the context string of checked-conversion `Database` errors (row decode and lease
  bind, only on out-of-range ids) changes to a `table.column` or fixed label; no test pins it; variant and trigger are unchanged.
- Covered elsewhere: concurrent migration of control-plane callers (#1046); worker_id typing (#1020).

## Success

1. Each shared type and helper has exactly one definition; both repos use it.
2. `voom_store` public names `NewAudioExtractClaim`, `NewAudioSynthesisClaim`,
   `AudioExtractDispatchAttemptStatus`, `AudioSynthesisDispatchAttemptStatus` still resolve.
3. SQL text, error variants and statement order of both repos are unchanged.
4. Existing store and control-plane audio tests pass without edits to their assertions;
   `just ci` is green.

## Validation

- Attempt-status vocab and `parse` rejection of an unknown value, per table label:
  `focused-test` in `audio_operation_shared_test.rs`.
- Row helpers (`row_u64` negative value is `Database`; `optional_row_u64` NULL/negative):
  `focused-test` in the same file.
- Alias paths and unchanged repo behavior: `focused-test` existing
  `audio_extract_operations_test.rs`, `audio_synthesis_operations_test.rs` (green unchanged).
- Bare-u64 locals typed: `task-test-not-applicable` — compile-time type change on private
  locals; covered by existing abort-membership tests compiling and passing.
