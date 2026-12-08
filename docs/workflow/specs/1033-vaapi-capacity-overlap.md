# VAAPI capacity probe proves session overlap (#1033, debt 0002)

## Problem and authority

`prove_vaapi_capacity` spawns `max_sessions` one-frame encodes and reaps each in turn, so a
slow spawn path can pass after only sequential encodes. Issue #1033 requires an all-live proof
mirroring the VideoToolbox capacity proof, deterministic fake-ffmpeg tests, and resolution of
`docs/debt/0002`. Real-hardware confirmation is a maintainer step (excluded). Frozen authority:
issue #1033 WORK:SCOPE token `q1033-1f71959e`. No ADR: this implements ADR 0052 §6/§7 as written.

## Design

Capacity children become long-running: `-re` over `testsrc=size=256x256:rate=30`, `-t` set to the
capacity clock in whole seconds plus one, encoded with the same `hevc_vaapi` arguments as the
single-frame probe, `-progress <file>` and `-f null -`. Stdout is discarded and stderr goes to a
per-session log file (no pipe to drain).

The probe polls until a single observation satisfies: every session's progress file reports
`frame=N` with N > 0 (first-output evidence), and, checked after that evidence is read, every child
is still running. Evidence read first and liveness checked second makes the observation sound: a
process that is running now was running at every earlier instant, so all sessions were live
together. The VideoToolbox order (liveness then evidence) can accept a child that exits between the
two reads.

Release: on success or failure the probe kills and reaps every child. A child that exits at any
point before the proof is a failure naming the session (1-based, "session K of N"), its exit status
and its stderr log. Sessions without evidence when the capacity clock expires are named together.
Both messages are wrapped by the existing `capacity_probe_error`, which keeps the ADR 0052 §6
"cannot be attributed" wording. `progress_reports_frame` moves from `videotoolbox.rs` to
`preflight/process.rs` so both backends share it.

The readiness deadline and the per-session `-t` bound are the only clocks; polling sleeps 10 ms.

## Failure model

- Child exits (any status) before the observation: fail, session named, log included.
- Child never reports a frame before `capacity_clock`: fail, sessions named, "exceeded".
- Spawn or log-file creation fails: kill and reap spawned siblings, fail with the error.
- Hung child: bounded by the clock; killed by the release step. No orphan outlives the probe.
- Progress file absent/partial: treated as no evidence yet.
- Residual: a device that sustains first frames but degrades later still passes; unchanged.

## Test strategy

Scripted fake `ffmpeg` children keyed off the `-progress` path. No test asserts on elapsed time
being short or long; outcomes are decided by evidence and process state, not scheduling:

1. all overlap: every child writes `frame=1` then blocks (`exec sleep`); probe passes.
2. exits before the others are live: session 1 writes `frame=1` then exits; session 2 writes its
   frame only after session 1's pid is gone (reaped by the probe), so no instant has both live;
   probe fails naming the exited session.
3. never live: session 2 never writes progress; short clock expires; message names session 2.
4. existing failure/expiry tests adapted to the new child contract.

## Success

The three scenarios behave as above, existing VAAPI tests pass, debt 0002 carries a resolved
banner, and the runbook states what the probe now proves.
