# Validate inventory location holds (#1395)

Policy excludes a location by ID. An entry can keep that ID after
the address changes hands. During inventory preparation, check whether
the writer could have installed the hold. Extend the paged history in
[ADR 0188](../../adr/0188-inventory-membership.md). Checking only the
latest delivery loses the order of acquisitions. Replaying the entire
root per entry would repeat work under the write lock.

## Global Constraints

Rust 1.95.0, Tokio, sqlx SQLite and existing dependencies. Preserve typed
IDs, caller transaction ownership, schema, protocol and byte ownership.

## Success

- Decode the held address by ID. A different address requires a move.
  Retirement needs its own epoch increment. A later delivery or move
  alone cannot invalidate the link.
- A first inventory sighting with no predecessor leaves a matching size
  unheld and holds a conflicting live version. Reject an invented hold
  even on a moved alias when an unmoved equal-size version was there.
  A full batch before proven indexing leaves first sighting uncertain.
  Require a result possible under at least one history. For example,
  full size 1 followed by inventory size 2 must hold an unmoved size 1
  location present at inventory start under either history.
- A change or reappearance acquires the live ID. A matching indexed
  inventory inherits. Compare identity, epoch, size and modification time
  and use the writer’s requirement for prior direct verification.
- Publication clears holds. An unpublished full sighting clears the
  timestamp but carries the hold. Trace carried holds to their origin.
  A first omission can also acquire a hold. Subsequent omissions retain
  it. A successful full walk may skip unread paths. Consider possible
  first omissions through the first definite one, including retirement
  before reconciliation of the missing entry.
- Use session order. An unmoved live delivery at or below the acquiring
  start watermark was present. A higher ID can arrive during that scan.
  A later start below an unmoved live ID disproves earlier acquisition,
  including an interrupted start. Exclude cancellations before start.
  Use the omission’s own boundary when
  the next full sighting sees a replacement.
- Reject proven contradictions as database errors before count conflicts
  or writes. Even a caller commit leaves the running session and prior
  inventory references intact. Preserve full and selected completion.

## Failure model

- Actors and deployments include the control plane preparing inventory
  in SQLite, with serialized sessions per root and concurrent deliveries.
- Assets include policy eligibility, prior references and writer latency.
- Accepted uncertainty includes unrecorded former addresses, unattributed
  retirement times, deliveries within a walk, unread paths and pre-index
  observations. Accept if an explanation survives the retained evidence.
  A coherent rewrite without independent evidence is undetectable.
- #1376 and #1402 cover sources, chronology and verification. #1391 owns
  grouped publication. #1327 preserves byte and full-scan semantics.

## Threat model

No new entry points. Widen the existing SQLite read only. Treat stored
location and worker evidence as untrusted. Bind inputs to fixed queries,
decode typed values and return contextual database errors. Page history
and share walk and retirement ranges across entries. No media access or
changes to caller authorization.
