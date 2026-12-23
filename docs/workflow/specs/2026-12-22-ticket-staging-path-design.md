# A staging path of its own for every workflow ticket (#1198)

## Problem

A planned output is named `<branch-id>/<file-name>`, and every policy ticket has the branch ID
`root`. Two files named `clip.mp4` in different folders both plan `root/clip.remux.mkv`. The owner
agent clears a planned path before it writes, so with `max_parallel_jobs` above 1 one ticket
deletes or replaces the other's output and one file fails. Expansion children have the same
problem across jobs.

## Scope

A planned output becomes `<workflow-id>/<node-id>/<branch-id>/<file-name>`. The workflow ID
already names the job, and for policy runs the file and phase; the node ID names the step. All
three are known before the ticket row exists. The locator is stored in the ticket payload, so
retries of one ticket reuse it and still clear their own leftovers.

One helper in `plan/binding.rs` builds the directory. `tickets.rs` and `expansion.rs` call it, and
the envelope functions take the directory in place of the branch ID. A backup of a staged output
uses the backup ticket's own directory. A child still reads its parent's recorded locator, so
tickets created before this change keep working. No ADR, migration or protocol change is needed.

One reader is not opaque to the layout. Extract audio builds its committed target from the
locator, and hashes that target into its operation key. It now uses only
`<branch-id>/<file-name>`, which gives the target and key it had before this change, so a later
job still finds an earlier job's operation.

The ticket ID was the alternative. It would need the payload rewritten after insertion.

### Failure model

- Actors and deployments: the control plane creating tickets, and one owner node agent per
  staging root running one or more jobs.
- Invariants at stake: a job never deletes or replaces another ticket's staged output.
- Accepted: two control-plane databases sharing one staging folder can still collide, because
  their job numbers overlap; that layout is not supported.
- Accepted: extracted audio from two same-named files still shares one committed target, as it
  did before.
- Covered elsewhere: library-file backups keep `v<file-version-id>/<file-name>`; other committed
  names carry a ticket ID or operation.

## Success

- Same-named files in one job, and in two jobs, get different staging paths.
- Two steps on one file get different staging paths.
- The same extraction in a later job keeps its operation key and committed target.
- The path keeps the output file name and stays inside the staging root.

## Validation

- Policy ticket paths: `focused-test` in `execution/executor/mod_test.rs`, two files in one job
  and one in a second job; red before the change because all three paths are equal.
- Expansion and backup child paths: `focused-test` in `plan/expansion_test.rs`, asserting the
  exact directory; red before the change.
- Path helpers: `focused-test` in `plan/binding_test.rs`.
- Extraction identity: `focused-test` in `artifact/publication/mod_test.rs`, one source planned
  in two jobs; red when the target keeps the job levels.
- End to end: rerun the two reproductions from the issue with four parallel jobs.
