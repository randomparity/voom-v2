# Assign video hardware to owner-node transcodes (#1167)

Issue: #1167, split from #1165. Governing decisions: ADR 0049 (accelerators are worker
resources), ADR 0072 (atomic owner-local acquire), ADR 0073 (acquire replay), ADR 0075
(owner-node media dispatch).

## Problem

An owner-node transcode ticket is taken by a remote worker through `remote_acquire`. That path
checks the operation, grants, storage owner and capacity. It never compares the ticket's video
profile with the worker's device, and it returns the ticket payload unchanged. So:

- An NVENC ticket reaches the worker with no `hardware_assignment`, and the worker rejects it.
- A software ticket can be leased by a device-bound worker, which also rejects it.

The bundled executor has this matching (`spawn.rs`), but owner-node tickets return before it runs.

## Goals

1. A device-bound ticket is leased only to a worker whose device can run it, with an assignment
   naming that worker's device.
2. A software ticket is leased only to an unbound worker.
3. Per-device session limits hold.
4. Replaying an acquire returns the original dispatch, assignment included.
5. A ticket that no device on the owner node has ever been able to run fails, instead of
   waiting forever.

The matching is backend-neutral, so VAAPI and VideoToolbox tickets also get assignments. Tests
and hardware proof here cover NVENC and software. VAAPI coverage belongs to #1165.

Not in scope: AV1 NVENC (#407), new codecs or backends, worker binding validation, wire or
schema changes. `MediaTranscodeVideoDispatch.hardware_assignment` already exists.

## Design

### Shared matching

`video_hardware_requirement`, `compatible_assignment` and their helpers move unchanged from
`workflow/execution/executor/spawn.rs` to `video_hardware.rs`, which both paths use.

### Acquire

For a ticket whose operation is `transcode_video` and whose payload carries a `media_dispatch`
envelope, `remote_acquire_candidates_in_tx` derives the requirement from `rendered_payload` and
matches it to the acquiring worker's capability rows, read in the same transaction.

- Incompatible: the candidate is scored with `has_capability = false`. The existing scorer then
  rejects it as `missing_capability` and can still select another ticket.
- Compatible: the assignment is kept by ticket ID.
- Requirement cannot be derived (malformed profile, or a source codec the backend cannot decode):
  the ticket stays eligible without an assignment. The worker's binding check then fails it
  with a terminal error. Skipping it would leave it ready forever.

Other tickets are unaffected.

After the lease is acquired, the assignment is written to
`rendered_payload.media_dispatch.hardware_assignment` in the dispatched copy. The ticket row is
not changed, because a retry may be leased by a worker with a different device.

Session limits need no new code. `operation_capacity_in_tx` already counts held leases per
hardware token across workers and uses the lowest declared limit, and it is re-read before the
lease is created. That is also why acquire does not repeat the bundled path's check for
conflicting declarations.

### Replay

ADR 0073 validation requires `ticket.payload == dispatch.dispatch_payload`. It becomes: the
ticket payload with the leasing worker's assignment applied equals the dispatched payload. The
assignment is derived again from the ticket and the worker's capability rows, which do not change
within an incarnation, and replay is already fenced to the incarnation. A stored dispatch naming
a different device, or missing its device, is a database error like any other disagreement.

### Tickets no device can run

Before holding an owner-node transcode ticket as dispatched, the executor checks device-bound
requirements against the workers of the ticket's owner node:

| Owner node's workers | Outcome |
|---|---|
| A live worker is compatible | Held for the agent, as today |
| None live, but one was compatible before | `AcceleratorUnavailable`: the existing 15-minute recovery clock |
| None ever compatible | `NO_ELIGIBLE_WORKER` on the ticket, consuming an attempt (ADR 0049 §10) |

`SpawnOutcome::NodeLocalDispatched` carries the compatible hardware tokens so that a returned
device clears its recovery clock. Without that, a job could time out after its device recovered.

Software tickets skip this check. An unbound worker leaves no hardware history, so an agent
restart would look the same as "never compatible" and would use up attempts.

A device lost after the ticket is held leaves the ticket waiting for its agent, as today.

## Failure model

- **Concurrent acquires:** matching, the capacity re-read and the lease share one
  `BEGIN IMMEDIATE` transaction.
- **Unreadable device descriptor:** excludes that worker from device-bound and software tickets.
  It does not fail the acquire (ADR 0049 §6).
- **Corrupt capability JSON in the database:** a database error, not a mismatch.
- **Upgrade:** an NVENC lease stored before this change has no assignment, so its replay is
  rejected. The worker would already have rejected that work.

## Verification

- Acquire: matching device gets its own assignment; a wrong device, a software worker, or a
  missing decoder gets `missing_capability` and no lease; a software ticket skips a bound worker;
  a skipped ticket does not block an eligible one; the ticket row is unchanged.
- Two devices: each worker's lease names its own device; a full device takes no more work.
- Replay: returns the same assignment; an altered or removed assignment is a database error.
- Executor: each row of the table above, scoped to the owner node, plus clock reset.
- Hardware: an acceptance script runs an NVENC policy on generated media through a real owner
  agent on each NVIDIA GPU, and checks the output codec and the device recorded for the lease.
