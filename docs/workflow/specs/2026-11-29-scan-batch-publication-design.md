# Scan batch publication

## Outcome

A file with agreed owner evidence can enter an explicit policy input set while its scan is
running. Absence still depends on a completed traversal of that root. The approved
[scope](https://github.com/randomparity/voom-v2/issues/945#issuecomment-7258977809)
implements [ADR 0144](../../adr/0144-batch-time-scan-publication.md) on the schema prepared by
#944. #946 owns owner submission cadence. This change starts at the existing batch boundary.

## New acceptance

Keep the existing immediate writer transaction, bearer and incarnation checks, idempotency
reservation, ownership check, session frontier and fence ordering. Return an exact request replay
from the reservation. Return an earlier sequence's checked ledger outcome under its new key.
Neither path enters publication. On a new running, authorized sequence open a savepoint inside
the reservation transaction. Preserve the store's bounded predecessor check, capacity checks,
duplicate-locator handling and partial-write rollback.

Insert the immutable batch with mark 1 and its observations. The mark describes completion of
the acceptance publication step even where no observation supplies evidence. Read this batch
alone in ordinal order through the store's checked row decoder. Check its ordinal continuity
and count against the accepted outcome. Publish the checked slice using the existing identity,
hardlink, snapshot, sidecar and event functions. Append the batch-accepted fact after its
publication facts, complete the replay and commit. Readers see this set through one SQLite commit.

On a replayable new-batch error, roll back the savepoint before persisting the error response.
A rollback, event-store, replay-store or commit failure fails the operation. Non-replayable
database errors discard the reservation with the outer transaction. A retry reaches the existing
auth and replay checks. A successful request whose reply is lost replays the original counts.

## Completion and compatibility

The store prepares a completion from the checked session, owner/epoch/incarnation binding,
high-water mark, whole ordered batch ledger and every persisted observation. Keep its existing
predecessor, distribution, count and input-watermark checks and corruption-before-watermark
ordering. While decoding observations in sequence and ordinal order, collect only evidence-bearing
rows belonging to a checked zero-mark batch. Marked and evidence-less rows still undergo decoding.
A missing parent, invalid mark or structurally invalid stored evidence is a contextual database
error, including when the requested final count also disagrees. Repair can unblock the same key. The control plane publishes this legacy slice inside the existing
completion savepoint. The store then consults absence candidates and commit/intent locks, retires
eligible pre-start locations, marks success and updates the root pointer. Couple the checked input
and session to this reconciliation in the same immediate transaction.

A transaction rollback removes its legacy publication and completion writes. Preserve the
existing rollback-only behavior for transient commit-lock conflicts and the existing error replay
policy for completion, including legacy publisher errors. Published earlier batches remain
durable across retries, failure, cancellation, expiry and restart. Presence-only rows participate
in absence reconciliation by locator. The retained completion-only precursor can append another
snapshot on a previously marked batch. Its matching identity and existing historical pins survive.

## Consumer behavior

A single-file input names the file version, media snapshot, container and codec. Planning retains
its existing active-snapshot selection rules. A materialized operation keeps its recorded pins.
Owner-routed execution verifies source bytes and current authority via its ordinary tickets and
leases. Publication alone creates no execution request. Whole-catalog and root selectors continue
to return available members, including zero. A complete-library report requires successful
relevant sessions for each intended root. An earlier root success predating the traversal being
claimed cannot certify that traversal.

Successful cancellation and a waited unsuccessful terminal scan use the envelope warning list
to explain that previously published observations remain and absence was not reconciled. Preserve
the command data and exit status. The warning is conditional in meaning: a session can have zero
accepted observations, evidence-less batches, or legacy batches. The accepted count measures rows.
A refused cancellation carries the same warning, except when the scan had succeeded.

## Success

- One new evidence-bearing batch creates visible identity, snapshot and facts before completion.
  Replays of that batch leave publication history unchanged. The next fresh batch can proceed.
- Partial publication, batch-event failure and replay completion failure leave no new accepted
  progress, identity, snapshot or facts. A replayable error alone can remain.
- Restart and unsuccessful terminal transitions retain committed facts and already materialized
  pins. No absence attribution or root pointer is created by those transitions.
- Mixed-mark successful completion appends only legacy evidence in order, validates marked
  evidence too, preserves presence-only locators and reconciles the expected absent locations.
- A generated file is selected, planned and executed while the next observation is held.
  Separate source and authority changes preclude unsafe output. Actual forward and backward
  binary switches retain the database, active owner binding and pre-switch input and operation pins.
- Cancellation and waited failure report retention without converting the observation count
  to a published-file count. Existing available-catalog and empty-input behavior still works.

## Failure model

1. **Actors and deployments.** One active control-plane version, a writable SQLite catalog,
   an authenticated owner, concurrent catalog readers, a CLI operator, and a controlled switch
   between the paired precursor and candidate builds on the same catalog.
2. **Invariants and assets.** Atomic observation and catalog history, replayable output, pinned
   inputs and operations, original bytes, successful-root pointer, absence provenance and locks.
3. **Accepted classes.** An interrupted reader can retry. A reader which began its SQLite
   snapshot before the writer committed sees the preceding state. During partial traversal it
   can see both recent and older file evidence. The precursor can append a same-identity
   snapshot. These are consequences of the existing transaction and rollback contracts.
4. **Covered elsewhere.** #946 handles flush cadence. #947 handles filesystem eligibility.
   The operator owns rollout and original media. ADRs 0001, 0050 and 0120 govern explicit
   tickets, storage ownership and source checks. The pre-0045 binary is below the rollback floor.

## Threat model

- **Boundaries.** Owner HTTP observations, authenticated session and request replay, untrusted
  SQLite fields, operator CLI selectors, and worker source and lease revalidation.
- **Actors.** A caller can present a stale owner, epoch, incarnation, deadline, sequence or key.
  A damaged catalog can contain malformed marks, evidence, counters or ordinals.
- **Controls and proof.** Require existing authority before returning replay. Fence new writes.
  Use bound store queries, checked ID/scalar conversion and strict evidence decoding. Test both
  wrong-watermark plus corruption and valid accepted history plus failed subsequent publication.
  Exercise source drift and changed authority using generated files with controlled synchronization.
- **Outside this threat model.** An administrator rewriting a self-consistent SQLite history or
  a compromised authorized owner forging mutually consistent media evidence already controls
  the trusted facts in the precursor. Publication introduces no new credential or endpoint.
