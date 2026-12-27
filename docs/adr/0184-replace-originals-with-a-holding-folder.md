# ADR 0184 — Replace originals with their converted files, and hold the originals

## Status

Accepted (2026-12-25)

## Context

VOOM only adds files (ADR 0050, ADR 0074). A library therefore grows with every conversion until
somebody moves files by hand, and a file moved by hand makes the next scan fail or lose its history.

A converted file can be compared with its original (ADR 0183), and scans leave out the folder
`.voom-held` (ADR 0181).

## Decision

1. `voom original replace`, `undo` and `list` work on one file, or on all files of a job. Nothing is
   replaced without such a command, and only in a library root with a holding time of at least one
   day (`--hold-originals-days`, 30 if no number is given). New roots have none.
2. The converted file must be what a job left after all phases of its policy. A file that a phase
   made before a later one failed does not replace an original. It must pass the check of ADR 0183,
   and have as many audio and subtitle tracks as the original, unless a remux step between the two
   chose the tracks.
3. The converted file gets the folder, name, date and permissions of the original, with its own file
   name extension. The original goes to `.voom-held` in the same library root.
4. The control plane decides and records one row per replacement in `original_swaps`. The agent of
   the node that owns the files moves them. It copies the converted file beside the original and
   reads the copy back before it moves anything. No step overwrites a file: a move to a name that a
   file has is refused by the file system.
5. The agent reads from the files which steps are done, so it can be stopped anywhere and start the
   task again. If it cannot finish, it puts the files back and the replacement is `refused`. If that
   is not possible either, the replacement is *stuck*: both files are there, with the reason and their
   places in the record. A stuck one is tried again only when a user repeats `replace` or
   `undo`, under the same conditions as a new one. A share can report an error for a change that it
   made, so after an error the agent never removes one of two names of a file: it looks whether the
   move was made, and otherwise reports the replacement as stuck.
6. A replacement or undo is refused while a scan of the library root, a lock, or other work on the
   file is active. While files are moved, a scan and a lock are refused. A stuck replacement refuses
   locks, but not scans.
7. Undo moves the converted file to `.voom-held` and the original to its old place. The database
   retires every version that was made from the original, also by runs after the replacement, so
   later runs work on the original again and leave it alone unless they get `--retest`.
8. The worker protocol goes to version 16.

## Consequences

- Held originals use as much space as before. ADR 0185 has the ones deleted whose holding time is
  over.
- The agent holds the only copy of an original, now under another name. A backup that skips hidden
  folders does not have it.
- If a remux step ran, VOOM does not compare the number of tracks.
- A file can be replaced once. The original of a file that was replaced and then converted again
  stays held, and the second conversion is refused as a replacement until the first is undone.
- Work of a job that is still open refuses the replacement, also when nothing runs that job. Cancel
  such a job first.
- Undo holds whatever file it finds at the converted file's place, also one that somebody edited.
- A new job is not refused while files are moved. Its step for that file can fail because the file is
  not at its place then; no file is lost.
- Undoing a replacement that got stuck before the converted file was moved leaves that file in the
  output folder, and so does the result of a run after the replacement. The database forgets where
  such a file is, so a scan that covers that folder takes it in as a new file.
- An undo whose held original is missing changes nothing, and the replacement stays `held` with the
  reason. If the converted file is missing too, for example because the storage is not mounted, or if
  an earlier undo had already moved it, the replacement is stuck.
- An undo is refused while another file has the title of the converted file, or a new file is at the
  path that the command names.
- Files whose names leave no room for the addition of the holding folder are refused.
- An original with more than one hard link is refused, because its other names would keep it.

## Considered & rejected

- **Move files from the control plane.** judgment: only the agent of the owner node sees the files
  (ADR 0050).
- **Rename the converted file instead of copying it.** judgment: it can be on another file system, and
  a copy leaves the delivered file in place until everything is done.
- **Hold originals in a separate library root.** judgment: on another file system every move is a copy
  of the whole original.
- **Have the agent try a stuck replacement again by itself.** judgment: it would move files at a moment
  nobody chose, perhaps during a scan, and the cause usually needs a person.
- **Record the moves as events.** judgment: the row has the same facts, and `voom file explain` shows it.

## Later decision: a run with nothing to do finishes no file (2026-12-27, #1355)

- Point 2 counted the version that a run began with as its result if the run made no new one. So a file
  that an earlier job had left half converted became replaceable once a new run had skipped it.
- Only a job that made the version counts now, or a resume of that job, which has its rows. A file that
  a resume left out (ADR 0009) does not count either.
- To replace such a file, resume the job that made it. If that job cannot finish the file, for example
  because its policy blocked it, VOOM does not replace the original with this version, also when a run
  with another policy has nothing to do for it.
- The same holds for a version from a phase that mixed several steps, if the phase also had
  `verify artifact`, or if another step of it failed. Its row does not name the version that the phase
  made.
