# ADR 0177 — Goals, and the GPU first

## Status

Accepted (2026-12-24). Last part of the
[design for quality targets](../workflow/specs/2026-12-24-quality-targets-design.md).

## Context

A quality target ([ADR 0176](0176-find-the-setting-for-a-wanted-quality.md)) needs an encoder, a
preset, two scores and a size limit. Most users want a result, not these numbers. A policy that names
an encoder also ties a library to nodes with that hardware.

## Decision

1. `goal: archive`, `goal: balanced` or `goal: compact` in `transcode video to hevc` stands for
   ordinary settings. They are written out when the policy is compiled, and a setting beside the goal
   replaces that part.

   | Goal | Average | Worst scenes | Size limit |
   |---|---|---|---|
   | `archive` | 96 | 92 | 90 % |
   | `balanced` | 94 | 88 | 80 % |
   | `compact` | 91 | 84 | 70 % |

   Each also stands for `deinterlace: auto` and `on_conflict: keep_original`.
2. Without `encoder`, the planner chooses for each file: `hevc_nvenc` with preset `p5` if the node
   that owns the file has a worker that has proven it for the bit depth and the metric, otherwise
   `libx265` with `medium`. `libx265` also takes pictures that NVENC cannot encode: smaller than
   130x34 or larger than 8192x8192. The plan states the choice and its reason.
3. A worker has proven what it reported in the last start of its agent that reported metrics. A GPU
   worker that is offline or busy counts. So does one that is starting and has not reported yet. The
   check of a file with a target before its job starts uses the same rule. So a file fails when the
   only worker for it was removed; under
   [ADR 0176](0176-find-the-setting-for-a-wanted-quality.md) it waited for that worker.
4. The settings must be valid for both encoders. Those that depend on the encoder (`preset`, `tune`,
   `decode`, `maxrate_kbps`, `bufsize_kbps`, `encoder_options`) need a stated `encoder`.
5. An original that was kept is remembered for the goal, not for the encoder that was chosen.

## Consequences

- The worker protocol, the database, the stored profiles and existing policies do not change.
- The values of a goal are fixed in the compiled policy. If a later version changes them, a policy
  gets them only when it is uploaded again.
- The choice is made when a phase is planned. A file planned for a GPU that then goes offline waits
  for it, as with a stated encoder ([ADR 0159](0159-owner-node-hardware-assignment.md)). It keeps
  waiting when the agent starts again without that GPU. Files planned after that use `libx265`.
- The report of a finished phase plans the files that still need work once more. If the GPU came or
  went during the run, it can name the other encoder. `voom file explain` shows the one that was used.
- A GPU that is added or removed does not bring back files that the goal already kept.
- VAAPI and VideoToolbox are used only when the policy names them.

## Considered & rejected

- **Stored profiles for the goals.** judgment: stored profiles cannot hold a quality target, and a
  profile names one encoder.
- **Choose the encoder when a worker takes the job.** judgment: the plan could not show the encoder,
  and the retry of a file could use another one than the first attempt.
- **Prefer libx265 for smaller files.** verified: in the design's measurements both gave nearly the
  same sizes on average at the same score. Three clips of three minutes took 252 seconds with an
  RTX A6000 and 516 seconds with `libx265` on 48 processors; the GPU's files were 3 % larger in
  total.
- **Try the processor when the GPU is offline.** judgment: a restart of the GPU worker would move a
  whole library to the slow encoder.
