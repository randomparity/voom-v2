# Shared media snapshot row decoding

## Problem

Two readers duplicate the same five-column MediaSnapshot mapping.

## Scope

Refs #1142. Identity owns one crate-visible five-column MediaSnapshot decoder;
scan candidates delegates to it. Preserve both callers' SQL, numeric diagnostic
contexts, and failure ordering. A small explicit decoding profile retains identity's
JSON-first and scan's conversions-first behavior. Remove the scan duplicate.
PolicyMediaSnapshotInput in policy_inputs.rs is a distinct projection, excluded by
operator approval; owner: none, issue remains open. No schema or public API change.

Keep decoding in identity/snapshots.rs and expose it inside the crate through
identity's exports. Select one of two explicit caller profiles; each supplies
its original numeric context and payload parsing position. Extract the five raw
columns once, then perform the checked typed conversions and timestamp parsing
once. Parse JSON before conversions for identity and after them for scan.
Keep active snapshot alias decoding outside this five-column consolidation.
Reusing the current identity function unchanged would alter scan diagnostics;
keeping two mappers would leave the actual duplication.

### Failure model

- Actors and deployments: local CLI and control-plane callers reading SQLite, plus CI.
- Invariants and assets at stake: typed IDs, complete decoded values, stable corruption diagnostics.
- Accepted failure classes: corrupt persisted rows still return Database; no repair is attempted.
- Covered elsewhere: policy projection decoding remains with policy_inputs.rs; general guards: just ci.

## Success

- Both five-column paths share extraction and MediaSnapshot construction.
- Valid values, absent workers, and arbitrary JSON values decode unchanged.
- Negative IDs, invalid timestamps, malformed JSON and row type errors retain
  their existing contexts and precedence, including simultaneous corruption.
- SQL text, selection behavior and the distinct policy projection stay unchanged.

## Validation

- focused-test: synthetic SQLite rows exercise both profiles, worker Some/None,
  JSON values, negative IDs, bad timestamps, malformed JSON, type errors and
  combined corruptions; assertions include exact stable context fragments.
- focused-test: a structural observation confirms scan calls the shared mapper
  and has no duplicate five-column mapper. Prove it red before wiring.
- focused-test: existing identity get/list and policy latest snapshot repository
  tests verify both real SQL paths and empty/missing/latest selection.
- task-test-not-applicable: SQL and excluded projection preservation are verified
  by exact diff inspection; unchanged SQL has no new runtime behavior to induce.
- Integration: cargo test -p voom-store --lib; just fmt-check; just lint; just ci.
