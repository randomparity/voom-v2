# Remote ticket eligibility by instant (#938)

## Problem and authority
Issue #938 requires first-pull acquisition of due positive-offset timestamps, equivalent-instant boundary behavior, precision, future exclusion, and existing ordering/guards. The operator selected #938 before #486. Scope token q938-58cb325a approves empty exclusions and the tickets/leases repository plus remote acquisition tests.

## Design
The store continues owning SQL and durable decoding. Candidate enumeration retains ready state, attempts, open-job, and supported-operation SQL predicates and its existing priority/eligibility-text/id order. First decode only each candidate’s eligibility timestamp, retaining rows whose `OffsetDateTime` eligibility is at or before now; decode the due rows with existing checked decoders. Future rows do not expose unrelated corruption that the old query filtered out. Compare instants in Rust to preserve nanoseconds; SQLite date functions lose precision. Removing only the textual time predicate avoids omitting due offset rows. No ownership transition, API shape, schema, or migration changes.

Lease acquisition already reads the identified ticket inside the caller transaction/savepoint. Reject future eligibility using that decoded instant before mutation; remove the incorrect textual timestamp clause while retaining state, attempt, open-job, worker eligibility, capacity, and savepoint rollback guards. Preserve validation before domain classification. Existing local acquisition benefits from the same lease guard. Local scheduling queries are unchanged.

## Success
A first remote pull acquires an otherwise eligible ticket due at a positive offset and leaves a higher-priority negative-offset future control ready. Equivalent supported timestamp representations at the exact due boundary produce identical eligibility, including nanosecond differences. Existing SQL candidate ordering and acquisition guards remain. The change lands from main independently of #486.

## Failure model
- Actors and deployments: authenticated remote workers and existing local operators using SQLite-backed control planes; concurrent writers use existing named transactions.
- Invariants and assets: no early lease, lost precision, bypassed readiness/job/attempt/capacity guards, corrupt-row masking, reordered scheduler candidates, or provisional mutation retained after rejection.
- Accepted failure classes: malformed eligibility now reports a database error even for previously text-filtered rows and aborts that pull; it cannot be classified safely as future. Unrelated corrupt fields in valid future rows remain outside full decoding until due. Enumerating matching delayed rows can increase raw-row memory use; magnitude is unmeasured.
- Covered elsewhere: unrelated undecodable payload retirement belongs to #486; existing lease and remote suites own capacity, ownership, replay, and contention protections.

## Validation
Write regressions first and observe expected red failures. Store tests cover equivalent offsets, exact fractional boundaries, ordering, direct acquisition with future controls. Remote tests use real Tokio time and injected domain clock through the existing fixture, assert first-pull due acquisition and future preservation. Run focused suites, repository hooks, and `just ci`; independent review checks whole diff and protected guards.
