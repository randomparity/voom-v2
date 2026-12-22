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

A ticket whose owner node has never declared a worker that could run it fails with
`NO_ELIGIBLE_WORKER`, as ADR 0049 §10 already requires for bundled dispatch.

## Consequences

- Device-bound tickets are leased only to a compatible device, and software tickets only to an
  unbound worker. The exception is a ticket whose requirement cannot be derived: any worker may
  lease it, without an assignment, and fail it.
- VAAPI and VideoToolbox work follows the same path. #1165 owns VAAPI coverage.
- Two owner-node behaviours that predate this record are unchanged. Session capacity uses the
  lowest limit declared for a device, and a ticket whose worker is offline waits for its agent
  with no timeout. It can therefore wait for a removed device until the job is cancelled.
- No schema, migration or wire change.

## Considered & rejected

- Write the assignment to the ticket. judgment: ties a retry to the first worker's device.
- Re-run the matcher on replay. judgment: a later matching change would reject valid stored
  responses.
- Apply the 15-minute recovery clock. verified: the executor stops re-reading a ticket once it is
  held, so the clock would cover only a device missing at that instant, and a ticket acquired
  between passes would leave its clock running and fail the job.
