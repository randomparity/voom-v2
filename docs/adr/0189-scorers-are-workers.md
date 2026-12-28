# ADR 0189 — Scorers of picture quality are workers

## Status

Accepted (2026-12-27)

## Context

VOOM scored a converted file only while it searched the setting for a goal
([ADR 0176](0176-find-the-setting-for-a-wanted-quality.md)), with two metrics built into the FFmpeg
worker. VMAF does not see banding: 43 episodes converted to 8 bits all reached their VMAF goal, but
their banding rose by 3.9 on average, where about 5 is slightly annoying. Users have different needs, so
they must be able to choose how a file is judged and to add a method of their own.

## Decision

1. A scorer compares a finished file with its original and returns numbers. It is part of an ordinary
   worker with the operation `score_quality`: a separate program that the node agent starts. Only the
   operator can add one, in the agent's configuration.
2. When a worker starts, it lists its scorers: name, version, and for each measure its name, range,
   meaning, and whether higher or lower is better. Scorers that are not part of VOOM need a prefix in
   their name, such as `acme.faces`. A check goes only to a worker that has its scorers.
3. A request names both files, the wanted scorers, and what the conversion changed in the picture on
   purpose. The result has the values in hundredths and optionally the weakest scenes, or the reason
   why a scorer could not score. The control
   plane refuses a result that does not fit what the worker listed. The node agent checks the size and
   hash of both files before and after.
4. A scorer does not know limits and decides nothing. It judges finished files only; the search for a
   goal keeps its built-in metrics.
5. The FFmpeg worker has the scorers `vmaf`, `banding` and `xpsnr`. They use the same contract. It
   tests each when it starts and lists only those that work.
6. `voom quality score` requests a check of a file or of the files of a job, `show` and `list` read
   the stored scores. A new check never replaces an older record. The newest one counts.
7. The original of a check can be a held one ([ADR 0184](0184-replace-originals-with-a-holding-folder.md)).
   It has no location, so the check gets read access to its storage root. A held original is not deleted
   while a check of it waits or runs. A check that has not started counts for seven days only.
8. A worker whose only operation is `score_quality` does not stop the agent when it fails to start or
   ends too often. The agent goes on without it.
9. The worker protocol goes to version 19.

## Consequences

- A new way to judge quality needs no change in VOOM. A scorer must be updated with each protocol
  version, like every worker.
- VOOM cannot tell whether a number is right. It records which version of which scorer made it.
- A scorer has the rights of the agent's user. VOOM does not put workers in a sandbox.
- Scoring reads both files once more. With all three scorers an episode of 22 minutes
  took under five minutes alone, and 43 of them took 85 minutes with four at a time. `vmaf` and
  `banding` look at every third frame, `xpsnr` at every frame.
- Files are compared picture by picture, so both need the same number of pictures. HDR video is not
  scored.
- Nothing acts on the scores yet. Limits in a policy are #1399.

## Considered & rejected

- **Libraries loaded into the control plane.** judgment: a crash would stop everything, and authors
  would be bound to one language. Workers already have a protocol, limits and records.
- **A command line in the policy.** judgment: whoever can write a policy could start any program.
- **Score with plugins during the search too.** judgment: a goal scores up to 160 samples for one file,
  and ADR 0176 rejected separate jobs for that.
- **Compare every frame.** verified: over 43 episodes every third frame changed the average VMAF by
  0.19 at most and the worst scenes by 0.68 at most, in about half the time (FFmpeg 9.0.3, libvmaf 3.2).
- **Put a held original back into the list of locations.** judgment: scans and planning would treat it
  as a file of the library again.
