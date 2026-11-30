-- Migration 0046 (physical version 9): terminal abandoned extraction
-- operations (issue #958, ADR 0148).
--
-- `audio_extract_operations.state` gains the terminal value `abandoned`.
-- SQLite cannot alter a CHECK in place, so the table is rebuilt. Outputs,
-- dispatch attempts, and attempt paths cascade from it, and lineage
-- restricts output deletion, so dropping the parent would delete the ledger
-- (or abort). PRAGMA foreign_keys cannot change inside ADR 0068's migration
-- transaction. The child rows are therefore snapshotted, the parent is
-- rebuilt, and the children are reinserted parent-first with their IDs.
-- Child DDL, indexes, and every existing row are unchanged.
--
-- Rollback: a pre-0046 binary rejects physical version 9 with
-- DB_SCHEMA_TOO_NEW. Restore the pre-upgrade database copy to roll back.

-- ---------------------------------------------------------------------------
-- 1. Snapshot every child row before the parent drop cascades.
-- ---------------------------------------------------------------------------
CREATE TEMP TABLE _0046_outputs AS SELECT * FROM audio_extract_operation_outputs;
CREATE TEMP TABLE _0046_attempts AS SELECT * FROM audio_extract_dispatch_attempts;
CREATE TEMP TABLE _0046_attempt_paths AS SELECT * FROM audio_extract_dispatch_attempt_paths;
CREATE TEMP TABLE _0046_lineage AS SELECT * FROM audio_extract_output_lineage;

-- Lineage restricts output deletion; empty it so the cascade can run.
DELETE FROM audio_extract_output_lineage;

-- ---------------------------------------------------------------------------
-- 2. Rebuild the operation table with the terminal abandoned state.
-- ---------------------------------------------------------------------------
CREATE TABLE audio_extract_operations_0046_next (
    id                          INTEGER PRIMARY KEY,
    operation_key               TEXT NOT NULL UNIQUE CHECK (length(operation_key) > 0),
    operation_id                TEXT CHECK (operation_id IS NULL OR length(operation_id) > 0),
    source_file_version_id      INTEGER NOT NULL
        REFERENCES file_versions(id) ON DELETE RESTRICT,
    source_bundle_id            INTEGER NOT NULL
        REFERENCES asset_bundles(id) ON DELETE RESTRICT,
    source_media_snapshot_id    INTEGER NOT NULL
        REFERENCES media_snapshots(id) ON DELETE RESTRICT,
    state                       TEXT NOT NULL
        CHECK (state IN ('planned','staged','prepared','recovery_required','committed',
                         'abandoned')),
    dispatch_generation         INTEGER NOT NULL DEFAULT 0
        CHECK (dispatch_generation >= 0),
    claim_lease_id              INTEGER REFERENCES leases(id) ON DELETE RESTRICT,
    claim_token                 TEXT,
    claim_expires_at            TEXT,
    recovery_failure_class      TEXT,
    recovery_error_code         TEXT,
    recovery_message            TEXT,
    worker_result               TEXT CHECK (worker_result IS NULL OR json_valid(worker_result)),
    created_at                  TEXT NOT NULL,
    finished_at                 TEXT,
    CHECK (
        (claim_lease_id IS NULL AND claim_token IS NULL AND claim_expires_at IS NULL)
        OR
        (claim_lease_id IS NOT NULL AND length(claim_token) > 0
         AND claim_expires_at IS NOT NULL)
    ),
    CHECK (
        (state IN ('committed','abandoned') AND finished_at IS NOT NULL)
        OR
        (state NOT IN ('committed','abandoned') AND finished_at IS NULL)
    ),
    CHECK (state != 'abandoned' OR claim_lease_id IS NULL),
    CHECK (
        (state = 'recovery_required'
         AND recovery_failure_class IS NOT NULL
         AND recovery_error_code IS NOT NULL
         AND recovery_message IS NOT NULL)
        OR
        (state != 'recovery_required'
         AND recovery_failure_class IS NULL
         AND recovery_error_code IS NULL
         AND recovery_message IS NULL)
    )
) STRICT;

INSERT INTO audio_extract_operations_0046_next (
    id, operation_key, operation_id, source_file_version_id, source_bundle_id,
    source_media_snapshot_id, state, dispatch_generation, claim_lease_id, claim_token,
    claim_expires_at, recovery_failure_class, recovery_error_code, recovery_message,
    worker_result, created_at, finished_at
)
SELECT
    id, operation_key, operation_id, source_file_version_id, source_bundle_id,
    source_media_snapshot_id, state, dispatch_generation, claim_lease_id, claim_token,
    claim_expires_at, recovery_failure_class, recovery_error_code, recovery_message,
    worker_result, created_at, finished_at
FROM audio_extract_operations;

DROP TABLE audio_extract_operations;
ALTER TABLE audio_extract_operations_0046_next RENAME TO audio_extract_operations;

CREATE INDEX audio_extract_operations_by_source
    ON audio_extract_operations (source_file_version_id, id);
CREATE INDEX audio_extract_operations_by_state
    ON audio_extract_operations (state, id);

-- ---------------------------------------------------------------------------
-- 3. Restore the children parent-first, then drop the snapshots.
-- ---------------------------------------------------------------------------
INSERT INTO audio_extract_operation_outputs SELECT * FROM _0046_outputs;
INSERT INTO audio_extract_dispatch_attempts SELECT * FROM _0046_attempts;
INSERT INTO audio_extract_dispatch_attempt_paths SELECT * FROM _0046_attempt_paths;
INSERT INTO audio_extract_output_lineage SELECT * FROM _0046_lineage;

DROP TABLE _0046_outputs;
DROP TABLE _0046_attempts;
DROP TABLE _0046_attempt_paths;
DROP TABLE _0046_lineage;
