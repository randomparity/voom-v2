# Transcode foundations

Status: proposed. Nothing here is built until the operator approves it.

This is step 1 of the plan the operator chose on 2026-12-23. Step 2 (quality targets measured
per file, goal profiles) and step 3 (safe replacement of originals) build on it and get their
own designs. Surveyed at commit `a193f5b8`; tool behaviour was tested with FFmpeg 8.1.3 and
mkvmerge 99.

## Problem

1. **No history.** VOOM does not store the commands it runs, how long they took, or why a policy
   did or did not act on a file. A skipped file leaves no reason at all.
2. **Few facts.** A policy can test container, codec, size, duration and total bitrate.
   `video.hdr` exists but is never filled in. Interlacing, bit depth, colour and the bitrate of
   the video stream alone are not available.
3. **Few encoder settings.** A policy cannot set lookahead, adaptive quantisation, B-frames or a
   bitrate ceiling, and cannot deinterlace.
4. **Three defects found while preparing this design:**
   - With NVENC, and with VAAPI after software decoding, a policy that sets no `pixel_format`
     turns a 10-bit source into 8-bit without a warning. An HDR source keeps its HDR label, so
     the result is 8-bit video marked as HDR. Reproduced with VOOM's NVENC filter arguments; the
     VAAPI case was found by reading the code.
   - A profile with `codec_level` never counts a file as done. FFprobe reports level 5.1 as
     `153`, and VOOM compares that text with `5.1`. In addition, libx265 and SVT-AV1 ignore the
     level in the form VOOM passes it (tested).
   - With NVIDIA decoding, an MPEG-2 file that states no colour information gives an output marked
     `gbr`, which is wrong. Reproduced on a real file; software decoding is correct.

## Scope

Eight pieces, each its own issue and pull request:

| # | Piece | Needs |
|---|---|---|
| 1 | Bit depth, HDR, colour label and codec level fixes | 4 |
| 2 | Record of every tool run | – |
| 3 | Record of every decision, and `voom file explain` | 2 |
| 4 | More facts about each file | – |
| 5 | Language rule: remove other audio only if a preferred track exists | – |
| 6 | Deinterlacing | 4 |
| 7 | More named encoder settings | 4 |
| 8 | `encoder_options` | 2, 7 |

Build order: 4, 1, 5, 2, 3, 6, 7, 8. Fixes for wrong output come first. History comes before
the new settings, so every new setting can be checked in it.

Not in this step: quality targets, sample encodes, goal profiles, replacing originals, denoise,
film grain, HDR scoring, a web view of the history.

## 1. Bit depth, HDR, colour label and codec level

- With no `pixel_format`, the output keeps the bit depth of the source, on every encoder. A
  10-bit source gives 10-bit output. An explicit `pixel_format` is still obeyed.
- **The planner decides the format once per file** and puts it in the job. Worker selection, the
  encode and the output check all use that value. So a 10-bit file goes only to a device that has
  proven 10-bit encoding, and an output with the wrong depth fails its check.
- Hardware encoders block sources they cannot keep, such as 12-bit or 4:4:4, with a reason.
  Software encoders keep handling them as today.
- Bit depth comes from the pixel format, which existing scans already hold. A 10-bit file scanned
  before this change has no HDR fact; it is blocked with "rescan this file" and never guessed to
  be SDR. 8-bit files need no rescan for this.
- **HDR files keep their original video.** The step is skipped with the reason "HDR video is not
  converted yet"; later phases still run. This holds until step 4 can score HDR quality.
- When the source states no colour information, NVIDIA-decoded frames are marked "unknown" before
  any filter, so the output states none either (tested).
- Codec levels are compared by meaning, in the planner and in the worker: `153` and `5.1` are
  equal for HEVC, with the matching rule for H.264 and AV1. The level is passed in the form each
  encoder obeys, and checked on the output.

## 2. Record of every tool run

A new table, `tool_runs`, holds one row for each FFmpeg, FFprobe or mkvmerge process:

| Field | Content |
|---|---|
| Links | ticket, lease, node, worker and position within the job, or the scan session |
| File | library root, path within it, and file version once known |
| Purpose | for example `encode`, `probe_output`, `extract_cover`, `settings_check` |
| Tool | name and version |
| Command | the exact argument list, plus `CUDA_VISIBLE_DEVICES` when set |
| Result | start, duration, exit code or signal, last 4 KiB of the log |

- **Two reports per run.** The worker reports the command when it starts the tool and the result
  when the tool ends. The node agent forwards both to the control plane as they happen. If a
  machine loses power during an encode, the command is already stored and shows "no result
  received".
- **If the connection is down,** the agent keeps the reports in memory and sends them before it
  reports the job as complete or failed. If the job is cancelled or its lease is lost, it sends
  them when the connection returns. If the agent also stops before then, those reports are lost. The
  job has then not completed either, so no changed file lacks its command.
- **No record, no change.** The control plane refuses the completion of a job whose output was
  made by FFmpeg or mkvmerge until it holds the record of the run that made it. This is checked
  before the file is staged for commit. It adds no new dependency: completing a job needs the
  same connection.
- **Reused results.** A job may reuse audio that an earlier job made (ADR 0109). It then points
  to the earlier run's record. A result from before the upgrade has none; it is accepted and
  shown as "not recorded".
- A report for a lease that has expired is stored and marked late. It never changes a job.
- Other environment variables are never recorded, because workers receive a secret that way.
- Recording a command must not change it: the worker builds one argument list, runs it, and
  reports that same list.

FFprobe runs during a scan are included. So are the test encodes a worker makes at startup. The
worker hands them to the node agent when it is ready, and also before it exits because a test
failed. They belong to the worker, not to a file.

**Paths.** Commands contain full local paths. ADR 0161 allows those in records only the operator
can read; a new ADR extends that to successful runs. No network route returns them.

**Size.** I expect a row to take 1–2 KB plus its log tail. Rows are kept until deleted
explicitly; no command to delete them is part of this step.

**Upgrade.** The new reports change the worker protocol. Control plane, agents and workers must
be upgraded together, after running jobs have finished.

## 3. Record of every decision, and `voom file explain`

**Decisions.** Planning stores one row per file, phase and policy statement, including files
that are skipped or blocked:

- the policy version, and the exact scan facts used;
- each condition with the value it saw and the result: matched, not matched, or unknown;
- the outcome (run, skipped, blocked, already compliant) and the reason;
- for video, all settings after profile and defaults are applied.

Rows are written when the decision is made. Today's report is rebuilt from the file as it is
after the run, so it cannot show this. Each job also stores its policy version from the start;
today that link is written only when a run finishes.

The planner returns this trace beside the plan. Plan contents and plan hashes do not change.

**Lookup.**

```text
voom file explain "<path>"
voom file explain --record <id>
```

It prints, newest first: each change to the file, the decision and facts behind it, and every
command that was run, also as one line that can be pasted into a shell. Failed attempts and
skipped runs are included. It follows a converted file back to its original.

- The path can be a library file or a delivered output, including one that was since replaced.
- If two nodes have the same path, the command lists them and asks for `--root`.
- Output is JSON, like every other `voom` command.
- Work done before the upgrade shows what exists and says that the command was not recorded.

**Tag in each converted file.** Four entries: `VOOM_VERSION`, `VOOM_POLICY` (name and version),
`VOOM_ENCODER` (encoder and settings) and `VOOM_RECORD` (the ID for `--record`). No paths or
host names.

- The tag is written during the conversion, because the file is hashed right after it.
- MP4 has no free-form entries. FFmpeg's flag for them deletes cover art without an error
  (tested), so all four values go into the standard `grouping` field. Cover art and an existing
  comment stay (tested). Other text in `grouping` is kept; entries from an earlier
  VOOM conversion are replaced.
- mkvmerge currently drops them as well, so the remux step must write them again.
- A later step replaces `VOOM_RECORD`. `VOOM_ENCODER` stays until the video is encoded again.

## 4. More facts about each file

| New fact | Source | In a policy |
|---|---|---|
| Bit depth | pixel format | `video.bit_depth >= 10` |
| HDR type: `none`, `hdr10`, `hlg`, `dolby_vision` | colour transfer and stream data | `video.hdr == "hdr10"` |
| Interlaced | field order | `video.interlaced == true` |
| Frame rate | average frame rate | `video.frame_rate > 30` |
| Bitrate of the video stream | stream value, or Matroska statistics tag if plausible, or measured | `video.stream_bitrate > 8000000` |
| Bits per pixel | calculated from the above | `video.bits_per_pixel < 0.05` |

- `video.bitrate` keeps its present meaning, the bitrate of the whole file. ADR 0044 forbids
  giving an existing policy a new meaning.
- Policies gain decimal numbers, which bits per pixel needs. They are compared exactly.
- **Old statistics tags.** Today a converted file keeps the source's bitrate tag, which is then
  wrong (tested). VOOM will remove these tags from each stream it encodes. For files converted
  earlier, a tag is used only if every stream states a bitrate and they add up to no more than
  the whole file's. The rule covers tag names with a language suffix, such as `BPS-eng`.
- **Measured when missing.** Without a usable value, VOOM adds up the packet sizes of the video
  stream. That needs no decoding, but reads the file once more during a scan.
- `when video.hdr { ... }` tests for presence and stays false for SDR files, as today.
- HDR10+ is reported as `hdr10`; telling them apart needs decoding.
- "Interlaced" and the frame rate are what the file states. For film on DVD they can be wrong, as
  the two film files in section 6 show.
- A bit depth or frame rate the file does not state stays unknown. It is never guessed.
- HDR and interlacing are signals: if a current scan finds none, the values are `none` and
  `false`. They are unknown only for files scanned before this change.

**One rescan is needed.** Files scanned earlier do not have the new facts (ADR 0131). A rule that
uses a missing fact blocks that file, as today, and the reason will now name the fact and say to
rescan. A policy can also test for presence: `when video.stream_bitrate { ... }`.

## 5. Language rule

`exists` accepts the same filter that `keep` and `remove` already use:

```text
when exists audio where language in ["eng"] and not commentary {
  keep audio where language in ["eng"]
}
```

A file with an English track keeps only its English audio, commentary included. A file without
one keeps all its audio, and the rest of the policy still applies. No new operation is needed.

`not commentary` matters: without it, a foreign film whose only English track is a commentary
would lose its original audio. The documentation will show only the safe form.

Today VOOM recognises commentary only by the file's commentary flag. This piece adds the title: a
track whose title contains "commentary", in any case, counts as commentary. A track with neither
still counts as normal audio. This also applies to existing policies that use `commentary`.

The filter runs to the end of the condition. Combining it with other conditions is rejected at
upload; nested `when` blocks do that. ADR 0036 forbids filters here today, so a new ADR
replaces that part.

A track with no language is `und` and does not match `eng`. If a file has English and unlabelled
tracks, the unlabelled ones are removed; add `"und"` to the `keep` list to retain them.

## 6. Deinterlacing

New video setting `deinterlace: auto | off`. If it is absent, nothing changes from today.

- `auto` applies FFmpeg's `bwdif` filter when the file is marked interlaced, before scaling. It
  processes only frames that are themselves marked interlaced and keeps the frame rate.
- An interlaced file does not count as done, even if its codec already matches.
- After the encode, the output must be marked progressive, or the step fails. This catches a
  missing filter, not a poor result, so acceptance tests also measure the picture itself.
- Files scanned before this change are blocked with "rescan this file".
- A file marked interlaced must be 4:2:0. A 4:2:2 test clip still measured as interlaced after the
  filter; such files are blocked with a reason until that is understood.
- The filter runs on the CPU. With VAAPI or VideoToolbox hardware decoding, `auto` is rejected
  when the policy is uploaded, with the advice to use `decode: software`. NVIDIA decoding works
  with the filter once the colour label in section 1 is fixed (tested).
- A worker reports at startup whether its FFmpeg has the filter.

In a sample of 327 non-HEVC library files, 35 were marked interlaced. I tested 40 seconds each
of five such files with software decoding. Three had only frames marked interlaced and came out
progressive. The other two were film with progressive frames, which the filter left alone. All
kept their number of frames.

**Limits.** The mark can be wrong: an interlaced file marked progressive is not treated. Film
transferred to 29.97 frames per second needs a different method (inverse telecine); `auto` gives
watchable but less smooth results on it. Finding such files needs decoding and fits step 2,
where samples are decoded anyway.

## 7. More named encoder settings

These have the same meaning on every encoder that supports them:

| Setting | libx265 | SVT-AV1 | NVENC | libaom | VAAPI, VideoToolbox |
|---|---|---|---|---|---|
| `lookahead_frames` | yes | yes | yes | yes | no |
| `b_frames` | yes | no | yes | no | no |
| `keyframe_seconds` | yes | yes | yes | yes | yes |
| `maxrate_kbps` with `bufsize_kbps` | yes | yes | yes | no | no |
| `adaptive_quantization: off, spatial, temporal, both` | off, spatial | no | all | no | no |
| `adaptive_quantization_strength` | yes | no | yes | no | no |

- A setting the chosen encoder does not support is rejected when the policy is uploaded.
- They work in a policy and in stored profiles. The six existing profiles do not change.
- `keyframe_seconds` is converted to frames with the file's frame rate.
- Every cell marked "yes" is tested with a real encode before it is offered. The table is the
  target; a cell that fails its test becomes "no".

## 8. `encoder_options`

For settings that only one encoder has:

```text
transcode video to hevc {
  encoder: libx265
  crf: 20
  preset: slow
  encoder_options { "psy-rd": "2.0"  "rskip": "1" }
}
```

- **Known options only.** VOOM has a list per encoder with the type and range of each option.
  The policy is rejected on upload for an unknown name, a value of the wrong type or range, an
  option that reads or writes files, or one that a named setting already controls.
- **A short test encode** runs on the worker before the first use of a set of options, and is
  recorded as `settings_check`. The exit code is not enough: libx265 and SVT-AV1 ignore an
  unknown option, and libx265 also ignores an unreadable value, print a warning, and exit
  normally (tested). So those warnings also count as failure.
- The same warnings are checked in the real encode, because an option can behave differently at
  another size. If one appears, that output is discarded.
- If the test fails, each file that needs those options fails with the encoder's own message. No
  file is encoded with an ignored option.

This keeps the rule that a policy is not a free-form FFmpeg command. A new ADR records the
extension of the typed settings in ADR 0049.

As today, changing encoder settings does not convert files again that already meet the target.

## Failure model

- **Who runs it:** one operator with one control plane and one or more own nodes.
- **What must not break:** originals are never changed; no output is committed without its
  record; existing policies keep their meaning, with the exceptions in Success item 8; secrets never enter a record.
- **Accepted:** the history grows until deleted; wrong marks in a file lead to wrong decisions,
  which the history then shows; the tag can be removed by other programs, and the database
  remains the main record.
- **Covered elsewhere:** replacing originals (step 3); measured quality (step 2).

## Success

1. For each file changed in a trial, `voom file explain` shows the command that made it. Running
   that command by hand on the same input, with the temporary paths replaced, gives a file with
   the same video settings.
2. A killed worker, a failed encode and a skipped file each show their command or reason.
3. A 10-bit SDR source stays 10-bit on libx265 and NVENC, and on VAAPI on the AMD test machine.
4. An HDR file keeps its original video, with the reason shown.
5. A real interlaced file comes out progressive, with the same duration and number of frames.
6. A file with no preferred-language track keeps all its audio and is still converted.
7. A misspelled or invalid encoder option never leads to a converted file.
8. An existing policy makes the same decisions as before, except for the defects listed above,
   the HDR rule and commentary recognised by title.
9. An MP4 with cover art and a comment keeps both after conversion.

Each piece is tested with real FFmpeg and with a real control plane, agent and workers. After
piece 8, the trial files are run once more as a whole.
