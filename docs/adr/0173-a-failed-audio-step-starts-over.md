# ADR 0173 — A failed audio step starts over in a new folder

## Status

Accepted (2026-12-24). Changes one rule each of
[ADR 0042](0042-atomic-audio-extraction-publication.md) and
[ADR 0172](0172-one-more-attempt-after-a-crash.md).

## Context

An audio extraction or added audio track that failed once could never run again (#1264). ADR 0042
allows no second encoder until something proves that the first one stopped writing. Nothing gives
that proof: no command and no part of a run records it. Every later attempt was refused, also in
later runs over the same file. The refusal was an error of the request for work, which stops the
node agent, so the whole run stopped with it.

The rule protects against an old encoder that still writes. Two other rules already do that. Each
generation of an attempt writes to its own folder, and a completion counts only for the lease that
holds the claim of the operation.

## Decision

1. When an operation is still `planned` and the lease of its current attempt has ended, the next
   step for the same output starts a new generation. The same transaction marks the old attempt as
   `quarantined`, clears its claim, and claims the operation for the new lease. No proof is needed
   that the old encoder has stopped. ADR 0043 already allows this for an added track.
   An added track also follows a newer scan of the same file version, because its operation names
   the scan it was planned from.
2. While the lease of the attempt is held, a second encoder is refused.
3. An operation that is already being published keeps its rules. It is finished, recovered or
   abandoned, and no new encoder starts before that.
4. A refused audio step fails alone, with class `commit_failure`. The node agent goes on with other
   work.
5. A crash of an audio step that is still `planned` is tried once more, like that of other steps.

## Consequences

- An encoder that outlives its lease can still use CPU and disk for a while. It can neither change
  nor publish the new output.
- The node agent removes the unfinished files of an attempt that it reports as failed. When the
  agent itself was killed or lost its lease, the old folder `operation-…/generation-…` stays in the
  staging root.
- Steps that were stuck by the old rule run again without any repair of the database.
- The recorded quiescence acknowledgement of ADR 0042 is no longer needed to go on.

## Considered & rejected

- **Give operators a command that records the proof.** judgment: it asks a person to repair every
  crash by hand, and the proof protects nothing that the folders and the claim do not.
- **Wait until the old encoder is known to have stopped.** verified: a node that went away cannot
  answer, and `acknowledge_quiescence`, the only record of such proof, has no caller outside tests.
- **Leave the refused step ready and try later.** judgment: an operation that waits for a person
  would keep the run waiting without an end.
