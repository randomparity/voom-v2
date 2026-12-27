# ADR 0009 — Resume opens a new job and reconciles against the prior job's per-(file, phase) rows

- Status: Accepted
- Date: 2026-05-30
- Issue: #165 (Sprint 16 §6/§8)
- Related: ADR-0007 (phase-barrier coordinator owns one job), ADR-0006 (workflow-summary schema), ADR-0008 (per-phase report regenerated against refreshed facts)

## Context

The phase-barrier coordinator (`crates/voom-control-plane/src/workflow/coordinator.rs`,
ADR-0007) drives the workflow executor one phase at a time across a multi-file
input set, committing each file's phase artifact inline and persisting a durable
per-`(file, phase)` summary row as it goes. The barrier is **not** transactional:
a whole-job failure mid-barrier leaves some files advanced past phase *k* and
others not (spec §3, §6). `finalize_failed_phase` (ADR-0007, shipped in #162)
already backfills a `Committed` row for every file that committed inline before
the failure, so the durable summary records which files advanced even on a
terminally failed job.

Issue #165 adds the **resume** half of that contract (spec §8): after a crash or
a failed job, re-running the policy against the same input set must

1. never re-mutate a file already advanced past a phase (skip fully-recorded
   `(file, phase)` pairs), and
2. re-enter, for each file, the first phase whose artifact is not yet committed
   for that file.

Three decisions the spec and ADR-0007 leave open:

1. **Job ownership on resume.** ADR-0007 keys all three summary grains to a
   single `job_id` and `jobs` is a strict `Open → {Succeeded, Failed, Cancelled}`
   state machine (`crates/voom-store/src/repo/jobs.rs`, `transition_open_to`):
   terminal states are terminal, with no `Failed → Open` transition. So a resumed
   run cannot continue *inside* the failed job. Does resume reopen the prior job,
   reuse its id, or open a fresh job?
2. **How a resumed run learns which `(file, phase)` pairs are done.** A current
   plan describes required work from current facts; it is not durable evidence
   that a prior phase committed. Replanning alone is therefore not a safe
   idempotency signal, even though supported produced containers canonicalize
   and may now replan as no-ops. A recorded-phase check is required.
3. **Unsupported `on_error`.** Non-default `CompiledPhase.on_error`
   (`continue`/`skip`) is out of scope this sprint (spec §6, §11); it must not
   silently regress into partial honoring.

## Decision

**Resume opens a new job and treats the prior job's per-`(file, phase)` rows as a
read-only reconciliation source addressed by an explicit `prior_job_id`.**

- A new crate-public entry point
  `ControlPlane::resume_phase_barrier(prior_job_id, policy_version_id, input_set_id, options)`
  (plus a `_with_runtimes` variant for tests, mirroring `run_phase_barrier`)
  opens a fresh `synthetic.workflow` job and drives the same phase loop. The
  prior job stays `Failed` as the durable record of the failed attempt; the new
  job owns the rows the resumed run writes. The caller already holds
  `prior_job_id` from the failed run's `CoordinatorError.partial.job_id` /
  `CoordinatorOutcome.job_id`, so no job lookup table is introduced (consistent
  with ADR-0007's "no new tables"). Resume **verifies `prior_job_id` exists**
  (a `synthetic.workflow` job) and rejects a non-existent id with
  `VoomError::NotFound` before opening the job. It deliberately does **not**
  require the prior job to be terminal: a crash — the primary resume trigger
  (spec §8) — leaves the job stuck `Open` because the process died before
  `fail_job`. Resume therefore assumes a **single writer** (the caller guarantees
  the prior run is no longer executing); automated liveness detection and
  recovery are deferred (Sprint 16 §11).

- **Reconciliation reads `file_phases_for_job(prior_job_id)`, grouped by
  `branch_id`** (the same path-stem identity the fresh run derives, so prior rows
  match current files). For each active file:
  - A prior row with outcome `Blocked` makes the file **terminal**: the
    abort-for-file already fired (spec §8), so resume excludes the file entirely
    — it is neither re-planned nor revived.
  - `resume_ordinal` is the file's **highest recorded phase ordinal + 1** (or `0`
    with no rows). Within a single job a file's rows are a contiguous range
    `[r, m]` starting at that run's resume point, so after a prior resume the rows
    are a *tail*, not a prefix from 0; "highest + 1" reads the tail correctly
    where "smallest missing ordinal" would wrongly return 0 and re-enter an
    already-passed phase. Phases at or below `m` are recorded and **never
    re-run**; the committed artifact (chain tip) is the active version the next
    phase plans against.
  - A file with `resume_ordinal ≥ phase_count` has nothing to resume and is
    dropped.

- **Backfill on resume (the consistency guard).** Before a file re-enters at
  `resume_ordinal`, compare its current chain tip (`active_version_with_snapshot`)
  against `recorded_tip` = the produced version of its highest `Committed` prior
  row, or — when the file has **no** `Committed` row — its **input-set starting
  version**. If the tip advanced past `recorded_tip`, a phase committed inline
  without a row (a crash between the inline commit and the row write, or a
  stale/wrong `prior_job_id`). The coordinator backfills a `Committed` row at
  `resume_ordinal` by re-probing the already-committed tip and advances
  `resume_ordinal` by one — **no re-mutation, no dispatch**. The phase loop runs
  every entering file's inline commit in `dispatch_phase` and then writes all
  their rows in `finalize_phase` before advancing, so per file the rows form a
  contiguous prefix `[0, m)` and at most the boundary row `m = resume_ordinal`
  can be lost; the backfilled artifact is unambiguously that phase's product.
  Defaulting `recorded_tip` to the starting version means this one guard also
  protects a file with zero prior rows whose tip already advanced: it is
  backfilled, never re-planned from scratch against its own product. The
  backfilled row carries empty `ticket_ids`: the crashed phase's ticket linkage
  is not reconstructed, and the committed artifact plus its reprobe snapshot are
  the durable evidence.

- **Heterogeneous per-file start.** The phase loop carries a per-file
  `resume_ordinal` (`0` for a fresh run, so `run_phase_barrier` is byte-for-byte
  unchanged). At phase `p`, only files with `resume_ordinal <= p` enter the
  draft, are planned, dispatched, and finalized; files not yet at their resume
  phase pass through untouched (no row, no plan) and rejoin at their own
  `resume_ordinal`. The loop still walks `phase_order` once, top to bottom, and
  stops when no files remain.

- **`on_error` rejected at resolve time.** After the policy compiles and **before
  the job opens**, both `run_phase_barrier` and `resume_phase_barrier` reject any
  phase in `phase_order` whose `CompiledPhase.on_error` is `Some(Continue)` or
  `Some(Skip)` with `VoomError::PolicyValidationError` (code
  `POLICY_VALIDATION_ERROR`) naming the phase and strategy. `None` and
  `Some(Abort)` are the default (whole-job abort on in-phase ticket failure,
  unchanged from Sprints 12–15) and are accepted.

## Consequences

- A resumed run's durable summary (the new job) records only the phases it
  actually runs; the prior job retains the earlier phases. The full per-`(file,
  phase)` history therefore spans two jobs after a resume. This is the cost of
  the terminal `jobs` state machine; it keeps job lifecycle and ADR-0007's
  single-job-per-run invariant intact (each *run* still owns exactly one job).
  A phase whose resumed entering set is a strict subset of the run's files
  regenerates its report from the entering files only (as ADR-0008 already does
  for the fresh run); stitching the prior and resumed jobs' per-phase reports
  into one cross-job participant view is out of scope.
- Idempotency rests on two facts, not on replanning: (a) fully-recorded `(file,
  phase)` pairs are skipped by the recorded-row check, and (b) committed
  artifacts are append-only and are the active version the next phase plans
  against. Canonical container facts improve convergent planning, but recorded
  phase rows remain the authority for whether resume may re-enter a phase.
- The backfill path reuses the same re-probe (`active_version_with_snapshot` +
  `ProducedRefs::resolve`) the failure path uses, so resume adds no second probe
  or commit path (spec §2/§6).
- Rejecting `on_error` at resolve time means a policy that declares
  `continue`/`skip` fails fast with an inspectable diagnostic and never opens a
  job — the limitation cannot silently regress into partial honoring.

## Considered & rejected

- **Reopen the failed job (`Failed → Open`) and continue under its id.** Rejected:
  it requires a new `jobs` state transition that violates the terminal-state
  invariant, and a successfully-resumed run would have to leave the job in
  `Succeeded` after it was `Failed`, erasing the record of the original failure.
  ADR-0007 explicitly rejected adding job-lifecycle concepts.
- **Require the prior job to be in a terminal state before resuming.** Rejected:
  a crash — the primary resume trigger — kills the process before `fail_job`, so
  the job is stuck `Open`, not terminal; a terminal precondition would reject the
  exact case spec §8 targets. Reliably distinguishing a crashed `Open` job from a
  still-running one needs liveness/lease detection, which is deferred (§11). This
  sprint resume verifies the job *exists* and assumes a single writer.
- **Auto-discover the resumable job from `(policy_version, input_set)`.** Rejected:
  `jobs` rows do not store the policy/input identity, and ADR-0006/0007 rejected
  adding tables or columns for it. An explicit `prior_job_id` (which the caller
  already has) needs no new schema and is agent-native.
- **Compute `resume_ordinal` as the smallest phase ordinal with no prior row.**
  Rejected: a resumed prior job records a file's rows as the contiguous *tail*
  `[r, m]` (`r > 0`), not a prefix from 0, so "smallest missing" returns 0 for
  such a job and re-enters phases the file already passed — re-mutating a
  container phase under chained resume. "Highest recorded + 1" reads the tail
  correctly when the caller passes the **most-recently-failed** job id (which
  holds each file's contiguous tail); the single-commit consistency-backfill then
  covers only the within-that-job crash gap. Passing an *older* job in a resume
  chain hides multiple sibling commits the single backfill cannot absorb and is a
  caller-contract violation; cross-job per-file cursors that would make any job in
  the chain safe are deferred (§11).
- **Rely on replanning seeing a no-op for already-advanced files.** Rejected:
  supported containers now converge to canonical no-ops, but that verdict is
  not durable proof that a particular phase committed and does not cover every
  operation. Recorded phase rows are the idempotency authority required by
  spec §8.
- **Re-derive the backfilled row's `ticket_ids` by replanning the missing phase
  to recover its node id and querying the prior job's tickets.** Rejected: it
  couples a new job's row to the prior job's tickets and adds a replan whose only
  purpose is label recovery; the committed artifact and reprobe snapshot are the
  durable evidence, and empty `ticket_ids` on a backfilled row is an honest record.
- **Treat non-default `on_error` as a documented no-op instead of rejecting.**
  Rejected: a no-op is indistinguishable at runtime from "handled", so a future
  regression that half-implements `continue` would pass silently. A hard reject
  at resolve time is the testable guard the spec asks for.

## Later decision (2026-12-26, #1313)

A file that a failed step blocked is no longer left out of a resume. The causes of such failures
often pass, such as a lost network share or a missing worker, and without this the file could only be
tried again in a new run over the whole input set.

- The last row of such a file is `Blocked` and lists a failed ticket. The file enters the new job at
  the phase of that row, as if the phase had not begun: all steps of this phase are planned again.
  The rows of earlier phases are carried forward as before.
- The failed row stays in the prior job only. If the step fails again, the new job records and
  reports it. If it succeeds, the new job has no failure.
- A `Blocked` row without a failed ticket comes from the planner. That file stays terminal.
- A phase that made a new version of the file is finished only if all its steps succeeded. If one
  failed, or had not ended when the run stopped, the resume leaves this file out: a second try would
  start with the new version, and could end without delivering it. The file stays `Blocked` and
  terminal in the new job and in every later resume. The other files go on, and the run ends with an
  error that names the file, unless something else fails.
- The same rule holds for a successful verification. As it makes no new version, the resume begins
  that phase again.

## Later decision: the prior job ends (2026-12-27, #1339)

An interrupted job stayed `Open` after its resume. Its ready steps could still be leased and ran
beside the new job, and its files counted as being worked on. The transaction that opens the new job
now cancels the prior one if it is still open. The event names the new job. A resume that is refused
before that leaves the prior job as it is. A job that already ended keeps its state.

This also stops a prior run that still executes, at its next look at the job, but it is not a fence:
that run can still commit a result while the new one starts, and a node finishes a step that it
already has (ADR 0046). The single-writer rule stays. Only the job that is resumed ends. If its
resume was interrupted as well, the newest job is the one to resume.

## Later decision: a lost result is named by each resume (2026-12-27, #1340)

A resume leaves a file out when a scan found its result gone. It carried the file on as finished, so
the next resume succeeded without a word about it, although the file was never converted.

- The resume puts `next_phase_ordinal` of such a file back to 0 in its terminal progress row, while
  its phase rows go further. No other row looks like this, so no new column is needed.
- Every later resume leaves a file with this mark out again and ends with the error that names it,
  also if the result is there again: its phases are recorded as done, so nothing would deliver it.
- Only a new run works on the file again.
- A file that was finished before its result was removed stays finished and is not named.
- The error names every file that was left out, not only the first one. The progress counts of the
  job show a file with the mark as failed.
- If the new version of a half-done file (#1313) is gone, the file is back at the start of that phase,
  so the resume begins the phase again. This holds for each `Blocked` row that lists steps, also if
  none of them failed. The planner blocks a file only before it has steps.
- A job that was resumed before this change has no mark. Its lost files need a new run.

## Later decision: a file that another job converted is left out (2026-12-27, #1341)

A resume was refused as a whole when a new run had converted one of its files in the meantime, so the
other files of the interrupted job could not be finished.

- The resume leaves such a file out, names the other job and goes on with the other files. It is
  marked like a lost result, so later resumes name it too, and only a new run works on it again.
- If the other job finished the file for the same policy version, it gets the same
  mark, but no message, and does not make the resume fail. After a large new run, the error would
  otherwise name each file of the library. A later resume names it if that result is gone again.
- The proof is a committed phase row of another job for the present version, which must be newer than
  the result of the resumed job. If the ticket of such a row belongs to the resumed job itself, a
  resume copied the row, and it does not count.
- A version without such proof still makes the resume fail, for example if the other job stopped
  before it recorded the phase.
- A file that the resumed job had finished stays finished and is not named.
