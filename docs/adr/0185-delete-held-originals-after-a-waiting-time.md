# ADR 0185 — Delete held originals after a waiting time, and replace originals during a run

## Status

Accepted (2026-12-25)

## Context

Replaced originals are held in `.voom-held` (ADR 0184), where they use as much space as before.
Somebody who converts a whole library for the first time needs that space while the run goes on. A
command after the run comes too late, and nobody can watch every file.

Free space is known only on the node that owns the storage (ADR 0050).

## Decision

1. A held file is due when the days in `hold_originals_days` of its library root are over. They
   count from the replacement, or from the undo for a converted file. The number that is set now
   applies, also to files that were held before. Without a number nothing is due.
2. Only a run and `voom original purge` have due files deleted. A run asks when it starts more
   files, and tries a file again after one day if it could not be deleted. The command tries all.
3. The agent of the owner node deletes. It reads the file that stays and the held file to their ends
   and compares both hashes with the recorded ones. If one is missing or different, or cannot be
   read, it deletes nothing and the replacement keeps the reason. It gets one file at a time, and
   none while files wait to be moved.
4. The other due files wait with `deletion_requested`. Whether a file may be deleted is decided when
   the agent gets it: its holding time must still be over, and a lock on it refuses the deletion.
   Until then it can be locked or put back. Only for the one file that the agent has are a new lock
   and an undo refused.
5. `compliance execute --replace-originals` replaces each original after all phases of its file, as
   `voom original replace` does, with the same conditions. It does so only if this run, or the
   interrupted run that it resumes, made the converted file. The file keeps its place in the file
   window until that is done. The result lists every original that the run tried to replace under
   `replacements`, with the reason if it was not replaced. Such a file does not fail the run. The
   run does not start if a library root of its files has no holding time.
6. The agent reports the size and the free space of its storage roots when it asks for work. A run
   starts no more files while the library root of an original, or the root that contains
   `--output-dir`, has less than 5 % free. It first lets active files finish and waits for deletions
   in the same library root. If that does not help, it ends as failed with the free space and what
   held files use, and can be resumed. A report older than one hour does not count.
7. A safety policy with `backup_required` allows a run if every library root of its originals has a
   holding time. This replaces decision 2 of ADR 0181. A run with `--replace-originals` also needs
   the commit mode `replace`.
8. The worker protocol goes to version 17.

## Consequences

- After the deletion the converted file is the only copy, and the replacement cannot be undone.
- A shorter holding time makes files due that were replaced under a longer one.
- Reading both files takes minutes for a film on a network share. The agent moves and deletes one
  file at a time.
- An undo that is refused, for example during a scan, does not keep a file whose holding time is
  over. It can be deleted before somebody tries again.
- If two library roots are on the same disk, a run does not wait for deletions in the other one.
- If nobody runs a job or the command, held files stay. `held_until` is the first day a file can be
  deleted, not the day it will be.
- A file that was converted twice keeps the first result as the file that must stay. Where that
  result is gone, the original is not deleted, and the reason says so.
- A run whose files need no conversion also stops when storage is low, because that is known only
  after a file has started.
- 5 % is a margin and not a promise: files that are active when the limit is reached still write
  their results.
- A run without `--replace-originals` is allowed by `backup_required` too, because it changes no
  original.
- Files that finished before a run was interrupted are not replaced when it is resumed, and neither
  are originals that an earlier job converted. `voom original replace --job` does it.
- If the storage of one root does not answer, the agent reports no free space for any root until it
  does. After an hour a run then no longer stops for low storage.

## Considered & rejected

- **Take all due files out of the user's reach at once.** judgment: hundreds of films can wait for
  hours, and somebody who sees the mistake could not stop it with a longer holding time.
- **Delete due files in the background.** judgment: files would be deleted at a time nobody chose.
- **Compare only the size of the held file.** judgment: undo can hold a file that somebody edited, and
  its size can be the same.
- **Delete originals early when storage is low.** judgment: the waiting time is what the user was
  promised.
- **Pause a run until there is space.** judgment: it can wait for days without anybody noticing, while
  a failed run says why and can be resumed.
- **Measure the free space in the control plane.** judgment: it need not have the storage (ADR 0050).

## Later decision: a resume replaces the originals of finished files (2026-12-27, #1339)

Files that finished before a run was interrupted needed `voom original replace --job`, and nothing
said so. A resumed run with `--replace-originals` now replaces them as well, one after the other,
before it starts with the other files. They stay finished: nothing is delivered again, and they take
no place in the file window. The conditions for the replacement are the same as before. Files that a phase blocked, and files that the resume
leaves out, keep their originals.
