# Quality targets and goals

Status: approved by the operator on 2026-12-24.

This is step 2 of the plan the operator chose on 2026-12-23. It builds on the
[transcode foundations](2026-12-23-transcode-foundations-design.md). Step 3 (safe replacement of
originals) gets its own design. Surveyed at commit `8cde1bf6`; measured with FFmpeg 8.1.3 and
libvmaf 3.0.0.

## Problem

A policy states one fixed encoder number for all files. That number does not mean the same quality
for each file. I encoded samples of eleven trial videos (19 to 29 minutes long) and measured VMAF, a
score from 0 to 100 for how close a picture looks to its source.

| To reach VMAF 94 | Setting needed | Whole new file, compared with the original |
|---|---|---|
| NVENC (`cq`) | 28.4 to 33.8 | 15 % to 45 % |
| libx265 (`crf`) | 22.3 to 27.9 | 15 % to 43 % |

- With one fixed number, some files lose more quality than wanted and others stay larger than
  needed.
- In another test, a grainy clip reached only 87 at a setting where other clips reached 95. Today
  such a file is converted without a warning.
- A result that is larger than the original is kept too.

## Scope

| # | Piece | Needs |
|---|---|---|
| 1 | A video step can end with "original kept" | – |
| 2 | Size limit | 1 |
| 3 | Quality target: find the setting per file, check the result | 1, 2 |
| 4 | Goals `archive`, `balanced`, `compact` | 3 |

Build order: 1 to 4. Each piece is its own issue and pull request.

Not in this step: HDR scoring, goals for animation or grain, denoise, inverse telecine, audio
quality, replacing originals, targets in stored profiles, dividing one file over several machines.

## 1. In a policy

The short form names a goal:

```text
transcode video to hevc { goal: balanced }
```

The long form states everything. Any of these fields may also stand beside `goal` and then replaces
that part of it; a `quality_target` replaces the whole target. Settings of one encoder need
`encoder:`.

```text
transcode video to hevc {
  encoder: libx265
  preset: medium
  quality_target { metric: vmaf  average: 94  worst_scenes: 88 }
  max_size_percent: 80
  on_conflict: keep_original
}
```

| Setting | Meaning | Default |
|---|---|---|
| `metric` | `vmaf` or `xpsnr` | `vmaf` |
| `average` | average score of all frames | required |
| `worst_scenes` | 95 % of all 4-second scenes must reach this score | not checked |
| `max_size_percent` | largest size of the whole new file, compared with the file it replaces; `none` for no limit | 100 with a target, `none` without |
| `on_conflict` | `keep_original`, `favor_quality` or `favor_size` | `keep_original` |

- `quality_target` and `goal` replace `crf`, `cq`, `qp` and `bitrate_kbps`. Stating both is rejected
  on upload.
- **Policies with a fixed number do not change.** Their results are not scored and they take no
  more time. A policy with its settings inline can add `max_size_percent`; if the finished file is
  over it, the original is kept. The other two values of `on_conflict` need a target.
- Use `max_size_percent: none` when a conversion is needed for another reason than size, such as
  H.264 for an old player, or deinterlacing.
- A target works with libx265, SVT-AV1, libaom, NVENC and VAAPI. VideoToolbox is set by bitrate, so
  a target for it is rejected.
- A target is rejected together with `film-grain` or `denoise-noise-level`, because added grain
  spoils the score. `maxrate_kbps` is allowed; if it makes the target unreachable, section 4
  applies.
- **XPSNR** is a second measure in decibels. Its values differ much between files: videos with a
  VMAF near 95 had 35 to 43. There is no general target value, so the goals use VMAF only. The
  brightness part of the picture counts, and a frame without any difference counts as 60.

## 2. How a setting is found

One job does everything on one worker, with the same encoder, filters and GPU:

1. **Samples.** Take 20 samples of 4 seconds, spread evenly. A video under 160 seconds is used
   whole.
2. **Search.** Encode the samples at a first setting, score them, and choose the next setting from
   the results so far. The setting found is the lowest-quality one tried that still reaches the
   average. Eight tries at most. If none reached the average, no setting reaches the target.
3. **Size.** Estimate the size of the whole new file, including its other tracks. If it is above 1.1
   times the limit, section 4 applies and the long encode is not started. Below that, the real size
   decides.
4. **Encode** the whole file.
5. **Check** the size, then score every frame. "Missed" means an average more than 0.5 below the
   target, or worst scenes below their limit.

Settings are whole numbers, as in today's policies.

**Why samples choose and the whole file decides.** I compared samples of finished videos with the
score of all their frames:

| Samples | Average off by, in 95 % of cases | Largest error |
|---|---|---|
| 20 × 4 s | 0.52 | 0.81 |
| 12 × 4 s | 0.85 | 1.38 |
| 3 × 20 s | 1.36 | 2.09 |

- The estimated size of the video was between 5 % too low and 9 % too high.
- The worst scenes cannot be found with samples: the lowest of 20 samples was up to 8 points below
  the true value and up to 2 points above it.
- Calculated from the measured curves, the search needs 3 to 6 tries. The real search will show it.

**Comparing like with like.**

- The source gets the same deinterlacing and scaling, and the pixel format of the result, before
  it is compared. With a limited resolution, the score says nothing about the detail lost by that.
- Frames are paired by position, and both files must have the same number of them. libvmaf does not
  notice a difference itself.
- **Changing frame rate.** Today FFmpeg drops frames of such videos: 336 frames became 194 in my
  test, with libx265 and with NVENC. Samples and encodes with a target pass every frame on, which
  kept all of them. The same fault without a target is a separate defect.
- VMAF uses its 4K model when the compared picture is wider than 1920 or higher than 1080, else its
  standard model. The model's name is stored with each score.

## 3. Time

Measured on the test machine at 1080p with 24 frames per second:

| Part | Time |
|---|---|
| Search, NVENC or libx265 `medium` | about 3 to 6 minutes per file |
| Check | about 13 minutes per hour of video |

- The check is limited by reading both videos. Scoring only each fifth or tenth frame saved almost
  nothing, so every frame is scored.
- With NVENC the check takes longer than the encode. More jobs at once (`max_parallel_jobs`) use the
  waiting time. The node agent tells the worker this limit, and each job uses its share of the
  processor threads for scoring. Commands of policies without a target stay as they are.
- Each further encode, when one missed, takes as long as the first one.
- Progress shows the current part and keeps the job alive. Cancelling works in each part.

## 4. When target and limit conflict

A conflict exists when no setting reaches the target, or when the setting that does is over the size
limit. The finished file can also miss, although the samples looked good.

| | `keep_original` | `favor_quality` | `favor_size` |
|---|---|---|---|
| No setting reaches the target | original kept | original kept | best setting within the size limit |
| Estimate over the limit | original kept | limit ignored | best setting within the size limit |
| Finished file misses its score | encode once more, better quality; missed again: original kept (1) | same | used |
| Finished file is over the limit | original kept | limit ignored | encode once more, smaller; over again: original kept (1) |

- If the finished file misses both, the row for the size applies; with `favor_quality` only the rows
  for the score apply.
- "Better" and "smaller" use the measured curve: the miss is added to the goal of the search, and
  the setting moves by at least one. Beyond the curve, the next setting that was not tried is used.
- For `favor_size` the search goes on by estimated size, within the same eight tries: the
  best-quality setting whose estimate is within the limit. If none fits, the original is kept.
- (1) A file was encoded at most twice. Since #1442 the two results can lead to a third encode before
  the original is kept, see the later decision in
  [ADR 0176](../../adr/0176-find-the-setting-for-a-wanted-quality.md).
- `favor_size` needs a `max_size_percent`. It has no lower limit for quality; the score is recorded.
- A score that cannot be calculated is a failure, not a conflict.

**A step without a new file.** Today each finished video step must deliver a file. A new result,
`original_kept`, carries the reason and numbers instead:

- The worker removes its files, and the node agent removes the planned output and what a killed
  worker left. The node agent and the control plane accept no output for this result only, and
  nothing is published.
- The rule "no record, no change" stays: without a change, no encode record is required.
- The file's phase counts as `skipped`. That result exists today, and later phases go on with the
  original. The run ends as successful.
- The worker protocol changes, so control plane, agents and workers are upgraded together.

## 5. What is recorded

- **Per file and settings:** the tries with setting, score and estimated size; the setting chosen;
  average, worst scenes and size of the finished file; the model; and the result with its reason.
- **Commands:** the encode and the check are tool runs with their exact command. A try would add 40
  commands that differ only in their position, so it stores one encode, one score and the list of
  positions. A sample run that fails is stored in full. This changes ADR 0167 and needs its own
  record. Each encode of the whole file writes to its own name, so the record of a discarded one
  cannot count for the one that is published.
- `voom file explain` shows for example: "tried cq 28: 95.0, 32: 92.0, 30: 93.6, 29: 94.4; used cq
  29; whole file 94.6, worst scenes 92.8, 41 % of the original size".
- **Kept originals are remembered** for the file version and the video settings as the policy
  states them, with a goal written out as its values. An encoder that was chosen automatically is
  not part of this. The control plane looks them up before planning; the file is then skipped with
  the earlier numbers and date. A new file version or a change of those settings tests again, a
  change elsewhere in the policy does not. `voom compliance execute --retest` ignores what is
  remembered.

As today, a file that already has the wanted codec, container, size and format counts as done. A new
target does not convert it again.

HDR files keep their original video, as today.

## 6. Goals

| Goal | Average | Worst scenes | Size limit | Whole new file in the test |
|---|---|---|---|---|
| `archive` | 96 | 92 | 90 % | 16 % to 73 % |
| `balanced` (recommended) | 94 | 88 | 80 % | 15 % to 45 % |
| `compact` | 91 | 84 | 70 % | 11 % to 31 % |

- A goal is a set of defaults for `transcode video to hevc`. Besides the table these are
  `on_conflict: keep_original`, `deinterlace: auto`, MKV, and the bit depth of the source. Other
  codecs need the long form.
- **GPU first.** Without `encoder:`, NVENC is used if the node that owns the file has a worker that
  has proven NVENC for this bit depth and the needed score, otherwise libx265. If no worker
  qualifies, the file is blocked. A GPU that is only busy or restarting still counts, and the job
  waits for it as today. The choice is recorded.
- Without `preset:`, NVENC uses `p5` and libx265 `medium`; another encoder must state one if it has
  presets.
- VAAPI and VideoToolbox are not chosen automatically until they are tested on real hardware.
- At the same score, NVENC and libx265 gave nearly the same sizes on average. For single videos,
  NVENC's picture data was between 15 % smaller and 40 % larger.
- The six existing profiles stay, and a policy without settings keeps today's default.
- The worst-scene values are starting points. In whole videos with an average of 93.6 to 97.9, that
  score was 1.4 to 4.6 points below the average. The trial after step 3 decides the final values.

## 7. Worker checks

At startup a worker scores a short test clip with each metric and with both VMAF models, and
reports which ones work. A file with a target goes only to a worker that has its metric. If the
node has none, the file is blocked with that reason.

## Failure model

- **Who runs it:** one operator with one control plane and one or more own nodes.
- **What must not break:** originals are never changed; with `keep_original`, no file that missed
  (as defined in section 2) is published; policies with a fixed number keep their meaning,
  commands, plan hashes and speed.
- **Accepted:** VMAF is a model and can differ from what a person sees, most of all for grain and
  animation. A crash repeats the whole job, including the search. An estimate that is too high can
  keep an original that would have fitted; the margin of a tenth covers what I measured.
- **Files left by a crash:** samples and discarded encodes are in one folder per attempt, which the
  node agent removes when the step ends, or at its next start. The planned output keeps the rules of
  ADR 0163, because a commit may still need it.
- **Covered elsewhere:** HDR scoring and special content (step 4); replacing originals (step 3).

## Success

1. For the eleven videos and each goal, the finished file does not miss, or the original is kept
   with a reason and numbers.
2. No published file is over its size limit, except with `favor_quality`.
3. With `keep_original`, a file that cannot reach its target within its size limit keeps its
   original, and later phases still run.
4. A second run changes nothing and starts no test encode, also when the GPU worker is stopped.
5. Repeating the recorded encode and then the recorded check by hand, with the temporary paths
   replaced, gives the same score within 0.1.
6. A policy with a fixed number makes the same commands as before this step.
7. A video with a changing frame rate that is converted with a target keeps all its frames.
8. A worker killed during the search, the encode or the check leads to one new attempt, and no
   working files are left after the run.

Each piece is tested with real FFmpeg and with a real control plane, agent and workers, on copies of
the trial files.
