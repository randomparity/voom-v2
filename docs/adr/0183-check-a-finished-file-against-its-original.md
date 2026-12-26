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
   end is a problem of the original, and the check ends there. Packets that an MP4 edit list hides do
   not count.
3. Every video and audio stream of the converted file is decoded to its end. These are problems: an
   error message of FFmpeg, another number of video streams, a video that ends more than 0.5 seconds
   earlier or later, more missing pictures than are shown in 0.5 seconds, no audio although the
   original has some, and an audio track that is like no audio track of the original. Like means:
   its end is within 0.5 seconds, and it starts no more than 0.5 seconds later and has no more than
   0.5 seconds more of pauses. A packet can be a part of a picture, and packets do not show every
   pause. So if pictures seem to be missing, or an audio track of the converted file has more than 0.5
   seconds of pauses, the original is decoded too and its pictures and pauses are measured. An error
   there is a problem of the original.
4. The result is the list of problems and the numbers behind it. No problems means passed. A file or
   tool that could not be used is a failure of the check and not a problem found.
5. `voom original check <path>` requests a check of either file and waits for it. It is a ticket
   without a job and is tried once. The command exits with 2 when there are problems. `voom file
   explain` shows all checks with their commands.
6. The worker protocol goes to version 15.

## Consequences

- The check does not find everything. FFmpeg decodes some damaged pictures without a message. Some
  formats state no length of their own, so a cut file looks complete: transport streams (`.ts`),
  program streams (`.mpg`, `.vob`), Ogg, and MP4 in fragments. A track that was cut
  just where another, shorter track of the original ends looks like that track.
- A recording that begins between two key frames counts as damaged, so it is not replaced.
- FFmpeg may read one file for two hours, as in every other operation. A longer check fails.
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
- **Give each audio track an original track of its own.** judgment: a policy can make two tracks
  from one, for example stereo from surround sound, and often leaves out others of another length.
- **Compare the lengths that both files state.** judgment: a cut file still states its full length.
- **Always decode the original too.** judgment: it doubles the time. Its packets already show where it ends.

## Later decision (2026-12-26, #1310)

A finished audio track is compared with the original's audio tracks one at a time, also by where its
pauses are:

- Only pauses at the places of that original track's pauses count as its pauses, with 0.5 seconds of
  room at each edge. In total 0.5 seconds may lie elsewhere, and all pauses together may be 0.5
  seconds longer than those of the original track.
- A single pause may also be at most 0.5 seconds longer than the pauses of the original track at its
  place together. Otherwise many short pauses close to each other would cover one long loss.
- If the original has several audio tracks and the finished track has more than 0.5 seconds of
  pauses, the pauses of that original track must be there as well, except 0.5 seconds in total.
  Otherwise a loss that lies within the pause of another track would look like that track. Pauses of
  at most 0.1 seconds do not count here: a conversion can make them too short to be measured.

A track that lost its sound where another original track pauses, and only up to 0.5 seconds less or
more, is still not found. The same goes for a track cut at its start just where another track of the
original begins.

## Later decision (2026-12-26, #1314)

FFmpeg may no longer read a file for two hours only: the limit grows with the length that the original
states. See the later decision in [ADR 0179](0179-a-frozen-tool-is-stopped.md).
