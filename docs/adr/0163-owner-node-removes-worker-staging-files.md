# ADR 0163 — The owner node removes a worker's staging output when its step ends

## Status

Accepted (2026-12-23).

## Context

A worker writes its output into the staging root. The owner node commits it by copying it to a
second name, so the worker's original stays behind. Nothing removed it, nor the partial output of
a failed step (#1227). In a 48-file trial staging held 82 such files, about 76 GB.

ADR 0050 gives media bytes to the node that owns the storage, so the control plane cannot remove
them. The node agent resolves the paths and holds the lease of each step. The control plane
answers a workflow step's completion only after the commit of every output is recorded.

## Decision

1. The node agent removes the planned outputs of a `transcode_video`, `remux`, `transcode_audio` or
   `extract_audio` step once the control plane has accepted that step's completion.
2. When a step fails before a completion is sent, the agent removes the planned outputs first and
   reports the failure second, while it still holds the lease.
3. In every other case it keeps them: a rejected or interrupted completion, an unknown answer, or a
   lost lease. A commit may still need the bytes, or another lease may own the path.
4. A missing file counts as removed. Any other problem is logged as a warning and never changes the
   outcome of the step.

## Consequences

- Staging holds two copies of an output only while its commit runs.
- The partial output of a failed step is no longer there to inspect. The failure reason, with the
  FFmpeg message, stays in the database.
- A crash of the node agent between the recorded commit and the removal leaves the original behind.
  Nothing removes it later.
- After a power loss the database can lose its last commits. If one of them is a commit whose
  original was just removed, that step needs recovery although its committed copy is correct.

## Considered & rejected

- **The workflow coordinator removes them when a file's pipeline ends.** verified: ADR 0050 bars the
  control plane from removing media bytes, and `AGENTS.md` bars extending the transitional
  filesystem promotion it still owns.
- **Move the original instead of copying it.** judgment: a crash between move and record would leave
  recovery without the bytes it compares.
- **Remove a failed step's output after reporting the failure.** verified: the report makes the
  ticket eligible for a retry, and a video or remux retry plans the same path.
- **Fail the step when removal fails.** judgment: the result is already committed and correct.
