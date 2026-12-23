# FK delete-target indexes (issue #1035)

## Problem

With `PRAGMA foreign_keys = ON`, deleting a `workers` or `node_incarnations`
row probes every referencing column. A referencing column that is not the
leading column of a full (non-partial) index makes that probe a table scan.

## Decision

One additive migration, `0050_fk_delete_target_indexes.sql`, registered as
physical version 12. Number 0050 was assigned by the campaign (0049 was
reserved and unused). No ADR: the change adds indexes only; no table,
constraint, or data changes.

The index set was derived from `pragma_foreign_key_list` against
`pragma_index_list` on the schema migrated through 0048, counting only
non-partial indexes (a partial index cannot serve the FK probe) and ignoring
single-column integer primary keys.

| Child | Columns | Parent |
|---|---|---|
| `media_snapshots` | `probed_by` | `workers` |
| `remote_idempotency_keys` | `worker_id` | `workers` |
| `artifact_verifications` | `worker_id` | `workers` |
| `audio_extract_dispatch_attempts` | `worker_id` | `workers` |
| `audio_extract_operation_outputs` | `probe_worker_id` | `workers` |
| `audio_synthesis_dispatch_attempts` | `worker_id` | `workers` |
| `audio_synthesis_operations` | `probe_worker_id` | `workers` |
| `nodes` | `active_incarnation_id` | `node_incarnations` |
| `scan_sessions` | `owner_incarnation_id, owner_node_id` | `node_incarnations` |
| `artifact_commit_intents` | `owner_incarnation_id` | `node_incarnations` |
| `artifact_commit_intents` | `artifact_handle_id` | `artifact_handles` (issue-named lookup) |
| `artifact_commit_intents` | `verification_id` | `artifact_verifications` (issue-named lookup) |

`artifact_commit_intents` survives #996 (0048 dropped only `commit_intents`
and `commit_intent_scope_members`; `artifact_commit_intents` was recreated in
0043 and is untouched). Indexes are full, not partial, so the FK probe can use
them. Other tables' unindexed FKs to other parents are out of scope.

## Tests

`migration_0050_indexes_every_workers_and_incarnation_foreign_key` reads the
FK set from the live schema, runs `EXPLAIN QUERY PLAN` for each child probe,
asserts the schema through version 11 has scans, and that after
the real upgrade every probe is an index `SEARCH`. Migration-count assertions
elsewhere move from 11 to 12.

## Rollback

A pre-0050 binary rejects physical version 12 with `DB_SCHEMA_TOO_NEW`;
restore the pre-upgrade database copy, or drop the twelve indexes.
