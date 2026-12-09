# Scan-session performance evidence

Issue [#471](https://github.com/randomparity/voom-v2/issues/471) owns this performance
policy. [#419](https://github.com/randomparity/voom-v2/issues/419) retains the functional
100,000-observation boundary. The [baseline](scan-session-performance-baseline.json)
records six Linux observations; it is descriptive evidence, with no numeric SLO or new
performance gate. The former 25-second cross-platform proposal is not adopted.

The two existing ignored `scan_session_scale` cases each prepare 100,000 live locations:

| Case | Ledger | Completion behavior |
|---|---|---|
| `empty_scan_reconciles_100k` | No batches or observations | Retires all 100,000 absent locations |
| `max_ledger_reconciles_100k` | 100,000 batches, one observation each | Preserves all 100,000 observed locations |

These are synthetic completion/reconciliation workloads. Direct SQL bulk loading and removal
of the parent-frontier validation trigger in the maximal-ledger fixture bypass ordinary API
ingestion. Completion includes the control plane's evidence publication, authority checks,
reconciliation, event/replay recording and transaction commit. This does not measure owner
filesystem discovery, media hashing/probing, or a full end-to-end scan.

`std::time::Instant` measures two phases separately. Fixture preparation begins before database
creation/migration, includes loading locations/ledger, requesting/starting the session, baseline
queries and input construction, and ends before the completion timer. Completion covers only
`complete_scan_session(input).await`; result unwrapping and every post-completion correctness
assertion occur afterwards. A `SCAN_SESSION_SCALE ` prefixed JSON record appears after those
assertions succeed. Its seconds fields are diagnostic values, with no timing assertions.
Libtest can prepend the test name on that line: locate `SCAN_SESSION_SCALE ` anywhere
on the line and decode the JSON suffix after the marker.

The procedure was frozen in the [reviewed design](workflow/specs/2026-11-29-scan-session-performance-design.md)
before capture. Precompile separately with the default debug/test profile:

```sh
cargo test -p voom-control-plane --test flows --no-run
```

Run three rounds, sequentially, empty case then maximal-ledger case, each in a separate process:

```sh
cargo test -p voom-control-plane --test flows scan_session_scale::empty_scan_reconciles_100k -- --ignored --exact --nocapture --test-threads=1
cargo test -p voom-control-plane --test flows scan_session_scale::max_ledger_reconciles_100k -- --ignored --exact --nocapture --test-threads=1
```

Cargo applies `.cargo/config.toml`'s forced repository-local `.test-tmp` root. Each test owns a
fresh temporary database and cleans it up. Compilation and test-process setup are outside the
reported phase timers. The baseline records source base plus the instrumented diagnostic's Git
blob, executable checksum/profile, toolchain, environment and all six raw records. There were
no warmup runs or discarded successful samples of the instrumented tests. The pre-change
correctness/red-validator run is separate evidence and contains no timing records.
After capture, justified `clippy::print_stdout` expectation attributes were added to the two
reporting tests. Removing only those attributes reconstructs the measured source blob; runtime
code is unchanged. The recorded executable checksum identifies the binary actually measured.

Each phase/case reports minimum, median, maximum and `(maximum - minimum) / median`.
The observed phase medians and ranges in seconds were:

| Case | Preparation median (min–max) | Completion median (min–max) | Completion range/median |
|---|---|---|---|
| Empty | 0.354463 (0.341910–0.364752) | 0.601892 (0.598008–0.605355) | 1.22% |
| Maximal ledger | 0.970410 (0.950293–0.997641) | 5.454013 (5.393877–5.456277) | 1.14% |

Three repetitions cannot estimate population tails or acceptable cross-platform variance.
Test processes are isolated; hardware, filesystem caches and host scheduling are shared.
The baseline includes observed host load averages before/after each process. macOS is unmeasured;
these values establish neither macOS performance nor a cross-platform or end-to-end guarantee.
A failed test, missing/malformed record, changed binary or incomplete sample set invalidates
capture: retain the failure and diagnose it before collecting a replacement series.

Reconsider a numeric budget after owners agree representative ingestion and full-scan workloads,
repeat measurements on supported deployment platforms/storage and intended runners, characterize
variance across independent runs, and select an explicit threshold with enforcement ownership
and failure behavior. This baseline supplies none of those broader guarantees.

`just scan-session-scale` retains both functional diagnostics. The existing scheduled/manual
`constrained-resources` workflow runs them in its baseline matrix cell under four CPUs/16 GiB;
its failures remain correctness/process failures and follow that workflow's notification path.
No workflow, resource provision, performance threshold, or timing gate is added here.
Production ingestion/discovery/hash/probe tuning stays with existing scan/media evidence owners;
publication/reuse/default tuning stays with separate adoption work; cap changes stay with #419;
new workflow/resource infrastructure stays with the existing constrained resources lane.
