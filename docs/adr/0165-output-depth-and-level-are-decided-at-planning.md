# ADR 0165 — Output bit depth and codec level are decided at planning

## Status

Accepted (2026-12-23). Extends the probe rule of
[ADR 0158](0158-vaapi-ten-bit-encode-proof.md) to NVIDIA.

## Context

A profile without `pixel_format` turned 10-bit video into 8-bit with NVENC, and with VAAPI after
software decoding (#1244). The worker picked the format, so the planner, the choice of worker and
the output check did not know it. HDR video lost its bit depth but kept its HDR label. Codec
levels were compared as text, so ffprobe's `153` never matched a policy's `5.1`.

## Decision

1. When a file needs a conversion and the profile has no `pixel_format`, the planner sets one that
   keeps the source's bit depth, and writes it into the job. A `codec_profile` that exists only in
   8-bit asks for 8-bit. An explicit `pixel_format` is always obeyed.
2. A hardware encoder keeps 8-bit and 10-bit 4:2:0 video. Other sources are blocked with a reason
   unless `pixel_format` is set. A software encoder with no matching format still chooses itself.
3. The decided format is not a new requirement. A file that already meets the profile stays done.
4. HDR video is not converted, even with an explicit `pixel_format`. The step is a no-op with the
   reason "HDR video is not converted yet", so later phases run. A 10-bit file scanned before
   HDR was recorded is blocked and needs a rescan.
5. An NVIDIA worker tries one 10-bit encode at startup. Its descriptor lists the proven formats in
   `encode_pixel_formats`; absent means `yuv420p` only. A failure leaves the device usable for
   8-bit. 10-bit jobs go only to devices that proved it.
6. Codec levels are compared by meaning, using each codec's own numbering, both at planning and on
   the output. libx265 and SVT-AV1 get the level in the parameters they obey. libaom-av1 ignores a
   requested level, so for it `codec_level` is an upper limit that the output must respect.
7. Full-range 8-bit video, which ffprobe calls `yuvj420p`, counts as `yuv420p`.
8. A hardware job without a `pixel_format` is refused by the worker.

## Consequences

- 10-bit sources give 10-bit output. Policies that relied on the silent change to 8-bit must set
  `pixel_format` or an 8-bit `codec_profile`.
- An HDR file counts as compliant in reports; the reason says why it was left alone.
- With `decode: vaapi`, a profile without `pixel_format` now accepts both bit depths.
- Preflight sees the policy, not the files. If a file turns out to be 10-bit and no worker proved
  10-bit, the job fails with `NO_ELIGIBLE_WORKER`.
- libx265 now refuses a picture too large for its `codec_level`, as NVENC did before. That file
  fails on each run until the policy raises the level or limits the size.
- Upgrade the control plane before its workers: an older one rejects a descriptor with the new
  field. Hardware jobs planned before the upgrade without a `pixel_format` must be planned again.

## Considered & rejected

- **Let the worker decide.** judgment: the choice of worker and the output check would still not
  know the format.
- **Convert HDR in 10-bit now.** judgment: the operator decided to keep these files until a
  quality score for HDR has been tested.
- **Assume every NVIDIA device encodes 10-bit.** judgment: ADR 0052 requires proof, and one short
  encode at startup is cheap.
- **Pass `-level` to every encoder.** verified: with FFmpeg 8.1.3, libx265 and SVT-AV1 wrote another
  level than the one requested, and libaom-av1 wrote 5.0 for a 4K clip when asked for 4.0.
