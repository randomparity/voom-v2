# ADR 0148: Terminal abandoned state for extraction operations

## Status

Accepted

## Context

ADR 0139 gave the operator a way to abandon one receiptless standalone commit, and it left
extraction-group abandonment to #927. A prepared extraction group whose root retires, or
whose claim expires, cannot finish or recover. Its `audio_extract_operations` row stays
`prepared` or `recovery_required` and keeps its claim. The `state` CHECK in migration 0001
allows `committed` as the only terminal value. #927 splits the work into three parts: this
store capability (#958), the atomic group transaction (#959) and the operator command (#960).

## Decision

Add the terminal state `abandoned`. Logical migration 0046 (physical version 9) rebuilds
`audio_extract_operations` so that:

- `state` admits `abandoned`.
- `finished_at` is required for both terminal states.
- An `abandoned` row holds no claim.
- The recovery columns stay NULL outside `recovery_required`.

Existing rows, the other four states, indexes and every child table's DDL are unchanged.

Three child tables cascade from the operation: outputs, dispatch attempts and attempt paths.
`audio_extract_output_lineage` restricts output deletion. The migration preserves all of them
inside ADR 0068's migration transaction. It snapshots the child rows into TEMP tables, empties
the lineage table, rebuilds the parent (copy, drop, rename), and reinserts the children
parent-first with their original IDs.

`SqliteAudioExtractOperationRepo::abandon_operation_in_tx(tx, operation_id, expected_generation, now)`
is one compare-and-set inside the caller's transaction. Only a `prepared` or
`recovery_required` row at exactly that ID and generation becomes `abandoned`. The same write
stamps `finished_at`, clears the recovery columns and releases the claim. A stale generation,
another state or a missing row is a `Conflict`. No live claim is required, because claim
expiry is one of the ways a group strands. #959 owns the remaining validation, including
receipts, member intents, records and staging, in the same `begin_read_then_write`
transaction, and calls this method once per group. Releasing the claim removes the store's
claim-based resolution of the group. #959 must therefore abort every member intent and fail every
member commit record in that same transaction, so that no open member reaches a claim-based
reader.

Readers treat `abandoned` as terminal:

- `acquire_claim_in_tx` never re-claims an abandoned row.
- `operation_for_commit_in_tx` reports a commit bound to an abandoned operation as a
  `Conflict`. A missing claim on any other state remains a database error, and so does a claim
  held by an abandoned row.
- An unknown stored state is still a database error.

## Consequences

- An abandoned operation keeps its `operation_key` and its outputs' unique `target_path`
  values. Admission refuses that key just as it refuses any other non-planned operation.
  Re-extracting the same outputs after abandonment needs a separate decision. This store
  change does not provide it.
- A binary built before 0046 rejects physical version 9 with `DB_SCHEMA_TOO_NEW`. Rolling back
  means restoring the pre-upgrade database copy. Rows written in the `abandoned` state have no
  pre-0046 representation.
- The child-table snapshot holds a copy of the extraction ledger in TEMP storage while the
  migration runs. The ledger is small and bounded by commit groups.

## Considered & rejected

- **Reset to `planned` at the next generation, as #936 does for synthesis.** judgment: the
  outputs of a prepared group already bind unique commit, verification and handle IDs.
  Resetting would mean unbinding them, and the issue asks for a terminal state.
- **Add the state with triggers instead of a rebuild (the ADR 0044 pattern).** verified:
  migration 0001 line 1218 holds a column CHECK that rejects `abandoned`. A trigger can add
  restrictions, but it cannot lift a CHECK.
- **Rebuild the parent alone.** verified: under `PRAGMA foreign_keys=ON`, `DROP TABLE` runs an
  implicit delete. That delete cascades to outputs and attempts, and lineage's RESTRICT aborts
  it (SQLite 3.51.2 scratch run, branch `feat/extraction-abandon-958`). The pragma cannot be
  changed inside the migration transaction (migration 0001 header).
- **Require a live claim token.** judgment: stranding is usually caused by an expired claim,
  so a live-claim fence would refuse exactly the groups this feature exists for.
