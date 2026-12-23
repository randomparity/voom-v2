# Remove worker output from staging

Issue: #1227. Decision record: [ADR 0163](../../adr/0163-owner-node-removes-worker-staging-files.md).

## Problem

The worker's original output stays in staging after its commit, and so does the output of a failed
step. A long run fills the staging disk.

## Design

All changes are in the node agent. `media::remove_worker_outputs` decodes the step's media envelope,
resolves each planned output with the existing rooted-path resolver, which refuses symbolic links and
paths outside the root, and unlinks it. It covers `transcode_video`, `remux`, `transcode_audio` and
`extract_audio`; the output of `back_up_file` is the backup itself.

`run_lease` calls it at two points:

- After the control plane accepted the completion. For a workflow step that answer means every commit
  is recorded. Settling a lease therefore now returns whether the completion was accepted.
- When the step failed before a completion was sent, just before the failure is reported. The lease
  is still held, so no retry can be writing to the path.

A commit already flushes the new copy and its folder. It now also flushes the parent of each folder it
creates, and a matching target that an earlier attempt left.

## Failure model

- **Actors and deployments:** a local operator, and the node agent on the node that owns staging.
- **At stake:** the only copy of a result; library sources; delivered outputs; backups.
- **Accepted:**
  - A node agent that crashes between commit and removal, or while a step runs, leaves the file.
    Nothing removes it unless a retry plans the same path. The runbook tells the operator what to
    delete.
  - The output stays when the completion was rejected or interrupted, or the lease was lost, also
    when no commit had started: the agent cannot tell, and a commit may need the file. These files
    add up beyond the file window.
  - A stalled agent that lost its lease without noticing can remove the output of a retry, which then
    fails. Clearing residue before a step already has this window.
  - A worker that had not opened its output when its step was cancelled can still create it.
  - Power loss can lose the last database commits (`synchronous=NORMAL`). A step hit by that after
    its original was removed needs recovery; its committed copy is correct.
- **Covered elsewhere:** the add-only commit and its recovery (ADR 0074).

## Success

1. After an accepted completion, no planned output of the four listed operations is at its staging
   address.
2. The same holds for a step that failed before a completion was sent, and its failure reason is
   still recorded.
3. The output of a rejected, interrupted or fenced step, and a backup, are kept.
4. A missing file is not an error.
5. For files whose steps complete or fail normally, staging holds worker output only for running steps,
   so the file window bounds it.
6. The runbook says what is removed, what is kept, and what a killed run leaves.

## Validation

- Node agent unit tests, one per rule in Success 1 to 4, and one for a symbolic link.
- `scripts/owner-publication-regression.py` with a real control plane, node agent and workers:
  `chain` and `extract` leave no worker output; `abort` keeps it; the new `failure` mode runs one good
  file and one whose encoder is killed part way. A resume of these jobs still finds its committed
  results; it has no step left to run.
