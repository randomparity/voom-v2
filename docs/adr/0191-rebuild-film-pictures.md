# ADR 0191 — Rebuild the pictures of a film when the policy asks for it

## Status

Accepted (2026-12-29)

## Context

Film has 24 pictures per second. For 29.97 interlaced frames per second, a transfer spreads four
pictures over five frames, and two of the five mix the fields of two pictures.
[ADR 0169](0169-deinterlace-files-marked-interlaced.md) deinterlaces such frames. That loses detail in
the mixed frames, and keeps the uneven motion and the extra frame.

The marks of these files are not reliable. In a series of 143 episodes, 7 interlaced files were marked
progressive.

## Decision

1. `deinterlace: film` in a policy or a stored profile asks for the pictures of the film. `auto` and
   `off` stay as they are, and no goal chooses `film`.
2. The worker looks at every video with 29.97 frames per second before it encodes, whatever its mark.
   It counts groups of five frames that move, and those of them with one clear repeat. The video is film
   if at least 50 groups move and at least 75 % of them have the repeat. Real film had 87 to 100 %,
   videotape 1 to 2 %.
3. A video that is not clearly film keeps its original. The result has the reason and both numbers.
   The rules for kept originals apply, so it is not tried again without `--retest`.
4. An interlaced video with another frame rate is skipped in the plan. A progressive one is handled as
   with `off`.
5. The filters spread all frames evenly over 29.97 frames per second, match the fields, deinterlace what
   stays combed, and remove one frame of five. The first step matters for files that store some parts
   with 24 frames per second: without it these parts would become shorter than their sound.
   Counting starts at the first frame of the video, not at time 0. A video that starts between two
   places of the 23.976 grid would otherwise lose and repeat pictures.
6. Whatever compares the result with its original compares it with the rebuilt original: the search for
   a quality target, scorers, the check of a finished file, and the pictures of a report. The payload
   for scorers therefore says which way of deinterlacing was used, and the check says whether a film was
   rebuilt. This is protocol 22.
7. A worker without one of the filters refuses the work and names the filter.

## Consequences

- The result has 23.976 frames per second and the length of the original.
- The first picture moves to the nearest place of the 23.976 grid, at most 21 ms.
- Parts recorded on videotape inside such a file lose one frame of five.
- FFmpeg's `fieldmatch` knows only 8 bits, so video with more bits is refused. The result can have 10.
- A finished 29.97 file that is not marked interlaced counts as done. Without that rule, every run would
  look at the files again that an earlier policy converted.
- Checking a file takes a few seconds before the encode.

## Considered & rejected

- **Let `auto` find film by itself.** judgment: it would change the frame rate of files whose owner did
  not ask for that. The operator chose the explicit setting.
- **Deinterlace a file that is not film.** judgment: the operator chose to keep the original with a
  reason, because a wrong choice for a folder then changes nothing.
- **Trust the interlaced mark.** verified: 7 of the 143 episodes above are marked progressive though
  their frames have comb lines.
- **`pullup`, or `fieldmatch` without the even spread.** verified: with FFmpeg 9.0.3, a file whose
  second half is stored with 24 frames per second lost one frame of five in that half when the frames
  were not spread first.
