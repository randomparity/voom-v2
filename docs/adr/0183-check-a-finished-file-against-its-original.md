# ADR 0183 — Check a finished file against its original

## Status

Accepted (2026-12-25)

## Context

An original may be moved away only when its replacement is complete. `verify_artifact` compares size,
hash and container of a file. Nothing decodes a finished file to its end, and FFmpeg ends without a
failure when it reads a cut or a partly damaged file.

Measured with FFmpeg 8.1.3: the content of 45 healthy originals ended within 0.03 seconds of the
length that they state, and 44 converted files ended within 0.06 seconds of their originals, also
with a changing frame rate and with tracks that begin late.

## Decision

1. A new operation `check_finished_file` compares one converted file with its original. It changes no
   file. The FFmpeg worker of the node that owns both files runs it.
2. The original must still have the size and hash of its scan. All its packets are listed without
   decoding. An error, a missing length, or content that ends more than 0.5 seconds before the stated
   length is a problem of the original, and the check ends there.
3. Every video and audio stream of the converted file is decoded to its end. These are problems: an
   error message of FFmpeg, another number of video streams, a video that ends more than 0.5 seconds
   earlier or later, more missing frames than are shown in 0.5 seconds, no audio although the
   original has some, and an audio track that ends within 0.5 seconds of no audio track of the
   original.
4. The result is the list of problems and the numbers behind it. No problems means passed. A file or
   tool that could not be used is a failure of the check and not a problem found.
5. `voom original check <path>` requests a check of either file and waits for it. It is a ticket
   without a job and is tried once. `voom file explain` shows all checks with their commands.
6. The worker protocol goes to version 15.

## Consequences

- A cut or damaged original is never a reason to accept a damaged result.
- Decoding takes time: measured at 9 to 11 times playback speed with four threads. Reading the
  original takes as long as a copy of it.
- An FFmpeg worker needs `check_finished_file` in its configured operations. Without such a worker
  the command says so and requests nothing.
- Control plane, agents and workers must be updated together, as with every protocol version.
- The check does not judge the picture, subtitles or tags, and does not know which tracks a policy
  meant to keep.

## Considered & rejected

- **A deeper level of `verify_artifact`.** judgment: that operation knows one file and runs in a
  worker without FFmpeg.
- **Trust the exit status of FFmpeg.** verified: it is zero for a file with overwritten data in its
  middle (FFmpeg 8.1.3).
- **Compare the lengths that both files state.** judgment: a cut file still states its full length.
- **Decode the original too.** judgment: it doubles the time. Its packets already show where it ends.
