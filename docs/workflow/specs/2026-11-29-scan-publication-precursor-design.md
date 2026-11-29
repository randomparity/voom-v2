# Scan-publication precursor, issue #944

## Problem and authority

The owner scan has durable batches and an immutable predecessor chain. Completion currently reads
every observation, publishes the verified subset, validates the ledger and watermark, then
reconciles absence, all inside the completion savepoint. A binary must recognize the additive
schema before it can serve as the rollback target for batch-time publication.

The operator approved draft A and the compatible completion-only floor. The frozen
[scope](https://github.com/randomparity/voom-v2/issues/944#issuecomment-7257874171) includes
ADR 0144, the ledger and its immediate documentation and tests. #945 enables batch publication
and proves both switches against the retained precursor. #946 owns cadence. The operator owns
deployment and release publication.

## Design

The store's explicit migration list gives 0045 physical version 8 and derives checksums from
the embedded SQL. Use one additive, non-null integer column with default 0 and a two-value
CHECK on the existing STRICT table. Preserve the original migrations, triggers and physical keys.
The production precursor insert omits the new column. A writer using the later contract can
specify 1 on INSERT. There is no mutable “pending publication” transition.

In the existing point-lookup and paginated completion batch projections, decode the selected
batch mark as an optional signed integer so NULL cannot alias zero. Require 0 or 1 before using
that row to accept/replay a ledger outcome, compare request hashes, validate the completion
watermark, or retire a location. Bad SQL types and invalid values are database errors.
Retain bounded predecessor and frontier reads, full completion validation and existing authority,
idempotency and transaction ordering. No public response carries the mark.

## Success

- The former seven-migration checkout creates a populated catalog. The precursor's read open
  leaves version 7 intact. Explicit precursor init advances to 8, preserves the row, and a
  second init applies zero migrations. A fresh precursor catalog is current.
- A legacy or new precursor batch reads as 0. An explicit 1 is valid on insert. Invalid marks
  fail constraint checking. Existing update and delete protections still cover marked batches.
- With deliberately corrupted stored marks, replay with a conflicting hash and completion with
  an incorrect watermark produce database errors before those business classifications.
- The precursor accepts a real evidence-bearing batch and publishes only at successful
  completion. Completion processes an insert-marked batch even when the matching identity
  exists. Historical identity stays pinned and the completion can append a same-identity snapshot.
- Capture both release artifacts, hashes and source/build identities before switching build
  roots. The pre-0045 CLI rejects the migrated catalog. #945 consumes the exact retained
  artifacts for the genuine two-binary mid-scan test.

## Failure model

1. **Actors and deployments.** An operator of an existing or new SQLite catalog, one active
   control-plane build, and its authenticated storage owner. Test private temporary catalogs.
2. **Invariants and assets.** Preserve immutable batches, identity and evidence history, checked
   replay, completion-only reconciliation, and binary/schema compatibility diagnostics.
3. **Accepted classes.** A pre-0045 binary refuses physical version 8. An additional snapshot
   from the supported downgrade is permitted because the prior reference and identity survive.
   Concurrent deployment of different control-plane writers is outside the ordered switch.
4. **Covered elsewhere.** #945 owns atomic early publication, retained partial results,
   cross-binary restart and downgrade; #946 owns immediate submission. ADRs 0001, 0003 and
   0120 retain event, initialization and source-revalidation boundaries.

## Threat model

The one additional untrusted input is a persisted ledger scalar. The database enforces type,
nullability and values on insert. Store decoders independently reject damaged input, including
a noncanonical integer, with a contextual database error. These internal checks add no external
field, credential, endpoint or selector. A database administrator who rewrites valid evidence
and its mark consistently can already rewrite the catalog; provenance against that actor is
outside this SQLite integrity contract.
