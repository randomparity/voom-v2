# Quality scorers and minimum quality

Status: approved by the operator on 2026-12-27. Surveyed at commit `8dae00d6`; measured with
FFmpeg 9.0.3 and libvmaf 3.2.

## Problem

VOOM scores a converted file only when its policy has a goal or a quality target
([ADR 0176](../../adr/0176-find-the-setting-for-a-wanted-quality.md)). Users cannot choose another way
to judge quality, and they do not see poor results unless they look at each file.

- `vmaf` and `xpsnr` are built into the FFmpeg worker and the policy language.
- VMAF 0.6.1 does not detect banding. In a run of 43 episodes to 8-bit HEVC all passed VMAF 94 / 88
  within the tolerance, but banding rose by 3.9 on average and by 9.3 at most (CAMBI; about 5 is
  slightly annoying).
- The scores are in the result of a ticket. Only `voom file explain` shows them, one file at a time.
- The scores of single scenes are thrown away.

## Decisions of the operator (2026-12-27)

1. Scoring is a plugin, and users choose the scorers.
2. A file below the minimum goes to review by default.
3. Files made with a fixed quality number are scored too, when the policy has a minimum.
4. A list on the command line and a report page are enough for now.
5. Alternate encoder settings after a poor score come later (#1396).
6. Plugins judge finished files only. The search of a goal keeps its built-in metrics.

## 1. What a plugin is

A scorer is an ordinary VOOM worker: a separate program that the node agent starts and that speaks
the worker protocol. It can be written in any language. The agent's configuration already accepts
any program as a worker. `score_quality` is a reserved operation, but nothing handles it yet;
section 6 lists what part 1 must add.

| Part | Does | Does not |
|---|---|---|
| Scorer | compares a converted file with its original and returns numbers | know limits, decide, or change files |
| Control plane | stores the numbers, compares them with the policy's limits, decides | know how a number is made |
| Policy | names scorers and limits | name programs or paths |

So a new scorer needs no change in VOOM's code. It must be updated with each version of the worker
protocol, as every worker, because VOOM accepts only the exact version.

### Contract

When a scorer worker starts, it lists its scorers:

```json
{"name": "banding", "version": "1", "measures": [
  {"name": "added", "better": "lower", "min": -24, "max": 24,
   "meaning": "banding in the new file less banding in the original"}]}
```

A request has both paths, the expected size and hash of both files, and the scorers wanted. It also
says what the conversion did to the picture on purpose, deinterlacing and a new size, so that a
scorer can do the same to the original before it compares. One request can name several scorers of
one worker, so that the worker reads the files once. A result has, for each scorer, its version, one
value for each measure, and optionally the weakest scenes with their start and length, 20 at most for
each measure. Values are whole hundredths, as today. The whole result must fit in one message of the
worker protocol, which is 64 KiB. A scorer that cannot score the files is named with a reason instead, so
that the others of the same worker are not lost with it.

The control plane refuses a result with an unknown or missing measure, or a value outside the stated
range. A scorer only reads the files. The agent, not the scorer, checks the size and hash of both
files before and after.

### Names

Built-in scorers have short names. Every other name needs a prefix, such as `acme.faces`, so a new
scorer does not collide with a later built-in one by accident. A worker that lists `vmaf` itself is
accepted: the operator put it there.

| Built-in | Measures | Needs |
|---|---|---|
| `vmaf` | `average`, `worst_scenes` | libvmaf |
| `banding` | `new`, `original`, `added` | libvmaf with CAMBI |
| `xpsnr` | `average`, `worst_scenes` | FFmpeg 7.1 |

They live in the FFmpeg worker, but use the same contract as every other scorer. VMAF v1 counts
banding itself and can be added later as `vmaf_v1`; it needs a newer libvmaf than most distributions
have.

### Trust

A scorer runs with the rights of the node agent's user, like every worker. Only the operator can add
one, in the agent's configuration. A policy can name a scorer but never start a program. VOOM does not
sandbox workers, and this design does not change that.

Today one worker that does not start, or crashes too often, stops the whole agent. That stays so for
VOOM's own work, but a worker that has only `score_quality` is then marked as not ready, and the agent
goes on without it.

## 2. In a policy

A new statement, in a phase of its own after the video step (all names are proposals):

```text
phase quality {
  depends_on: [verify]
  score video {
    require vmaf.average >= 93
    require vmaf.worst_scenes >= 88
    require banding.added <= 2
    record xpsnr
    on_low: review
  }
}
```

- `require` runs a scorer and sets a limit. `record` runs it without a limit.
- `on_low: review` (default) keeps both files, and the original is not replaced until the user
  decides. `on_low: report` only flags the file.
- `score video` decides itself what to do: it scores a file that was converted from an original and
  has no result for these scorers yet. It does not depend on what this run changed, because an
  earlier run may have made the video. `not_scored` counts as a result here, and `voom quality score`
  tries again. A file whose original is gone is left out.
- No later phase may change the file, or the result would belong to a file that is gone. A policy with
  such a phase is refused when it is uploaded.
- Names and limits of built-in scorers are checked when the policy is uploaded. Those of other
  scorers are checked when the encode is planned, because only then the node is known. If no worker of
  the node has the scorer, the file fails before the encode and the message names the scorer. As for
  the metric of a goal, a worker that is offline counts, and the file waits for it. So a run waits,
  including its conversions, until a broken plugin works and the agent was started again, or until the
  job is cancelled.
- Video with a changing frame rate keeps every frame when its policy has a `score video`, as with a
  quality target today, because frames are compared by position.
- The goal stays what the encoder aims for. The minimum is what the user accepts. They may differ.

There is no `on_low: keep_original` here. A goal or `quality_target` already discards a file that
misses its score. In this phase the converted file is already a recorded version, and VOOM would have
to delete it without asking. With `review` the user makes that choice.

**The search stays as it is.** A goal scores up to 160 short samples for one file inside the encode
job. ADR 0176 rejected separate jobs for that. So a plugin judges finished files; it does not steer
the encoder. A plugin that steers it would be a later design.

## 3. Verdict and review

| Verdict | When | Effect |
|---|---|---|
| `passed` | all limits are met | none |
| `low` | a limit is missed | `on_low` applies |
| `not_scored` | a scorer with a limit gave no valid result | treated like `low`, with the reason |

A failed scorer never counts as passed and never makes the conversion fail: after the attempts of
[ADR 0172](../../adr/0172-one-more-attempt-after-a-crash.md) the result is `not_scored` and the phase
is complete. A failed `record` is noted and changes no verdict.

The verdict comes before a run replaces the file's original. If the policy that made a file has a
`score video` with `on_low: review`, `--replace-originals` and `voom original replace` need a
`passed` or accepted result. Without one they refuse, also when there is no result at all, and say
why. The user decides:

- `voom quality accept <path>`: the original can be replaced. This applies to the newest check of the
  file. A new check needs a new decision.
- `voom quality reject <path>`: the original stays, and later runs leave it alone unless they get
  `--retest`. As after an undo, the converted versions are retired and the decision is recorded
  where planning reads it. The converted file stays on disk, and the answer names its path. If the
  file already replaced its original, the command refuses and names `voom original undo`.

A check on request uses the limits of the policy that made the file. Without such limits it stores
numbers and no verdict, and changes nothing about replacement or deletion.

A held original is not deleted while its file is being scored. A check that never starts, because the
node or its scorer is gone, stops counting after seven days. With `on_low: review` it is also not
deleted while the newest verdict of its converted file is `low` or `not_scored` without a decision.
With `on_low: report` only the holding time counts.

## 4. Record

One table has a row for each check: converted file version, original file version, the limits at that
time, and the job if there is one. A second table has a row for each scorer of a check: its version,
measures, scenes and verdict. A third table has the decisions of the user. Part 1 adds the first two
without limits, job and verdict; part 3 adds the rest. A new check adds rows and leaves old ones as they are. The newest
check of a version counts. "Original" always means the first version, wherever it is, also in the
holding folder.

The unused tables `quality_scores` and `quality_scoring_profiles` stay as they are. They are for
ranking the copies of a title in a library ([ADR
0032](../../adr/0032-video-and-quality-scoring-profile-management.md)), not for comparing a file
with its original.

Files that were converted before this change have no row until they are scored on request.

## 5. How users see it

- An issue of the new kind `low_quality` opens as soon as a file is `low` or `not_scored`, while the
  run goes on. `accept`, `reject` and `voom original undo` close it. The list of kinds is part of
  the table, so the table is rebuilt with its child rows saved, as in migration 0046.
- The result of a run lists these files under `low_quality`.
- `voom quality list [--job <id>] [--verdict low]` lists files, worst first by the missed limit.
  `--require "banding.added <= 2"` applies other limits to the stored numbers without scoring again.
- `voom quality show <path>` shows all measures, limits and the weakest scenes with their times.
- `voom quality score <path>` or `--job <id>` scores on request, also files from earlier runs, as long
  as the original is there or held. A low result of a file that already replaced its original is
  flagged, and the message names `voom original undo`.
- `voom quality report --job <id> --output <file>` writes one HTML page with the list, size savings,
  and pictures of the weakest scenes of both files. The FFmpeg worker of the node that owns the files
  makes them in an operation of its own, one request for each scene, because a result has 64 KiB.

The commands give JSON as usual. The daemon and a web page can later use the same records for alerts.

## Cost

One minute of 1080p film, 16 threads, on the test machine:

| Scoring | Seconds |
|---|---|
| VMAF, every frame (as today) | 5.4 |
| VMAF and CAMBI, every frame | 10.7 |
| VMAF and CAMBI, every third frame | 5.7 |

`vmaf` and `banding` use every third frame; `xpsnr` has no such setting and uses every frame.
Compared with every frame, over the 43 episodes, that changed the average by 0.19 at most and the
worst scenes by 0.68 at most, by 0.01 on average. They compare in 10 bits: in 8 bits CAMBI gave 1.32
instead of 0.96 for the same 10-bit file. This is a second pass over the file, and `xpsnr` adds to
it: with all three scorers an episode of 22 minutes took 277 seconds alone. All 43 took 85 minutes
with four at a time.

## 6. What part 1 must add for the plugin boundary

- `score_quality` counts as an operation that reads media and runs through the node agent.
- A dispatch message with two files, and access to both. The original can be a held file. That one has
  no location in the database, so its check gets read access to the storage root that holds it.
- The start line of a worker lists its scorers, with a limit for the size of the list. The list is
  stored with the capability.
- A ticket goes only to a worker that has the scorers it names.
- An agent configuration that lets a worker with `score_quality` name its FFmpeg. Existing FFmpeg
  workers get the operation when the operator adds it, as for `check_finished_file`.

## Failure model

- **Actors and deployments:** a local operator, one control plane, node agents with bundled workers or
  workers that the operator added.
- **At stake:** when a policy has `on_low: review`, a file that missed a limit or was not scored
  must not replace its original without the user's decision, and the original must not be deleted
  before it. The record must say which scorer and version made a number.
- **Accepted:** a scorer that returns wrong numbers within its stated range, because VOOM cannot
  judge them; different values from different scorer versions, because the version is recorded; a
  run that waits while a plugin does not start; a rejected file that a later scan of its folder
  takes in as a new file, as after an undo.
- **Covered elsewhere:** cut or damaged files, by the check of
  [ADR 0183](../../adr/0183-check-a-finished-file-against-its-original.md); HDR video, which is not
  converted ([ADR 0165](../../adr/0165-output-depth-and-level-are-decided-at-planning.md)).

## Build order

Each part is one issue and one pull request.

| # | Part | Proof |
|---|---|---|
| 1 | Contract, `vmaf`, `banding` and `xpsnr`, records, `voom quality score`, `list`, `show`, no deletion of an original that is being scored | scores of real episodes match the earlier report |
| 2 | An example scorer outside the FFmpeg worker, conformance tests, guide for authors | the example runs without any change in VOOM |
| 3 | `score video` in policies, verdicts, review, issues, block on replacement | a low, a passed and a failed score in one real run |
| 4 | Report page | page for a real run |

Part 2 comes before the policy language, so that the contract is proven with a second scorer while it
is still easy to change. Packaging, signing and an SDK for plugins stay with the plugin sprints of the
main design.

## Not in this design

Alternate settings (#1396), alerts by mail or phone, scoring of audio, HDR scoring, scorers without an
original, and plugins that steer the encoder.
