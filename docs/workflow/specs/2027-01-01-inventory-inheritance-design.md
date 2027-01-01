# Inventory inheritance after direct publication

## Problem and scope

For #1467, a valid publisher alone cannot explain a later entry. A listing
can inherit verification or lose it. Listing and
waiting selection share the store's entry reader. Extend it after direct
validation and before availability classification, in the same snapshot.
Preserve the direct and assignment checks of #1465 and #1468. See
[ADR 0193](../../adr/0193-inventory-drains.md).

## Global Constraints

Use workspace Rust 1.95.0, Tokio and SQLx. Preserve typed IDs, checked SQLite
decoding, caller-owned transactions, owner-only byte reads, durable tickets,
control-plane publication, full-scan semantics and CLI envelopes. No schema
change. Inventory metadata alone cannot authorize media operations.

## Walk and verification rules

1. Start at the last direct source or, without one, the first inventory
   sighting with no proof. Follow this locator through the last sighting,
   taking inventory and full walks in session order, 32 per query.
   Validate observations, batch positions, completed and staged groups,
   dispatch and root epochs even after proof clears. Decode interrupted
   stages as nonempty groups without publishing them.
2. Track whether proof can survive and whether it must survive.
   A selected publication proves verification. A full publication can
   be uncertain, including before indexing. Compare adjacent sightings
   by epoch, timestamp, identity and size. Apply the writer's group
   comparison at bound completion with direct evidence only inside its
   comparison interval. Changed discovery or membership clears proof.
   An inventory cannot restore lost verification.
3. A successful inventory omission forces loss. A successful full
   omission can leave an unread path unchanged or clear verification.
   Interrupted walks can accept observations without establishing any
   omission. Check accepted batch chains, totals, ordinal coverage and
   orphan rows before relying on absent evidence, even after interruption
   or on a missing comparison baseline before the direct source.
4. Cache checked coverage per session and share starts across overlapping
   intervals on a page. Require all earlier sessions to have ended,
   including verification attempts. Keep an active latest sighting and
   terminal attempts that never started legal. Check root epochs even before
   dispatch and watermark order for started sessions. Before expiry
   can erase an active holder, reject any expiring session with a later
   same-root session. A verification start cannot omit a path.
   Accept a verification with no progress only if it did not succeed and
   left no accepted batches or observations. Otherwise require exactly
   one marked batch containing its target with evidence. Check even when
   that target no longer supplies a direct source.
5. Share physical batch position checks by session and sequence in the
   page snapshot. Check each ordinal, observation and group independently,
   including the preceding inventory used for group comparison. Every
   referenced inventory batch must be marked and have no evidence, even
   when used for absence. Preserve unmarked full batches from upgrades.
   Bound present checks to referenced batches. On absence check complete
   coverage once per walk, regardless of interruption.
6. Bound the pre-index search with the latest possible legacy position
   and the earliest proven indexed position. These are ordered by session
   and batch. Reuse each answer only in the direction it proves. Share
   the checks in each reader's existing transaction.

## Scope split

[#1471](https://github.com/randomparity/voom-v2/issues/1471) owns the file
present at each lookup, explicit sidecar protection, unread survivor
inference and retirement history. That includes all three #1465 review
four cases and the two #1467 review four location findings. A full
omission alone leaves both explanations possible at this stage.
Preserve the existing current and direct checks.

## Success

Exercise listing and waiting selection with paired histories, including
legacy upgrades, reversed epochs, an earlier active verification, paired
loss of groups and accepted positions, real omissions and interruptions.
Use SQLite progress counters for one and 24 entries with shared start
ranges, 24 to 1,000 siblings and long prefixes before one full source.
Read one entry after its verification loses its target and after a
different entry establishes a supposed omission with an unmarked batch.
Run generated membership, amend ADR 0193 and explain the split and
database error in the operator runbook.

## Failure model

- Actors and deployments
  - Local operators and control-plane callers on SQLite, including upgraded
    catalogs and requests while another selection holds the root.
- Invariants and assets
  - Contradictory evidence returns a database error before classification.
  - Requests and events stay unchanged on rejection.
- Accepted failure classes
  - Indistinguishable histories remain possible where unread paths, earlier
    movements, later arrivals or exact index creation were never recorded.
- Covered elsewhere
  - Location hold, protection and retirement evidence #1471.
  - Current selection and writers #1338, direct checks #1465, assignment
    #1468, reporting #1464, scheduling #1463 and recovery #1337.

## Threat model

- New boundaries are absent. The existing SQLite reader consumes more
  historical scan, group and start data.
- Trust the transaction owner. Treat earlier writers' stored data as untrusted.
- Bind values to fixed SQL, page reads, validate IDs, timestamps, JSON and
  links, and surface database errors without exposing stored payloads.
- A consistently fabricated catalog requires independent authentication
  beyond these consistency checks.
