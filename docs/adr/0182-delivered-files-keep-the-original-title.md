# ADR 0182 — Delivered files keep the title of their original

## Status

Accepted (2026-12-25)

## Context

Each step puts its ticket number and settings into the name of its result, and the next step takes
its name from that. Delivery kept the last name, for example `t124-t119-Film.slow.hevc.mkv`. Media
servers do not recognize such a title, and subtitles and other files beside the original no longer
match it. The approved design for replacing originals needs the exact title.

## Decision

1. A converted file is delivered under the title of the first version of the file, with the ending
   of the result. The title is not changed, also when it names the old codec.
2. If the name is taken, the next free one of `Film.2.mkv`, `Film.3.mkv` and so on is used.
3. A name is not taken when a file with exactly the bytes of the result is there and no other result
   is recorded under it. That file is left from an interrupted delivery of the same result.
4. Results without an earlier version, such as extracted audio, keep their own names and still fail
   on a taken name. Names in the staging folder do not change. The search for deliveries
   that an old version of VOOM interrupted (ADR 0143) still uses the old names.

## Consequences

- The name no longer shows the settings. `voom file explain` shows them.
- Converting a file again into the same folder adds `Film.2.mkv` beside the first result.
- If someone removes `Film.mkv` between an interrupted delivery as `Film.2.mkv` and its repetition,
  the result is delivered as `Film.mkv` and `Film.2.mkv` stays as an unrecorded copy.
- Two files with the same title, folder and result bytes that finish at the same moment can choose
  the same name. One of them then fails when its address is recorded, and a resumed run delivers it.

## Considered & rejected

- **Record the chosen name before the bytes are moved.** judgment: it needs new state in a delivery
  path that is to move to the node agent (ADR 0050, #528). The bytes already identify the file.
- **Fail when the name is taken.** judgment: `Film.mp4` and `Film.avi` in one folder would stop a
  library run.
- **Put the codec or resolution into the name.** judgment: files beside it would not match.
