# ADR 0174 — A video step can keep the original

## Status

Accepted (2026-12-24). First part of the
[design for quality targets](../workflow/specs/2026-12-24-quality-targets-design.md).

## Context

A quality target can end without a file worth having: the new file is too large, or it does not
reach the wanted quality. The original must then stay, and that is not an error. Until now each
finished video step had to deliver a file, so such an end could only be reported as a failure.

The same test would also run again in every later run and end the same way, after hours of encoding.

## Decision

1. The result of a video step is one of two: `transcoded`, with the new file as before, or
   `original_kept`, with the reason and the numbers it was decided on, and without a file. The worker
   protocol becomes version 12.
2. The node agent and the control plane accept a missing output for this result of a video step
   only. They still check that the source is unchanged. Nothing is published, and no record of an
   encode is needed, because nothing changed.
3. The phase of the file ends as `skipped`. Later phases go on with the original, and the run ends
   as successful.
4. The control plane stores the kept original with the file version and the video settings as the
   policy states them, in the table `kept_originals`. The name of a profile is not part of the
   settings, and neither is what VOOM decided for the one file, such as the pixel format.
5. Before planning, the control plane looks up what was kept. A video step that would repeat it is
   not planned, and its reason names the date and the numbers. A new file version, another setting
   or another container is tested again. A change elsewhere in the policy is not a reason.
6. `voom compliance execute --retest` ignores what was kept before.
7. `voom file explain` shows the reason and the numbers with the work that ended this way.

## Consequences

- Control plane, node agents and workers are upgraded together, as for every protocol version.
- An upgrade of the encoder does not lead to a new test by itself. `--retest` does.
- `--retest` applies to all files of the run.
- When a later phase changes the file, for example its audio, the file has a new version. The next
  run tests its video once more.
- No worker reports `original_kept` yet. The size limit, which is built next, is the first to use it.

## Considered & rejected

- **Report it as a failure with its own class.** judgment: a run over a library would end with an
  error for a file that was handled as the policy asks, and `resume` would treat it as failed.
- **Publish the original as the result.** judgment: it copies a whole file to record that nothing
  changed, and gives the file a new version that was not made.
- **Remember it for the whole policy version.** judgment: a change of an audio rule would encode
  every kept video again.
- **Look at the stored results of old steps instead of a table.** judgment: the settings would have to
  be read from the decisions of every earlier job of each file before each phase.
