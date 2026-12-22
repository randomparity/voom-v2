# ADR 0159: Assign accelerators when an owner node acquires a transcode

## Status

Accepted

## Context

ADR 0049 makes the scheduler choose an accelerator and send its assignment with the work. ADR
0075 later moved media work to the storage owner's agent, which takes tickets through remote
acquire. That path never chose a device, so owner-node NVENC work reached the worker without an
assignment and was rejected (#1167).

The assignment depends on which worker acquires the ticket. It cannot be written to the ticket,
because a retry may go to a worker with a different device. ADR 0073 requires a replayed
dispatch payload to equal the ticket payload, which rules out adding it anywhere else.

## Decision

Remote acquire matches an owner-node transcode to the acquiring worker's declared device, using
the same matcher as the bundled executor. It writes the assignment only to the dispatched copy
of the payload.

This supersedes one rule of ADR 0073. For owner-node transcodes, the dispatched payload without
its `hardware_assignment` must equal the ticket payload, and the assignment must name the
leasing worker's device. Every other payload keeps strict equality.

For owner-node transcodes it also narrows two rules of ADR 0049:

- **§6:** workers declaring different session limits for one device are held to the lowest
  limit. The ticket is not rejected.
- **§10:** a ticket whose owner node has never declared a suitable worker still fails with
  `NO_ELIGIBLE_WORKER`. If a suitable worker exists but is unavailable, the ticket waits for the
  agent with no recovery timeout, like other owner-node work.

The remaining decisions in both records still apply.

## Consequences

- Device-bound tickets are leased only to a compatible device, and software tickets only to an
  unbound worker.
- VAAPI and VideoToolbox work follows the same path. #1165 owns VAAPI coverage.
- A ticket can wait indefinitely for a device that has been removed. Cancelling the job ends it.
- No schema, migration or wire change.

## Considered & rejected

- Write the assignment to the ticket. judgment: ties a retry to the first worker's device.
- Re-run the matcher on replay. judgment: a later matching change would reject valid stored
  responses.
- Apply the 15-minute recovery clock. verified: the executor stops re-reading a ticket once it is
  held, so the clock would cover only a device missing at that instant, and a ticket acquired
  between passes would leave its clock running and fail the job.
