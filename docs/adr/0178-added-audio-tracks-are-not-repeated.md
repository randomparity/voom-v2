# ADR 0178 — Added audio tracks are not repeated

## Status

Accepted (2026-12-24). Adds to [ADR 0026](0026-audio-synthesis-downmix.md), which does not say what
a repeated run does.

## Context

`synthesize audio` had no work only when its filter selected nothing. Each new run of the same policy
therefore added the same track again. When the filter also selected the added track, the next run was
refused instead, because that track cannot be mixed down to its own channel count.

## Decision

1. A selected audio track is a source only while the file has no matching track for it.
2. A track matches when it has the target codec, the target channel count, and the language and the
   commentary role of the source. A missing language counts as `und`, a missing role as no commentary.
3. Within one step, one existing track answers for one source. A source first takes a track with its own title, which
   an added track inherits, and then any other.
4. A track that answers for a source is not a source itself, also when the filter selects it.
5. When no source is left, the operation has no work and the plan says so.

Only the facts of the file are used, not the records of earlier runs.

## Consequences

- The rule also holds after a new scan, in a new database and for tracks made by other tools.
- A stereo track that was in the file from the start can answer for a surround track of the same
  language. No second one is added, even if the two hold different mixes or the stereo track is an
  audio description, which the recorded facts do not tell apart.
- A policy that converts all audio to one codec and adds a track in another still adds one in every
  run, because it converts the earlier one first. The sample policy for a whole library did this. It
  now adds the stereo track in E-AC-3, the codec of its conversion.
- Each step looks only at its own sources. When two steps add the same kind of track for different
  sources of one language and role, the track of the first step answers for the source of the second.
  When a step also selects a track that another step added, such as an added 5.1 track as a source
  for stereo, it adds one more track in the next run. A narrower filter avoids both.
- A step that was planned by an earlier version and would repeat a track is refused when it starts.
  A new run plans it correctly.
- With another target codec or channel count a further track is added. The earlier one stays.
- Tracks that earlier versions added twice stay in the file. A filter that selects the extra one is
  refused as before, because it cannot be mixed down to its own channel count.

## Considered & rejected

- **Use the recorded lineage of added tracks.** judgment: it is lost with a new scan or another
  database, and then the track would be added again.
- **Require the same title.** judgment: a policy that sets or clears titles would add a new track in
  every run.
- **Leave it to the filter of the policy.** judgment: a filter looks at one track and cannot ask
  whether another one exists.
