# ADR 0152: Delete the destructive commit gate and its persisted state

## Status

Accepted

## Context

`voom-store` carries a three-phase destructive commit gate (`prepare_`, `authorize_`,
`finalize_` and `abort_destructive_commit`). It persists `commit_intents` and
`commit_intent_scope_members`, mints `CommitId`, and emits twelve `commit.*` event kinds under
`SubjectType::CommitIntent`. No production workflow calls any phase. At `6d235b29`,
`rg -n 'prepare_destructive_commit|authorize_destructive_commit|finalize_destructive_commit|abort_destructive_commit|list_pending_commit_intents' crates --glob '!**/commit_safety_gate*' --glob '!**/*_test.rs' --glob '!crates/*/tests/**'`
matches only doc comments in `voom-events/src/payload/commit.rs`. Production commits run
through ADR 0074's fenced `artifact_commit_intents`. Only the lineage lease check (ADR 0019)
is live, and it never touches the gate's tables. ADR 0019's decision stands; this record moves
the check out of the `commit_safety_gate` module that ADR 0019 placed it in.

Four production paths still query the gate's always-empty tables as an "in-flight commit"
lock: blocking use-lease acquisition, scan completion, alias attach, and local hardlink
attach. The first two already consult the fenced artifact-intent lock as well.

## Decision

1. Delete the gate's phases, types, codecs, tests, `CommitId`, `SubjectType::CommitIntent`,
   the twelve `commit.*` event kinds and their payloads. No shim or alias is kept.
2. Keep `check_lineage_commit_leases_in_tx` in a module of its own,
   `voom_store::repo::media::lineage_commit_leases`. Its closure becomes a four-set
   `LineageCommitClosure`; the warning list it never filled is dropped. Behavior is unchanged.
3. Remove the dead-table lock from all four paths. Use-lease acquisition and scan completion
   keep their existing artifact-intent lock. Alias attach and hardlink attach get no
   replacement lock. An artifact commit only adds bytes. The only `file_locations` it retires
   are its own staging pins (`retire_file_location_in_tx` calls in
   `voom-control-plane/src/artifact/commit/finalize.rs` and `recovery.rs` at `6d235b29`), so a
   new location on its source version does not invalidate the commit's pinned scope. Rename reconciliation already
   runs unlocked on the same reasoning.
4. Migration 0048 (physical version 11) drops `commit_intent_scope_members` and then
   `commit_intents`. Before any DDL it fails the whole migration if either table holds a row,
   so only empty tables are dropped. Only the gate wrote these rows: at `6d235b29`,
   `rg -ln 'INSERT INTO commit_intents' crates --glob '!**/commit_safety_gate*'` lists only
   `voom-control-plane/src/scan/sessions_test.rs`. The guard can therefore trip only on a
   development database. Append-only `events` rows of the removed kinds are
   left in place. The reader already skips an unknown kind with a warning
   (`repo/audit/events.rs`).

## Consequences

- A database with non-empty gate tables cannot upgrade. The operator restores or discards that
  pre-release database; nothing migrates the rows. A stray `commit.*` event on a development
  database stops appearing in event reads.
- Alias and hardlink attach no longer have any commit lock. In production this changes
  nothing, because the lock read an always-empty table.
- The error codes `BLOCKED_BY_PENDING_COMMIT`, `BLOCKED_BY_CLOSURE_GREW`,
  `STALE_IDENTITY_EVIDENCE` and `CLOSURE_RESOLUTION_INCOMPLETE` lose their store producers.
  They are public contract, so this change keeps them.
- Rollback: a pre-0048 binary rejects physical version 11 with `DB_SCHEMA_TOO_NEW`. Restore
  the pre-upgrade database copy to roll back.

## Considered & rejected

- **Do nothing: keep the gate as dead code.** judgment: about 11,000 lines that the store, event
  and ID vocabularies must keep compiling and that four production paths keep querying for a
  lock that cannot fire.
- **Keep the tables and drop only the code.** judgment: leaves unowned schema with
  `ON DELETE RESTRICT` foreign keys into identity tables that no code maintains.
- **Point alias and hardlink attach at the artifact-intent lock.** verified:
  `rg -n 'attach_local_hardlink_location_in_tx' crates` at `6d235b29` shows the hardlink attach
  is called from scan publication (`voom-control-plane/src/scan/publish.rs`). A source-version
  pin would make scan publication of a hardlinked copy fail while that version has an open
  artifact commit. That is a new production refusal, and issue #996 did not ask for it. The
  lock would also protect nothing, because an artifact commit never retires a source-version
  location (Decision 3).
- **Drop the tables without a guard.** judgment: the guard costs one statement and makes the
  drop provably lossless. Without it, the irreversible step depends on the claim that no rows
  exist.
- **Also refuse when `commit.*` events exist.** verified: `crates/voom-store/src/repo/audit/events.rs`
  at `6d235b29` skips an event whose kind does not parse, before it decodes the subject. No
  read fails, and an append-only log cannot be cleaned, so refusing would strand the database
  with no remedy.
- **Edit `migrations/0001_schema.sql` in place.** verified: `crates/voom-store/src/schema.rs`
  checks each shipped migration's version and checksum against `_sqlx_migrations`, so an
  edited 0001 breaks every database that already applied it.
