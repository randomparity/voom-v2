# ADR 0164 — Policies can test facts about the video stream

## Status

Accepted (2026-12-23).

## Context

A policy could test codec, size and the bitrate of the whole file. That is not enough to decide
whether a conversion is worth it (#1243). `ffprobe` states most other facts directly, but not
always the bitrate of the video stream: Matroska keeps it only in optional statistics tags. VOOM
copied those tags into files it converted, so there they describe the old video.

## Decision

1. The probe records `hdr_format`, `interlaced` and `bit_rate` on each video stream that is not
   cover art. HDR and interlacing are signals: when a scan finds none, it records `none` and
   `false`. Bit depth, frame rate and bits per pixel are derived from recorded values.
2. A statistics tag is used only if every video, audio and subtitle stream states a bitrate and
   together they do not exceed the bitrate of the file.
3. Without a usable value, the probe adds up the packet sizes of the video stream. If that fails,
   or takes over two minutes, the bitrate stays unknown and the probe still succeeds.
4. VOOM removes the statistics tags from every stream it encodes, and keeps them on copied ones.
5. `video.bitrate` keeps its meaning, the bitrate of the whole file. The new fact is
   `video.stream_bitrate`.
6. Policies accept decimal numbers. Values are compared as fractions of integers, never as
   floating-point numbers.
7. A comparison with an unknown fact blocks the operation, as before. The reason names the facts
   and advises a rescan. A fact without a comparison is a test for presence and never blocks.

## Consequences

- A file without a usable bitrate is read once more during a scan, without decoding.
- Files scanned earlier need one rescan before a rule can use HDR, interlacing, the stream bitrate
  or bits per pixel (ADR 0131).
- A stale tag that happens to fit the file is still believed.
- The facts are what the file states. Film on DVD can be marked as interlaced.
- Decimals were rejected before, so no accepted policy changes its meaning (ADR 0044).

## Considered & rejected

- **Give `video.bitrate` the stream's bitrate.** verified: ADR 0044 requires an unchanged policy
  source to keep its meaning.
- **Always measure the bitrate.** judgment: cost; it reads every file twice for a value most files
  state.
- **Trust every statistics tag.** verified: FFmpeg 8.1.3 with `-map_metadata 0` copies `BPS` from
  the source to a re-encoded stream.
- **Compare as floating-point numbers.** judgment: a limit such as `29.97` should not depend on
  rounding.
- **Treat an unknown fact as not matching.** judgment: a rule would silently skip files.
