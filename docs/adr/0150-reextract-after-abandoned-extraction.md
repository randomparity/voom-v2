# ADR 0150: Re-extract outputs after an abandoned extraction operation

## Status

Accepted

## Context

ADR 0148 made `abandoned` a terminal extraction-operation state and left one question open:
can the same outputs be extracted again? Today they cannot, and the refusal depends on the key:

- A re-plan that reproduces the operation key (same source, snapshot, plan operation id and
  target paths) replays the abandoned row. Admission then refuses it with "reconcile exact
  prior generation", which the operator cannot do for an abandoned operation.
- A re-plan with a different key over the same target paths fails on the global
  `UNIQUE (target_path)` of `audio_extract_operation_outputs` (migration 0001). The store
  reports that as a database error (`DB_UNREACHABLE`).

An abandoned group never wrote target bytes. #959 refuses to abandon a group when any member
carries a receipt, and `applying` is the mutation gate (ADR 0074). Its commit records are
`failed` and its intents `aborted`, so the commit ledger's partial unique indexes already
release its targets.

## Decision

Allow re-extraction. The operator chose this on 2026-11-30.

**Abandoned operations stop reserving target paths.** Logical migration 0047 (physical
version 10) rebuilds `audio_extract_operation_outputs`:

- It adds `target_reserved INTEGER NOT NULL DEFAULT 1 CHECK (target_reserved IN (0,1))` as the
  last column.
- It replaces the column-level `UNIQUE` on `target_path` with
  `CREATE UNIQUE INDEX audio_extract_operation_outputs_reserved_target ON
  audio_extract_operation_outputs (target_path) WHERE target_reserved = 1`.
- It copies every row with its id. An output whose operation is already `abandoned` is
  copied with `target_reserved = 0`.
- Two triggers refuse a released output (`target_reserved = 0`) unless its operation is
  `abandoned`, and refuse any change to a released output's flag. A partial index cannot read
  the parent's state, so the flag is denormalized. The triggers keep the dangerous direction
  (a released target under a live operation) impossible in storage.

Lineage restricts output deletion, so the rebuild follows migration 0046. It snapshots lineage
into a TEMP table, empties lineage, rebuilds the outputs table (copy, drop, rename) and
reinserts lineage with its ids. Parent rows and the other child tables are untouched.

`abandon_operation_in_tx` releases the operation's outputs in the same transaction, right
after its compare-and-set succeeds.

**A re-plan gets a fresh key.** `create_planned_in_tx` treats the caller's key as a base key
at abandonment epoch 0. For epoch `n >= 1`, the key is `<base>#abandoned-<n>`. The method
starts at epoch 0. While the row at the current key is `abandoned`, it moves to the next
epoch. It stops at the first key with no row, and inserts a new planned operation there. It
also stops at the first key whose row is in another state, and exactly replays that row as
today. The walk is deterministic, so every retry of the same re-plan reaches the same
successor. The walk is in the store because the store owns what an abandoned row reserves.
Admission is unchanged. It never sees an abandoned row, so it never sends the "reconcile
exact prior generation" text for an abandoned key. The walk does not compare descriptors with
an abandoned row, because fields outside the key hash may change in a re-plan. A live row at a
walked key is still exactly replayed, and a drift under it is still a `Config` error.

**Remaining refusals are typed.** Before it inserts, `create_planned_in_tx` looks up every
requested target path among reserved outputs. A hit is a `Conflict` that names the path and
the holding operation's id and state. Admission runs in a `begin_read_then_write` transaction
(ADR 0083), so no writer can reserve the path between the check and the insert.

## Consequences

- The same extraction can be dispatched again after `abandon-extraction-group`. The new
  operation gets new commit, verification and handle bindings and a new attempt directory,
  because the directory is derived from the key.
- An abandoned operation keeps its key, outputs and history. Its targets are released. Readers
  that join outputs by operation are unaffected.
- A target held by a planned, staged, prepared, `recovery_required` or committed operation
  stays refused. The refusal is now `CONFLICT`, not `DB_UNREACHABLE`.
- A binary built before 0047 rejects physical version 10 with `DB_SCHEMA_TOO_NEW`. Rolling back
  means restoring the pre-upgrade database copy.
- Legacy adoption (`insert_legacy_adoption_in_tx`) has no production caller and keeps its
  current insert behavior.

## Considered & rejected

- **Reset the abandoned row to `planned` at the next generation (the #936 synthesis model).**
  judgment: ADR 0148 already rejected this. The abandoned outputs bind unique commit,
  verification and handle ids, and unbinding them would rewrite terminal history.
- **Keep refusal permanent and make both refusals typed.** judgment: it leaves no operator
  path to the outputs, short of a new source version.
- **Do nothing.** verified: `migrations/0001_schema.sql:1269` declares `target_path ... UNIQUE`,
  and `insert_output` maps the insert error through `VoomError::database_context`. The
  different-key path therefore stays a database error.
- **Mix the epoch into the hash in admission, not the store.** judgment: the control plane
  would have to read operation state to choose a key. That splits one rule, "an abandoned row
  does not occupy its key", across two crates.
- **Filter the unique index by a subquery on the parent's state.** verified: `CREATE UNIQUE
  INDEX u ON c(t) WHERE (SELECT s FROM p WHERE p.id = c.pid) != 'abandoned'` fails with
  "subqueries prohibited in partial index WHERE clauses" (sqlite3 3.51.2, Fedora 44).
- **Release targets with a trigger on the parent state change, not with a store write.**
  judgment: the release would happen out of sight in the transition ADR 0148 documents. The
  guard triggers already make a wrong release impossible.
