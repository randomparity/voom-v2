# One source for the staging location

Issue: #618. Governing record: [ADR 0097](../../adr/0097-pre-promotion-addresses-contained-by-their-own-root.md).

## Problem

Two settings named the staging location of a `voom compliance execute` run. The owner node
wrote staged results under the library root's saved `default_staging_root_id`. The coordinator
delivered and reclaimed files by matching recorded paths against `--staging-root`. When the two
differed, a run succeeded but left its results in staging and never reclaimed intermediates.

## Decision

- `compliance execute --staging-root` and the per-family staging and target overrides in
  `ComplianceExecutionOptions` are removed. `output_dir` is the only path option left.
- The coordinator no longer needs to be told the staging root. A staged result's recorded path is
  `<staging root>/.committed/<family>/<rest>`, where the family is `transcode`, `remux` or
  `audio`. The working directory is read from that path, so results from roots with different
  staging defaults are each delivered correctly in one run.
- A recorded path without that shape is not a staged result and is left alone. Neither is a
  result whose commit record says it was already placed: an output folder may have such a name too.
- Delivery still reads the output root from the root the staged file is on, so every staging root
  needs a default output root that contains `--output-dir`.
- Without `--output-dir` nothing is delivered or reclaimed, and the final result of each file
  that finished without a blocked or failed phase is logged as a warning. The command result does
  not list them.
- The coordinator still moves files itself; this change gives it no new filesystem access.

Moving delivery to the owner node and validating root defaults (#616) are not part of this change.

## Alternatives

- **Keep the option and reject a mismatch.** judgment: two settings for one fact, one of which
  can only be right or refused.
- **Resolve the saved default again at delivery time.** judgment: the default can change during a
  run; the recorded path cannot disagree with where the file was written.

## Failure model

- **Actors and deployments:** a local operator, scripts and CI running the CLI on a host that can
  reach both the staging and output directories.
- **Invariants:** source files are never moved or deleted; delivery never overwrites; only results
  inside a `.committed/<family>` folder that are not already placed are delivered or reclaimed.
- **Accepted:** a script still passing `--staging-root` fails with `BAD_ARGS` before any work
  starts. The product is pre-release and every in-repository caller is updated here.
- **Covered elsewhere:** containment of staged paths in their registered root (ADR 0097); unusable
  root defaults (#616).

## Validation

- Unit: the working directory is found for each family and refused for other paths; two results in
  different staging roots are both delivered with one sidecar layout; a placed result under an
  output folder named `.committed/<family>` is neither moved nor reclaimed; no output directory leaves results staged with a
  warning.
- End to end: the two-phase, operator-execution and published-grammar flows run without the option.
