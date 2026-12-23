-- Migration 0050 (physical version 12): index the unindexed foreign-key
-- columns that reference `workers` or `node_incarnations`, plus the
-- `artifact_commit_intents` handle and verification lookups (issue #1035).
--
-- With `PRAGMA foreign_keys = ON`, deleting a `workers` or `node_incarnations`
-- row makes SQLite probe every referencing column. A child column that is not
-- the leading column of a full (non-partial) index forces a scan of that table
-- on every delete. The set below was derived from `pragma_foreign_key_list`
-- against `pragma_index_list` on the schema migrated through 0048.
--
-- Additive only: no table, constraint, or data change. Rolling back means
-- dropping these indexes or restoring the pre-upgrade database copy; a
-- pre-0050 binary rejects physical version 12 with DB_SCHEMA_TOO_NEW.

-- workers(id) referrers
CREATE INDEX media_snapshots_by_probed_by
    ON media_snapshots (probed_by);
CREATE INDEX remote_idempotency_by_worker
    ON remote_idempotency_keys (worker_id);
CREATE INDEX artifact_verifications_by_worker
    ON artifact_verifications (worker_id);
CREATE INDEX audio_extract_dispatch_attempts_by_worker
    ON audio_extract_dispatch_attempts (worker_id);
CREATE INDEX audio_extract_operation_outputs_by_probe_worker
    ON audio_extract_operation_outputs (probe_worker_id);
CREATE INDEX audio_synthesis_dispatch_attempts_by_worker
    ON audio_synthesis_dispatch_attempts (worker_id);
CREATE INDEX audio_synthesis_operations_by_probe_worker
    ON audio_synthesis_operations (probe_worker_id);

-- node_incarnations referrers
CREATE INDEX nodes_by_active_incarnation
    ON nodes (active_incarnation_id);
CREATE INDEX scan_sessions_by_owner_incarnation
    ON scan_sessions (owner_incarnation_id, owner_node_id);
CREATE INDEX artifact_commit_intents_by_owner_incarnation
    ON artifact_commit_intents (owner_incarnation_id);

-- artifact_commit_intents lookups
CREATE INDEX artifact_commit_intents_by_artifact_handle
    ON artifact_commit_intents (artifact_handle_id);
CREATE INDEX artifact_commit_intents_by_verification
    ON artifact_commit_intents (verification_id);
