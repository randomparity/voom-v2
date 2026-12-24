# ADR 0172 — Try a step once more after a crash

## Status

Accepted (2026-12-24).

## Context

A workflow step had one attempt. A crash of FFmpeg or of a worker failed the file for the rest of the
run, and a worker crash failed every file that the worker was busy with, although the node agent
starts the worker again (#1261). The code could already repeat a step, but its rule covered every
class for which a new attempt might help. That includes `external_system_unavailable`, which an
ordinary error exit of FFmpeg gets, so a file that FFmpeg cannot convert would be converted twice.

## Decision

1. A workflow step has two attempts.
2. Only `worker_crash` uses the second one, and a lease that expires because its node went away. Any
   other failure is final at once. `FailureClass::is_retried_automatically` holds this rule for
   every ticket.
3. A step for which no worker can be chosen fails at once. It never ran, so nothing crashed.
4. A crash is final when a new attempt cannot start from the beginning:
   - an output of the step is already being published, since the owner may still apply that commit;
   - the step is an audio extraction or an added audio track. Their ledger admits no second encoder
     until the first one is reconciled ([ADR 0042](0042-atomic-audio-extraction-publication.md),
     [ADR 0043](0043-recoverable-audio-synthesis-lineage.md)).
5. `FailureRetryClass` stays. It says whether a new attempt could help, and sets the severity and
   priority of the issue that a failure opens.

There is no setting for the number of attempts.

## Consequences

- A file that always crashes its tool is tried twice. If it ends the whole worker, it can end the
  other steps of that worker twice, and those then fail too.
- The second attempt starts the step again from the beginning and replaces the unfinished file.
- A step waits up to 10 seconds before its second attempt.
- Errors of the control plane that have no class of their own are recorded as `worker_crash`, so they
  are tried again too.
- A passing fault with another class still fails its file, such as a GPU without a free session.
  Resume the job to try these files again.
- Scans keep one attempt.
- Steps created before the upgrade keep their one attempt.

## Considered & rejected

- **Repeat every class that a new attempt might help.** verified: `FfmpegError::FfmpegFailed`, the
  error of an ordinary FFmpeg exit, maps to `external_system_unavailable`, which is in that group.
- **Start a new generation of a crashed audio step.** verified: ADR 0042 allows a new generation of
  an extraction only with proof that the old encoder stopped writing. That is a change of its own.
- **A setting for the number of attempts.** judgment: nobody asked for it, and a second crash of the
  same step points to the file or the setup.
- **Repeat a step for which no worker can be chosen.** judgment: a full worker and a missing GPU
  already have waits of their own, and what is left is a worker that does not exist.

## Later decision: audio steps start over too

[ADR 0173](0173-a-failed-audio-step-starts-over.md) replaces the second case of point 4. A crash of
an audio extraction or an added audio track is tried once more, unless its output is already being
published.

The review of this change also settled two cases. When the job is already closed, a crash is final,
because nothing would run the second attempt. When the node of the step never comes back, the step
waits for it until the job is cancelled, like every other step of that node.
