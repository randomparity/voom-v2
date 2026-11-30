-- Migration 0047 (physical version 10): abandoned extraction operations
-- release their output target paths (issue #973, ADR 0150).
--
-- `audio_extract_operation_outputs.target_path` loses its column UNIQUE.
-- Uniqueness becomes a partial unique index over reserved outputs, and an
-- output is released only when its operation is `abandoned`. A partial index
-- cannot read the parent's state, so `target_reserved` denormalizes it, and
-- two triggers refuse a release under a live operation. SQLite cannot drop a
-- column constraint in place, so the table is rebuilt. Lineage restricts
-- output deletion and is the only table that references outputs, so it is
-- snapshotted, emptied and reinserted with its IDs (the ADR 0148 pattern).
-- Every other column, CHECK and UNIQUE is unchanged.
--
-- Rollback: a pre-0047 binary rejects physical version 10 with
-- DB_SCHEMA_TOO_NEW. Restore the pre-upgrade database copy to roll back.

-- ---------------------------------------------------------------------------
-- 1. Snapshot lineage and empty it so the outputs table can be dropped.
-- ---------------------------------------------------------------------------
CREATE TEMP TABLE _0047_lineage AS SELECT * FROM audio_extract_output_lineage;
DELETE FROM audio_extract_output_lineage;

-- ---------------------------------------------------------------------------
-- 2. Rebuild the outputs table with a releasable target reservation.
-- ---------------------------------------------------------------------------
CREATE TABLE audio_extract_operation_outputs_0047_next (
    id                           INTEGER PRIMARY KEY,
    operation_id                 INTEGER NOT NULL
        REFERENCES audio_extract_operations(id) ON DELETE CASCADE,
    ordinal                      INTEGER NOT NULL CHECK (ordinal >= 0),
    output_id                    TEXT,
    source_snapshot_stream_id    TEXT NOT NULL
        CHECK (length(source_snapshot_stream_id) > 0),
    source_provider_stream_index INTEGER NOT NULL
        CHECK (source_provider_stream_index >= 0),
    bundle_role                  TEXT NOT NULL
        CHECK (bundle_role IN ('commentary_audio','external_audio')),
    target_path                  TEXT NOT NULL CHECK (length(target_path) > 0),
    staging_path                 TEXT,
    temp_path                    TEXT,
    expected_size_bytes          INTEGER CHECK (expected_size_bytes >= 0),
    expected_checksum            TEXT,
    artifact_handle_id           INTEGER UNIQUE
        REFERENCES artifact_handles(id) ON DELETE RESTRICT,
    artifact_location_id         INTEGER UNIQUE
        REFERENCES artifact_locations(id) ON DELETE RESTRICT,
    verification_id              INTEGER UNIQUE
        REFERENCES artifact_verifications(id) ON DELETE RESTRICT,
    commit_record_id             INTEGER UNIQUE
        REFERENCES artifact_commit_records(id) ON DELETE RESTRICT,
    probe_worker_id              INTEGER REFERENCES workers(id) ON DELETE RESTRICT,
    probe_payload                TEXT CHECK (probe_payload IS NULL OR json_valid(probe_payload)),
    result_file_asset_id         INTEGER UNIQUE
        REFERENCES file_assets(id) ON DELETE RESTRICT,
    result_file_version_id       INTEGER UNIQUE
        REFERENCES file_versions(id) ON DELETE RESTRICT,
    result_file_location_id      INTEGER UNIQUE
        REFERENCES file_locations(id) ON DELETE RESTRICT,
    result_media_snapshot_id     INTEGER UNIQUE
        REFERENCES media_snapshots(id) ON DELETE RESTRICT,
    bundle_member_id             INTEGER UNIQUE
        REFERENCES asset_bundle_members(id) ON DELETE RESTRICT,
    result_facts                 TEXT CHECK (result_facts IS NULL OR json_valid(result_facts)),
    target_reserved              INTEGER NOT NULL DEFAULT 1 CHECK (target_reserved IN (0,1)),
    UNIQUE (operation_id, ordinal),
    UNIQUE (operation_id, output_id),
    CHECK (
        (expected_size_bytes IS NULL AND expected_checksum IS NULL)
        OR
        (expected_size_bytes IS NOT NULL AND expected_checksum IS NOT NULL)
    ),
    CHECK (
        (artifact_handle_id IS NULL AND artifact_location_id IS NULL)
        OR
        (artifact_handle_id IS NOT NULL AND artifact_location_id IS NOT NULL)
    ),
    CHECK (
        verification_id IS NULL
        OR (artifact_handle_id IS NOT NULL AND artifact_location_id IS NOT NULL)
    ),
    CHECK (
        (probe_worker_id IS NULL AND probe_payload IS NULL)
        OR
        (probe_worker_id IS NOT NULL AND probe_payload IS NOT NULL)
    ),
    CHECK (commit_record_id IS NULL OR verification_id IS NOT NULL),
    CHECK (
        (result_file_asset_id IS NULL
         AND result_file_version_id IS NULL
         AND result_file_location_id IS NULL
         AND result_media_snapshot_id IS NULL
         AND bundle_member_id IS NULL)
        OR
        (result_file_asset_id IS NOT NULL
         AND result_file_version_id IS NOT NULL
         AND result_file_location_id IS NOT NULL
         AND result_media_snapshot_id IS NOT NULL
         AND bundle_member_id IS NOT NULL)
    )
) STRICT;

INSERT INTO audio_extract_operation_outputs_0047_next (
    id, operation_id, ordinal, output_id, source_snapshot_stream_id,
    source_provider_stream_index, bundle_role, target_path, staging_path, temp_path,
    expected_size_bytes, expected_checksum, artifact_handle_id, artifact_location_id,
    verification_id, commit_record_id, probe_worker_id, probe_payload,
    result_file_asset_id, result_file_version_id, result_file_location_id,
    result_media_snapshot_id, bundle_member_id, result_facts, target_reserved
)
SELECT
    output.id, output.operation_id, output.ordinal, output.output_id,
    output.source_snapshot_stream_id, output.source_provider_stream_index,
    output.bundle_role, output.target_path, output.staging_path, output.temp_path,
    output.expected_size_bytes, output.expected_checksum, output.artifact_handle_id,
    output.artifact_location_id, output.verification_id, output.commit_record_id,
    output.probe_worker_id, output.probe_payload, output.result_file_asset_id,
    output.result_file_version_id, output.result_file_location_id,
    output.result_media_snapshot_id, output.bundle_member_id, output.result_facts,
    CASE operation.state WHEN 'abandoned' THEN 0 ELSE 1 END
FROM audio_extract_operation_outputs output
JOIN audio_extract_operations operation ON operation.id = output.operation_id;

DROP TABLE audio_extract_operation_outputs;
ALTER TABLE audio_extract_operation_outputs_0047_next
    RENAME TO audio_extract_operation_outputs;

CREATE UNIQUE INDEX audio_extract_operation_outputs_reserved_target
    ON audio_extract_operation_outputs (target_path)
    WHERE target_reserved = 1;

-- ---------------------------------------------------------------------------
-- 3. Only an abandoned operation's outputs may be released, and never back.
-- ---------------------------------------------------------------------------
CREATE TRIGGER audio_extract_operation_outputs_release_insert
BEFORE INSERT ON audio_extract_operation_outputs
WHEN NEW.target_reserved = 0
 AND NOT EXISTS (SELECT 1 FROM audio_extract_operations operation
                 WHERE operation.id = NEW.operation_id AND operation.state = 'abandoned')
BEGIN
    SELECT RAISE(ABORT, 'audio extraction output target released without an abandoned operation');
END;

CREATE TRIGGER audio_extract_operation_outputs_release_update
BEFORE UPDATE OF target_reserved ON audio_extract_operation_outputs
WHEN NEW.target_reserved IS NOT OLD.target_reserved
 AND (OLD.target_reserved = 0
      OR NOT EXISTS (SELECT 1 FROM audio_extract_operations operation
                     WHERE operation.id = NEW.operation_id AND operation.state = 'abandoned'))
BEGIN
    SELECT RAISE(ABORT, 'audio extraction output target released without an abandoned operation');
END;

-- ---------------------------------------------------------------------------
-- 4. Restore lineage with its IDs, then drop the snapshot.
-- ---------------------------------------------------------------------------
INSERT INTO audio_extract_output_lineage SELECT * FROM _0047_lineage;
DROP TABLE _0047_lineage;
