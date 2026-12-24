# ADR 0171 — Options of one encoder come from a tested list

## Status

Accepted (2026-12-23). Extends [ADR 0049](0049-accelerator-devices-are-worker-resources.md), which
keeps free encoder arguments out of policies, and
[ADR 0170](0170-encoder-settings-with-one-meaning.md).

## Context

Some choices exist in one encoder only, such as `psy-rd` in x265 or variance boost in SVT-AV1 (#1250).
FFmpeg and the encoders often accept an option that they do not know, or cannot use, and only write a
line in their log. Others change nothing and write nothing. Some options read or write files.

## Decision

1. An inline profile can hold a block, and a stored profile a JSON object, with names and values:

   ```
   encoder_options { "psy-rd": "2.0"  "rskip": "1" }
   ```

2. `voom-core` has a list of options for `libx265`, `libsvtav1`, `libaom-av1` and `hevc_nvenc`, with
   the values that each takes. An option gets on the list when real encodes at both ends of its range
   had no complaint from the encoder and at least one of them changed the video. VAAPI and
   VideoToolbox have no list.
3. Everything else is refused when the policy is uploaded or the profile is stored:
   - a name that is not on the list. The message names the profile setting that already controls it,
     or says that it reads or writes files, or lists the names on offer;
   - a value outside the tested ones. Numbers have digits, an optional minus sign and an optional
     fraction only. No value can hold `:` or `=`, which separate options in the argument;
   - an option that needs another one, such as `variance-octile` without `enable-variance-boost`;
   - an option that measurably did nothing with the preset, tune or named settings of the profile.
4. Before a worker first uses a set of encoder arguments that has options, it encodes ten frames of a
   test picture with them. That run is recorded as `settings_check` (ADR 0167). A pass is remembered
   until the worker stops. A failure is not remembered.
5. The log of the test encode and of the real encode is read for signs that an option was not used:
   the messages of FFmpeg about unknown options and values, and warnings of x265 and SVT-AV1 that they
   changed or dropped something. A known warning counts only when the profile sets the option it is
   about. An unknown one of that kind always counts. The job then fails for good with the line of the
   encoder, and the output is discarded.
6. A test encode that fails for another reason, such as a busy GPU, is retried like any failed encode.
7. Options are part of the ID of an inline profile. A profile without options keeps its ID and its
   command.

## Consequences

- The worker protocol is version 11. Control plane, node agents and workers are upgraded together,
  after unfinished media work is drained.
- A new option, a wider range or a newer encoder needs the measurements again. A test encodes with
  every software option at once, so an encoder that drops one fails the test suite.
- A problem that only the real file causes is found after its whole encode. Restoration filtering in
  SVT-AV1, for example, depends on the picture size.
- An option can still change nothing in one file: its value may be what the preset chooses anyway, or
  the content may not need it. VOOM does not detect that.
- libaom and NVENC refuse a wrong option with an error and write no warnings. Where NVENC silently
  lowers a value, only the range on the list protects the user.

## Considered & rejected

- **Pass any option through and rely on the test encode.** verified: with FFmpeg 8.1.3 and x265 4.1,
  `b-adapt=2` without B-frames gives the same video as without it, and no message.
- **Compare the test encode with one without the option.** judgment: a value that equals the choice of
  the preset is legitimate and also gives the same video.
- **Fail on every warning.** verified: x265 4.1 warns about its rate control for every profile with a
  `codec_level`, whatever the options.
- **Check only in the test encode.** judgment: warnings that depend on the picture size would be missed.
- **NVENC `refs` above 4 and SVT-AV1 `tile-rows` 6.** verified: with FFmpeg 8.1.3 on an RTX A6000 and
  SVT-AV1 3.1.2 they gave the same video as 4 and 5, and no message.
- **`dynamic-rd`, `hme`, `selective-sao`, `ipratio` and others.** verified: they changed nothing in the
  measured encodes, or the encoder turned them off.
