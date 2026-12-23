# Scan-session performance evidence (#471)

## Problem
The functional 100,000-observation boundary does not establish a wall-clock budget.
Bulk SQL fixtures exercise completion/reconciliation, excluding ingestion/discovery/hash/probe.

## Scope
Extend `crates/voom-control-plane/tests/scan_session_scale.rs` with monotonic
`std::time::Instant` measurements: fixture preparation starts before `scale_fixture`;
completion starts immediately before `complete_scan_session` and ends after its await.
Construct the completion input before that boundary. Emit one prefixed JSON record per
successful case after its existing correctness assertions. Include case, location,
batch/observation counts, preparation seconds, and completion seconds. Keep assertions
and ignored-test selection intact. No production ownership transition is needed.
Add `docs/scan-session-performance.md` and its public-safe JSON baseline.

Freeze this procedure before capture: compile the integration test once in the default
debug profile; run three rounds sequentially, each empty case then maximal-ledger case,
each via `cargo test -p voom-control-plane --test scan_session_scale <case>`
with `-- --ignored --exact --nocapture --test-threads=1` (Cargo applies pinned TMPDIR).
Each run uses a fresh repository-local temporary SQLite database. No warmup or discarded
successes. Setup/compilation and post-completion correctness checks are outside completion
timing; fixture preparation includes initialization, bulk loads, session start and baseline
queries. Preserve six raw records, source commit plus diagnostic content hash, invocation,
versions, Linux architecture/CPU/RAM/storage context, constraints and date. Report per-case
min/median/max and range/median for both phases; three observations describe dispersion,
not population percentiles. Record failures and stop capture for diagnosis.

Recommend no numeric SLO or new gate from one host and six samples; record macOS as
unmeasured. Reconsider with representative ingestion/full-scan workloads, supported-host
repetitions, stable variance and an agreed runner, owner, threshold and failure policy.
Retain existing scheduled constrained diagnostics. No 25-second budget.
Exclusions/owners: ingestion/discovery/hash/probe tuning → existing scan/media evidence
owners; publication/reuse/default tuning → separate adoption work; cap change → #419;
new workflow/resource infrastructure → existing constrained resources lane.

### Failure model

Serves developers measuring these two synthetic SQLite cases on the available Linux host.
Protect correctness, phase boundaries and public-safe evidence. Accept host scheduling,
filesystem/cache and small-sample variance as recorded limitations, without timing assertions.
Missing/malformed records or failed correctness checks invalidate capture; diagnose first.
Production ingestion, cross-platform guarantees and infrastructure belong to excluded owners.

## Success
Six real phase-separated observations and reproducible dispersion support a bounded policy.
All original correctness assertions remain. No new dependency, gate, cap, or public interface.

## Validation
- Mode: focused-test. Diagnostic record shape/phase boundary and preserved outcomes: run
  each named scale case using the frozen command; before instrumentation it emits no record
  (red); afterwards parse its prefixed JSON and require the documented keys/counts, finite
  nonnegative seconds and successful exit. Source review traces phase fields to timer
  boundaries in both cases, excluding assertions. No elapsed-time thresholds.
- Mode: focused-test. Baseline structure/arithmetic: Python stdlib parses six raw records,
  checks case/repetition completeness and recomputes summaries; remove one sample to observe
  rejection, restore it, then require success. Validate diagnostic source hash provenance.
- Mode: task-test-not-applicable. Policy prose expresses bounded judgment without an
  executable consumer; review claims against source and observations, not wording snapshots.
- Run repository source guards, focused tests, lint and mandatory hooks; final `just ci`.
