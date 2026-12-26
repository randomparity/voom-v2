# ADR 0179 — A frozen tool is stopped after ten minutes

## Status

Accepted (2026-12-24)

## Context

SVT-AV1 can freeze at the end of a file and never return
([upstream issue](https://github.com/AOMediaCodec/SVT-AV1/issues/3462)). The worker sends progress
messages by a timer, so the control plane sees a running job. Only the limit of two hours for one
tool run ended it.

Measured with FFmpeg 8.1.3 on Linux: a frozen FFmpeg that still prints its status line uses 0.07
seconds of processor time in ten minutes, and 0.4 seconds with NVENC. It moves about 240 bytes per
second. Copying a stream at 0.6 MB per second uses about 0.5 seconds, so processor time alone does
not tell a slow copy from a frozen tool.

## Decision

1. On Linux, the ffmpeg worker watches each FFmpeg and ffprobe run that it starts through its shared
   runner. A tool that in ten minutes uses less than two seconds of processor time and also reads
   and writes less than 2000 bytes per second is stopped.
2. The run and the job fail with "ffmpeg froze". This is a failure like any other of the tool, so the
   job is tried again.
3. A process that cannot be observed, that is paused, that has a thread waiting for storage, or that
   does not run the tool itself is not judged. The limit of two hours stays for all runs.
4. The limits are fixed and not a setting.

## Consequences

- A slow encode is not stopped, however long a single frame takes, because it uses the processor. A
  slow copy is not stopped, because it moves data.
- macOS does not show how much data a process moves. A freeze there still lasts until the two-hour
  limit.
- Writing a large finished file out to a slow share can take long without any sign of work. It is not
  stopped. Storage that does not answer at all also lasts until the two-hour limit.
- A wrapper that starts FFmpeg elsewhere, such as the container setup, uses no processor time itself.
  A freeze behind it still lasts until the two-hour limit.
- A tool that is stuck in an endless loop uses the processor and is not noticed.
- The check that compares copied audio packets reads the output of ffprobe itself and is not covered.

## Considered & rejected

- **Read the progress output of FFmpeg.** judgment: it stands still during a slow start and while the
  end of a file is written, needs another option in every command and does not exist for ffprobe.
- **Stop sending progress messages when nothing happens.** judgment: the control plane would then see
  a silent worker and not the cause.
- **A shorter limit for a whole run.** judgment: no fixed time fits both a sample and a long film.

## Later decision (2026-12-26, #1314)

The limit of two hours stopped tools that worked on long films. It now grows with the work, on every
system:

- FFmpeg and ffprobe get two hours for every started five minutes of media, and at most a week. That
  is 24 times the length, so a film with 24 pictures per second can be encoded at one picture per
  second. Media without a known length keep two hours. Media that state a shorter length than they
  have get only the time for that length, for example transport streams that were joined.
- mkvmerge gets two hours for every started 8 GB of its source, which is about 1.1 MB per second for
  reading and the same for writing.

Where this decision says that a freeze lasts until the two-hour limit, it now lasts until that longer
limit: two days for a film of two hours. The same holds for the two hours of the check of a finished
file (ADR 0183). The limit is not a setting.
