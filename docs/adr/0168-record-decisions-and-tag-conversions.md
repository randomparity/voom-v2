# ADR 0168 — Decisions are recorded and converted files are tagged

## Status

Accepted (2026-12-23).

## Context

VOOM could not say why it changed, skipped or blocked a file. The compliance report is rebuilt from
the file as it is after the run, so it cannot show the facts that a decision used (#1247). A job got
its policy version only when its run finished. A converted file on its own said nothing about the
policy and settings that made it.

## Decision

1. The control plane stores one row for each file, phase and policy statement when it plans the
   phase. The row has the policy version, the scan facts used, each condition with the value it saw
   and its result, the outcome with its reason, and for video the settings after profile and
   defaults are applied. Files that are skipped or blocked get rows too.
2. The planner returns these decisions beside the plan. Plans and plan hashes do not change.
3. A job stores its policy version when it starts.
4. `voom file explain "<path>"` and `voom file explain --record <id>` read the stored rows. They show
   the file's versions back to the original and, newest first, each run with its decisions, work,
   attempts, failures and commands (ADR 0167). They change nothing.
5. FFmpeg and mkvmerge write up to four entries into each file they make: `VOOM_VERSION`, `VOOM_POLICY`,
   `VOOM_ENCODER` and `VOOM_RECORD`. The record is the ticket ID, which `--record` takes. The entries
   hold no paths or host names. The control plane sets them when it hands out the work.
6. In MP4 the entries go into the `grouping` field. Its other text is kept, and entries of an earlier
   conversion are replaced.
7. `VOOM_ENCODER` describes the video. A step that copies the video keeps it, and extracted audio has
   none.
8. ADR 0161 also applies to the output of `voom file explain`: it contains local paths and is only
   for the operator.

## Consequences

- The worker protocol is version 8. Control plane, node agents and workers are upgraded together,
  after unfinished media work is drained.
- Files and runs from before the upgrade have no decisions and no tag. `voom file explain` shows
  what exists.
- Statements that lead to one remux share its outcome, reason and settings, also a statement that
  the file already met.
- A phase that VOOM refuses to run as planned still has its decisions. They say `run` although
  nothing ran. If the planner itself fails, there are none. In both cases the reason is in the output
  of the command that started the run, and the job's `job.failed` event holds the reason of its first
  failure.
- A remux drops other container tags of the source, such as a comment, as it did before.
- The workers can tag MP4 files, but the control plane currently asks only for Matroska video files.
- The same conversion made by two jobs gives files with different bytes, because the record differs.
- Reused audio (ADR 0109) keeps the record of the job that made it.
- The tag of a remux is a temporary file that mkvmerge reads. To run a recorded mkvmerge command
  again, leave out `--global-tags` and the file after it.
- Rows are kept until someone deletes them. Each run adds rows for each file, also when nothing in
  the file changes.

## Considered & rejected

- **Rebuild the decision when someone asks.** judgment: the file, its facts and the policy may have
  changed since, so the answer could be wrong without any sign of it.
- **Put the decisions in the plan.** judgment: plan hashes would change, and with them the identity
  of finished work.
- **Write free-form entries in MP4 with `-movflags use_metadata_tags`.** verified: with FFmpeg 8.1.3
  the output of a file with cover art has no cover art, and FFmpeg exits with code 0.
- **Use the MP4 comment field.** judgment: people and other programs use it more than `grouping`.
- **Tag the file after the conversion.** judgment: the file is hashed right after the conversion, so
  a later change would need a second write and hash of the whole file.
