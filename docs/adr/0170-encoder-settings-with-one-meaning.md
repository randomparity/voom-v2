# ADR 0170 — Encoder settings that mean the same on every encoder

## Status

Accepted (2026-12-23).

## Context

A policy could choose an encoder, a preset, a tune and a quality number, and nothing else (#1249).
Other common choices, such as how far the encoder looks ahead or how high the bit rate may go, have a
different name, scale and default in every encoder. ADR 0049 keeps free encoder arguments out of
policies, because VOOM cannot check them.

## Decision

1. A policy and a stored profile can set `lookahead_frames`, `b_frames`, `keyframe_seconds`,
   `maxrate_kbps` with `bufsize_kbps`, `adaptive_quantization` and `adaptive_quantization_strength`.
   Each name has one meaning. The worker turns it into the arguments of the encoder.
2. The list of encoders in `voom-core` says which settings each encoder supports, and with which
   limits. A setting is listed only after a real encode showed that it changes the video:

   | | `libx265` | `libsvtav1` | `hevc_nvenc` | `libaom-av1` | VAAPI, VideoToolbox |
   |---|---|---|---|---|---|
   | `lookahead_frames` | 10–250 | – | 10–50 | 10–48 | – |
   | `b_frames` | 0–8 | – | 0–4 | – | – |
   | `keyframe_seconds` | 1–60 | 1–60 | 1–60 | 1–60 | – |
   | `maxrate_kbps`, `bufsize_kbps` | yes | yes | yes | – | – |
   | `adaptive_quantization` | off, spatial | – | all | – | – |

3. Anything else is refused when the policy is uploaded or the profile is stored. So are
   combinations that the encoder refuses or silently ignores:
   - `maxrate_kbps` without `bufsize_kbps`, and the reverse. The ceiling is 100 to 100,000, and the
     buffer half to ten times the ceiling;
   - `b_frames` with the `libx265` preset `ultrafast` or tune `zerolatency` when the default
     lookahead is not longer than the B-frames, unless `lookahead_frames` is set too;
   - lookahead, B-frames and adaptive quantization with the NVENC tune `uhq`;
   - a ceiling and adaptive quantization other than `off` with the NVENC tune `lossless`.
4. Adaptive quantization strength is 1 to 15 on every encoder, and 8 is the encoder's own default.
   For `libx265` it is divided by 8, for NVENC it is passed on as it is.
5. `keyframe_seconds` becomes a number of frames with the frame rate that the worker's FFprobe
   reports. The planner blocks a file whose scan found no frame rate.
6. An absent setting leaves the choice to the encoder. It does not change the command or the ID of
   an inline profile, so existing profiles stay as they are.

## Consequences

- The worker protocol is version 10. Control plane, node agents and workers are upgraded together,
  after unfinished media work is drained.
- Adding an encoder or widening a limit needs a real encode first.
- `keyframe_seconds` is the longest distance. The encoder also places keyframes at scene changes. In
  a file with a changing frame rate the distance in seconds varies.
- The same strength number gives a similar, not an equal, effect on `libx265` and NVENC.
- `temporal` on NVENC changes only some content.
- A `maxrate_kbps` above the limit of the chosen `codec_level` is lowered by `libx265`, which only
  prints a warning.
- The ceiling holds over the buffer, not in every second. NVENC goes above it at the start of a file:
  hard test content reached two to three times the ceiling in the first second and kept to it on
  average after about five.
- A setting does not make a finished file count as unfinished.

## Considered & rejected

- **Pass encoder arguments through.** judgment: ADR 0049; settings for one encoder follow in #1250
  as a checked list.
- **`lookahead_frames` for SVT-AV1.** verified: with SVT-AV1 3.1.2, 32 frames or more gave the same
  file as the default, and fewer nearly doubled its size.
- **`keyframe_seconds` for VAAPI and VideoToolbox.** judgment: the design listed it, but no such
  hardware was available, and nothing is offered untested.
- **`maxrate_kbps` alone.** judgment: encoders choose very different buffers, so the same ceiling
  would mean different things.
- **The scales of the encoders for strength.** judgment: the same number would be weak on one encoder
  and very strong on another.
