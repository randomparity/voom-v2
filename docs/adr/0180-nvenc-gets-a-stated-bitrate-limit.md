# ADR 0180 — NVENC gets a stated bitrate limit

## Status

Accepted (2026-12-24).

## Context

`hevc_nvenc` picks the lowest HEVC level that fits the picture when the command states no level. It
then keeps to the bitrate limit of that level in the Main tier, whatever quality is asked for: about
12 Mbit/s for 1080p film (Level 4.0) and 25 Mbit/s for 4K film (Level 5.0). A video that needs more
got a lower quality than its policy asked for, without a message, and a quality target could be
reported as out of reach.

## Decision

1. The ffmpeg worker passes `-maxrate` to `hevc_nvenc` when the policy states neither `maxrate_kbps`
   nor `codec_level`: `30M` for an encoded picture of at most 2,228,224 pixels, the largest of
   Level 4, `100M` up to 8,912,896 pixels, the largest of Level 5, and `240M` above.
   Tune `lossless` gets none, because NVENC ignores it there.
   A frame rate that needs a level above 5.0 for the small pictures, or above 5.2 for the larger
   ones, gets the next higher limit, because NVENC itself allows more there. For 1080p and 4K that
   is above about 128 pictures per second.
   For a video with a changing frame rate the rate counts that FFmpeg gives to the encoder.
2. The size counts after scaling. The test encodes of a quality target get the same limit.

## Consequences

- Measured with FFmpeg 8.1.3 on 480p to 8K, 8-bit and 10-bit, tunes `ull` and `uhq`: 1080p film stays
  at Level 4.0, 1080p at 60 pictures per second at 4.1, 4K film at 5.0 and 8K film at 6.0. Pictures
  of 720p and smaller get Level 4.0 instead of a lower one.
- The stream usually carries the High tier, also when it needs far less than the limit. A
  player that accepts only the Main tier needs a policy with `codec_level`, or with a `maxrate_kbps`
  within the Main tier of the level, 12000 for 1080p film.
- With an ordinary quality number (`cq` 30) the size of the file is practically the same as before.
  Videos that hit the old limit become larger and better.
- A 1080p video that would need more than 30 Mbit/s, or a 4K video above 100, is still limited. For
  1080p a policy can state up to 100 Mbit/s.
- The recorded command shows the limit. Files that count as done are not converted again.
- An original that was kept because the old limit made its target impossible stays kept, because only
  the video settings of the policy are compared. A run with `--retest` tries it again.

## Considered & rejected

- **`-tier high` alone.** verified: level and bitrate did not change (FFmpeg 8.1.3).
- **`-level 5.1`.** verified: it raises the limit, but the encode fails for a picture of 8192x4320,
  and every video would claim to need a 4K player.
- **`100M` for every picture.** verified: 1080p film then carries Level 5.0 High instead of 4.0.
- **Also state `-bufsize`.** verified: level and bitrate were the same with and without it.
