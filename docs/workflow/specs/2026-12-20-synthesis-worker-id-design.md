# Typed synthesis dispatch worker identity (#1144)

## Problem and scope

Synthesis attempt input and output projections expose worker identity as `u64`,
allowing accidental swaps with unrelated identifiers. Extract attempts already use
`WorkerId`. Issue #1144 authorizes replacing both synthesis fields and updating
callers, with no SQL, schema, wire, or diagnostic change.

## Design

Change `NewAudioSynthesisDispatchAttempt.worker_id` and
`AudioSynthesisDispatchAttempt.worker_id` to `WorkerId`. Unwrap only inside the
existing checked SQLite bind and wrap the existing checked row decoder's result.
Preserve its context strings, including the bind diagnostic's original field name.
Publication supplies `worker.id` directly; publication and reuse compare typed IDs.
No compatibility bridge is needed for this pre-release internal Rust API.

Store continues to own persistence validation; control-plane continues to own
publication orchestration. No ownership transition, dependency, ADR, or migration
is required. Keeping primitives would fail the requested compile-time guarantee;
adding a conversion layer would duplicate the existing boundary helpers.

## Failure model

1. Actors and deployments: repository callers and publication/reuse orchestration
   in local Rust builds and CI, backed by SQLite.
2. Invariants and assets: worker IDs remain typed until the SQL boundary; checked
   conversion rejects values above SQLite's signed range and negative stored IDs;
   unchanged diagnostics, SQL, and wire representation preserve existing contracts.
3. Accepted failure classes: this does not make `WorkerId` validate existence or
   positivity; existing validation and database constraints retain that policy.
4. Covered elsewhere: SQLite referential integrity and claim/generation fencing
   remain owned by existing repository tests; workspace compiler checks callers.

## Verification

Add a typed dispatch round-trip test which uses `WorkerId` in input and a typed
output assertion; compile failure against old fields is the structural red proof.
Cover `u64::MAX` bind rejection and negative stored worker IDs with contextual
DB errors. Test the existing status vocabulary and claim/generation fencing.
Run focused store synthesis tests, publication/reuse tests, formatting and lint,
commit hooks, then `just ci` before push. No live external deployment is required:
this changes Rust identity types while retaining SQL and wire behavior.

## Authority

Source: #1144 Expected and Proposed approach. Exclusions: empty, narrowed from
issue: none. Operator approval: 2026-12-20 03:31 UTC, “Approve all ten as shown”.
Campaign identity: 67c501ca05-7e3401dc-3e6c-4a17-899f-5e05846628ac.
