# ADR 0176 — Find the encoder setting for a wanted quality

## Status

Accepted (2026-12-24). Third part of the
[design for quality targets](../workflow/specs/2026-12-24-quality-targets-design.md). It changes what
[ADR 0167](0167-record-every-tool-run.md) records, for the test encodes of a target only.

## Context

A policy states one encoder number for all files, but the same number gives a different quality for
each file. Nothing measured a result. The design has the measurements this decision rests on.

## Decision

1. A policy with its video settings inline can state a `quality_target` in place of `crf`, `cq`, `qp`
   or `bitrate_kbps`: a metric (`vmaf` or `xpsnr`), the average score, and optionally the score that
   95 % of all 4-second scenes must reach. `on_conflict` says what gives way when the target and
   `max_size_percent` exclude each other. With a target, `max_size_percent` is 100 if it is not set.
2. The ffmpeg worker does the search, the encode and the check in one job. It tries at most eight
   settings on 20 samples of 4 seconds, then encodes the whole file and scores every frame. It
   encodes a file at most twice. A score that cannot be calculated is a failure.
3. Samples and encodes are written to a private folder `voom-quality-…` in the staging folder of the
   step. The accepted file is renamed to the planned output. The worker removes the folder. The node
   agent removes folders that a killed worker left: when the step ends, before the next attempt, and
   when the agent starts.
4. The result carries a report: each try, each encode of the whole file, the scores and the VMAF
   model. Scores are stored as whole hundredths. `voom file explain` shows it.
5. Of the commands for one try, the first encode and the first score are recorded, and every one that
   fails. The others differ only in the position of the sample, and the report has all positions.
   This is an exception to point 1 of ADR 0167. Encodes and scores of the whole file are recorded in
   full. The report names the file each encode wrote, and the control plane requires the finished run
   that wrote the last one.
6. At its start a worker scores a short test clip with each metric. Its readiness line names the
   metrics that work, and the node agent passes them on when it reports the worker ready. They are
   stored with the worker's capability for video. A file with a target goes only to a worker with its
   metric. If no worker of the node has it, the file fails with that reason. A current worker that
   was never ready may have it, so the file waits.
7. The node agent tells each worker how many jobs the node may run at once, in `VOOM_PARALLEL_JOBS`.
   A job uses its share of the processors for scoring.
8. A video operation ends when its caller is gone. Before, FFmpeg went on after a cancelled job.
9. The worker protocol becomes version 14.

## Consequences

- A policy with a fixed number makes the same commands and plans as before.
- Encodes with a target keep every frame of a video with a changing frame rate
  (`-fps_mode passthrough`), because frames are compared by position.
- A crash repeats the whole job, including the search.
- A second encode for a finished file that missed changes the setting along the measured curve, or by
  one step beyond it. After a large miss of the worst scenes that can be too little; then the
  conflict rule decides.
- XPSNR needs FFmpeg 7.1 or newer, VMAF a build with `libvmaf`. A worker without them starts normally
  and takes only work without a target.
- A worker that is offline still counts as able to measure what it last proved, so a file waits for
  it, as for a GPU ([ADR 0159](0159-owner-node-hardware-assignment.md)). Only the last start of the
  agent that reported metrics counts, because FFmpeg can be replaced between two starts.
- A run whose plan has no work no longer needs a ready worker, unless its policy has `requires_tools`
  or `run_if` ([ADR 0076](0076-owner-node-policy-tool-readiness.md) checked the workers before the
  plan). So a repeated run ends as successful also when the GPU worker is stopped.

## Considered & rejected

- **Several jobs: one per try.** judgment: the tries need the same encoder, filters and GPU, and each
  step of a workflow would need its own plan, lease and result.
- **Trust the samples and skip the check.** verified: in the design's measurements the worst scenes of
  a whole video were up to 8 points above the lowest sample and up to 2 below it, so samples cannot
  show them.
- **Record every command of a try.** judgment: about 40 rows per try that differ in one number, up to
  320 for one file.
- **Declare the metrics in the agent's configuration.** judgment: the operator would have to know how
  FFmpeg was built, and a wrong value would fail only at the first file.

## Later decision (2026-12-26, #1319)

One crash of FFmpeg while it scores no longer repeats the whole job. The worker runs that score once
more. A second crash of the same score ends the job as a crash of the tool, and the step has its
second attempt as before ([ADR 0172](0172-one-more-attempt-after-a-crash.md)). Each crashed run is
recorded. Any other failure, and a crash of an encode, are handled as before.

The reason is a race in libvmaf 3.0.0, which current distributions ship. It crashed 6 of 2,970 short
scores with 4 threads, and one job runs up to 160 of them. libvmaf 3.1.0 has the fix.

- **Score with one thread.** verified: it did not crash in 4,576 scores, but a score of 100 full HD
  pictures took 6.4 instead of 2.3 seconds with four scores at once (libvmaf 3.0.0, Linux).
- **Require libvmaf 3.1.0.** judgment: it excludes the FFmpeg of current distributions.

## Later decision (2026-12-29, #1442)

A file is encoded at most three times, not twice. The second setting is chosen as before. If the
second file does not fit either, the third setting comes from the line through the scores and sizes of
the first two files:

- Both scored too low: the highest setting that should reach every wanted score. If the line shows
  that this file would be over the size limit, there is no third encode.
- The first scored too low and the second is over the limit: the best setting between them that should
  be within the limit. Without a setting between them there is no third encode. The score of the
  second file is not measured, so nothing says whether the third one can reach the target.
- Both are over the limit with `favor_size`: the best setting that should be within it.

A third setting that is not between the first two is at most four settings beyond the second. If the
line reaches the goal only further away, there is no third encode: the first two results hardly
differ, or the goal is far.

After the third encode the conflict rule decides.

In a run over 20 episodes with old, grainy film, nine files missed only the target after two encodes.
The second encode was one setting better in eight of them. The line shows the target one or two
settings further for all nine. A third encode costs time only for files that would keep their original
otherwise.

- **Choose a better second setting instead.** judgment: a miss of the worst scenes says little about
  the distance before a second file shows how fast they rise, and a setting that goes too far costs
  size.
- **Encode until the target is met.** judgment: a film can take hours for each encode.

An original that was kept before this change is not tried again by itself while the file and the video
settings are the same. `--retest` does it.
