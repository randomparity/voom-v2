# Disk exhaustion during ticket settlement (#583)

## Problem

A stored “disk full” string cannot show what survives an actual failed write.
Exercise the two failure boundaries separately so a full artifact destination
still leaves the ticket database writable.

## Scope

Use Linux and the existing Rust 1.95.0 workspace. Keep both tests ignored
outside the opt-in lane and run them in the scheduled constrained workflow.
Keep the worker protocol, lease rules and WAL settings. Limit production
changes to checkout from on-disk store pools. Leave memory pools untouched.
No migrations, distributed simulation or performance gates.

A temporary 16 MiB tmpfs lets the runner verify a hard cap without managing a
loop device. Build outside the mount. Pass only the fixture path to the tests.
Keep the ordinary test temp root for the worker input and its control plane.
Use a backup as the artifact because the real worker streams a temporary copy
and removes it on write failure. The CLI owner emulator rejects backups.
Use the existing test launcher with the actual backup binary and relay its
lease-bound HTTP terminal frame through the control plane.

The WAL failure left SQLx reporting a transaction that SQLite had already
rolled back. Discard stale disk connections before reuse, as decided in
[ADR 0186](../../adr/0186-discard-stale-disk-connections.md). Preserve the
original error and leave the decision to retry with the caller.

## Success

- Observe the failed writes on Linux before fixing the assertions. Stop for
  a contract decision and ADR if the existing behavior leaves one undefined.
- A backup larger than the fresh volume reaches a write error. Its failure
  class consumes one of two attempts and ends the ticket under ADR 0172.
  Verify the lease closed and no final or partial copy remains. A smaller
  ticket on that worker then succeeds and writes the expected bytes.
- Exhaust space for WAL growth during pending-to-ready promotion. Require a
  typed database error with SQLite's full-disk code. Check that the pending
  ticket survives unchanged, free space, retry through the same pool
  and verify readiness on reopen. Hold other pool slots during the failure
  and retry so an unrelated connection cannot hide the stale one.
- In ordinary CI, exercise SQLite auto-rollback without a special mount.
  Confirm the next immediate transaction succeeds on the same disk pool.
  Preserve committed data in memory databases, including alternate URI forms.
- Run both exact cases. Reject a missing case, propagate failures through the
  scheduled notification dependency, and verify teardown on success and failure.

## Failure model

- Actors and deployments
  - Store callers on supported platforms. Linux developers and scheduled
    or manual Ubuntu workflow runs exercise the volume faults.
- Invariants and assets at stake
  - Bounded writes, mount cleanup, ticket durability and worker availability.
  - Existing disk pool users must be able to open a new transaction after rollback.
- Accepted failure classes
  - Missing mount permission fails the lane because an ordinary directory
    would invalidate the test. A killed host cannot run exit traps.
- Covered elsewhere
  - Generated transition sequences belong to #584. Resource stress belongs to #577.

## Threat model

- Added boundaries
  - The shell requests a mount. Tests consume its path and a local worker response.
- Widened boundaries
  - Existing scheduled failure reporting also covers this job.
  - Disk pool checkout consults driver state after the usual ping. No new
    database inputs or error payloads cross the store boundary.
- Actors and controls
  - Trust the runner, local operator and checked-out test code. Reject a failed
    mount or wrong cap. Use a private directory, fixed bounded inputs and
    privilege only for mount operations. Propagate errors without printing secrets.
  - Use loopback credentials for this fixture and match the returned lease.
    Keep issue writes in the existing notification job.
- Outside scope
  - Hostile machine administrators control the mount and test binaries already.
    The lane accepts no remote media or caller-selected target volume.
