# Assign video hardware to owner-node transcodes (#1167)

Issue: #1167, split from #1165. Governing decisions: ADR 0049 (accelerators are worker
resources), ADR 0072 (atomic owner-local acquire), ADR 0073 (acquire replay), ADR 0075
(owner-node media dispatch). ADR 0159 records the changes to 0049 and 0073.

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
5. A ticket that no worker the owner node has ever declared could run fails, instead of
   waiting for a worker that does not exist.

The matching is backend-neutral, so VAAPI and VideoToolbox tickets also get assignments. Tests
and hardware proof here cover NVENC and software. VAAPI coverage belongs to #1165.

Not in scope: AV1 NVENC (#407), new codecs or backends, worker binding validation, wire or
schema changes. `MediaTranscodeVideoDispatch.hardware_assignment` already exists.

## Design

### Shared matching

`video_hardware_requirement`, `compatible_assignment` and their helpers move unchanged from
`workflow/execution/executor/spawn.rs` to `video_hardware.rs`, which both paths use. The owner
path passes an empty conflict set (see session limits below).

### Acquire

For a ticket whose operation is `transcode_video` and whose payload carries a `media_dispatch`
envelope, `remote_acquire_candidates_in_tx` derives the requirement from `rendered_payload` and
matches it to the acquiring worker's capability rows, read in the same transaction.

- Incompatible: the candidate is scored with `has_capability = false`. The existing scorer then
  rejects it as `missing_capability` and can still select another ticket.
- Compatible: the assignment is kept by ticket ID.
- Requirement cannot be derived (malformed profile, or a source codec the backend cannot decode):
  the ticket stays eligible without an assignment. The worker's binding check then fails it
  with a terminal error. Skipping it would leave it ready forever. This is the one case where a
  worker may lease device-bound work it cannot run. The planner blocks unsupported NVIDIA and
  VAAPI source codecs, so it needs a malformed or older ticket to occur.

Other tickets are unaffected.

After the lease is acquired, the assignment is written to
`rendered_payload.media_dispatch.hardware_assignment` in the dispatched copy. The ticket row is
not changed, because a retry may be leased by a worker with a different device.

Session limits need no new code. `operation_capacity_in_tx` already counts held leases per
hardware token across workers and uses the lowest declared limit, and it is re-read before the
lease is created. Two workers declaring different limits for one device are therefore held to
the lower one, rather than having the ticket rejected as ADR 0049 §6 describes.

### Replay

ADR 0073 validation requires `ticket.payload == dispatch.dispatch_payload`. For an owner-node
transcode it becomes two checks:

1. With `hardware_assignment` removed from the dispatch, the payloads are equal.
2. The assignment names the leasing worker's own device. It must be present when the ticket's
   requirement derives as device-bound, and absent for software work or an unbound worker. It is
   also absent when the requirement cannot be derived, as at acquire.

Replay does not run the matcher again. A later change to the matching rules must not turn a
valid stored response into a database error.

### Tickets no worker can run

Before holding an owner-node transcode as dispatched, the executor resolves the owner node from
the envelope's output storage root (`library_roots.owner_node_id`). It then compares the
requirement with every `transcode_video` capability row that node's workers have ever declared,
including retired workers. A worker with no `transcode_video` row is skipped: its empty hardware
list would otherwise look like an unbound software worker.

- At least one row matches: the ticket is held for the agent, as today.
- No row matches: `NO_ELIGIBLE_WORKER` on the ticket (ADR 0049 §10). This consumes an attempt,
  and the default limit is one, so it normally fails the ticket.
- The requirement or the owner cannot be derived: the ticket is held. The agent path already
  reports those failures for that ticket alone, and an executor error would end the whole job.

This covers software tickets too, because activation records a row with no hardware for an
unbound worker. Rows are read on each check and not cached across nodes.

If a worker leases the ticket between the read and the failure write, the write returns
`Conflict`. The executor then holds the ticket instead of failing the job.

There is no recovery timeout. When a suitable worker exists but is offline, the ticket waits for
its agent, as every owner-node ticket does today. ADR 0049 §10's 15-minute clock would cover
only a device missing at the moment the ticket becomes ready, not one lost just after.

## Failure model

- **Concurrent acquires:** matching, the capacity re-read and the lease share one
  `BEGIN IMMEDIATE` transaction.
- **Unreadable device descriptor:** excludes that worker from device-bound and software tickets.
  It does not fail the acquire (ADR 0049 §6).
- **Corrupt capability JSON in the database:** a database error, not a mismatch.
- **First suitable worker activates during the check:** if it activates between the capability
  read and the failure write without leasing the ticket, the ticket still fails. This needs a node
  that had never declared such a worker, and running the job again succeeds.
- **Device replaced by a less capable one:** the old worker's rows still match, so the ticket
  waits until the job is cancelled or a suitable worker returns.
- **Upgrade:** an NVENC lease stored before this change has no assignment, so its replay is
  rejected. The worker would already have rejected that work.

## Verification

- Acquire: matching device gets its own assignment; a wrong device, a software worker, or a
  missing decoder gets `missing_capability` and no lease; a software ticket skips a bound worker;
  a skipped ticket does not block an eligible one; the ticket row is unchanged.
- Two devices: each worker's lease names its own device; a full device takes no more work.
- Replay: returns the same assignment; an altered or removed assignment is a database error.
- Executor: held when a live or retired worker matches; fails when none on that node does, even
  if another node's worker would; the same for software; held when the requirement or owner is
  underivable, or when the failure write conflicts.
- Hardware: an acceptance script runs an NVENC policy on generated media through a real owner
  agent on each NVIDIA GPU. It checks the output codec, and that the assignment in the stored
  acquire response names that GPU and matches the worker's result.
