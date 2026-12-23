# ADR 0169 — A profile can deinterlace files that are marked interlaced

## Status

Accepted (2026-12-23).

## Context

About one in ten of the sampled library files that need a conversion are marked interlaced. VOOM
converted them as they are, so the output was interlaced HEVC or AV1, which many players show with
comb lines (#1248). FFprobe reports the mark, and a scan stores it as `video.interlaced` (ADR 0164).

## Decision

1. The video setting `deinterlace` is `auto` or `off`, in a policy and in stored profiles. Absent
   means `off`, and nothing changes then: not the plan, nor the ID of an inline profile.
2. The planner decides for each file. Under `auto`:
   - a file marked interlaced does not count as done, whatever its codec;
   - a file scanned before the fact existed is blocked with the advice to rescan it;
   - a file marked interlaced that is not 4:2:0 is blocked;
   - the job of any other file does not ask for the filter.
3. The worker runs FFmpeg's `bwdif` on the CPU, before scaling and before a GPU upload. It makes
   one frame out of each frame, and changes only frames that are themselves marked interlaced. HEVC,
   AV1, VP8 and VP9 files usually carry the mark on the file only. For these codecs the worker first
   marks every frame with the field order of the file, so all frames are treated.
4. `auto` with VAAPI or VideoToolbox decoding is refused when the policy is uploaded or the profile
   is stored.
5. A job that deinterlaces fails if its output is still marked interlaced, if it asks to copy the
   video, or if the worker's FFmpeg does not have the filter. A worker without the filter says so when
   it starts.

## Consequences

- The worker protocol is version 9. Control plane, node agents and workers are upgraded together,
  after unfinished media work is drained.
- The mark decides. An interlaced file that is marked progressive is not treated. A file marked
  interlaced whose frames are progressive is encoded again once, and then counts as done. If it is
  HEVC, AV1, VP8 or VP9, the filter also runs over its progressive frames.
- An interlaced H.264 or MPEG-2 file that was encoded without frame marks is not deinterlaced, and
  its output is marked progressive. None of the marked library files that were checked was like this.
- Film that was transferred to 29.97 frames per second needs inverse telecine. `auto` gives a
  watchable but less smooth result.
- The check of the output reads the mark, so it finds a filter that did not run, not a poor picture.
  The tests measure the picture.
- A worker without the filter still takes other jobs. The scheduler does not know about the filter,
  so with mixed workers a job can reach one that refuses it.

## Considered & rejected

- **Deinterlace by default.** judgment: it changes the picture for good, so the user should ask for it.
- **Let the worker look at the file and decide.** judgment: the recorded decision could then differ
  from the command that ran.
- **One frame per field.** judgment: it doubles the frame rate, and with it time and size.
- **`bwdif_cuda`.** judgment: frames would have to stay on the GPU, which ADR 0162 gave up because a
  change of colour tags in the middle of a file breaks it.
- **Download VAAPI or VideoToolbox frames for the filter.** judgment: software decoding gives the
  same result with a simpler command.
- **Rely on frame marks for every codec.** verified: with FFmpeg 8.1.3, an x265 file marked
  interlaced kept 50 of 50 frames interlaced after the filter. In the library sample, all 5 marked
  HEVC files had no marked frames, and 3 of them were truly interlaced.
- **Treat every frame for every codec.** judgment: MPEG-2 files often mix film and video, and their
  frame marks keep the filter away from the progressive frames.
- **Accept 4:2:2.** judgment: the design blocked it because a clip still measured as interlaced after
  the filter. That was probably the measurement: with FFmpeg 8.1.3 `idet` finds 4 of 50 frames
  interlaced in the 4:2:2 output itself, and 50 of 50 only after a conversion to 4:2:0, where it also
  misreads 4:2:2 video that was never interlaced. The block stays until real 4:2:2 files are checked.
