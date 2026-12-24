# ADR 0175 — A size limit for converted files

## Status

Accepted (2026-12-24). Second part of the
[design for quality targets](../workflow/specs/2026-12-24-quality-targets-design.md).

## Context

A converted file was published even when it was larger than the original. A video step can now end
with the original kept ([ADR 0174](0174-a-video-step-can-keep-the-original.md)), but nothing used it.

## Decision

1. A policy with its video settings inline can state `max_size_percent`: a whole number from 1 to
   1000, or `none` for no limit. Without the setting there is no limit.
2. The ffmpeg worker compares the finished file with the file it replaces, both as whole files. A
   result above the limit ends as `original_kept` with both sizes and the limit. A result exactly at
   the limit is accepted.
3. The worker does not measure a request that only copies the video into another container. The
   control plane makes no such request today: every planned video step encodes and is measured.
4. Stored profiles have no limit. The worker protocol becomes version 13.

## Consequences

- The encode is complete before its size is known, so a kept original costs the full time once.
- A policy without the setting, or with `none`, makes the same plans and commands as before.
- Audio, subtitles and attachments count. A file with large audio tracks and a small video can stay
  above the limit although its video shrank a lot.
- A changed limit is another video setting, so files kept under the old limit are tested again.

## Considered & rejected

- **Compare only the video streams.** judgment: the user wants a smaller file, and the size of one
  stream is not stored for every source.
- **Estimate the size from a sample first.** judgment: that belongs to the search for a quality
  setting, which already encodes samples and is built next.
- **Limit every conversion to 100 percent by default.** judgment: conversions for a device that needs
  the codec would stop working without a change of the policy.
