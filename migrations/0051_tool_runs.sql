-- Migration 0051 (physical version 13): one row for each FFmpeg, ffprobe or
-- mkvmerge process a worker ran (issue #1246, ADR 0167).
--
-- Ids of other tables are plain numbers, not foreign keys: a record must
-- outlive the workers and sessions it names.
--
-- Additive only. Rolling back means dropping this table or restoring the
-- pre-upgrade database copy; an older binary rejects physical version 13 with
-- DB_SCHEMA_TOO_NEW.
CREATE TABLE tool_runs (
    -- Rows of one lease are in the order its tools started.
    id                    INTEGER PRIMARY KEY,
    run_id                TEXT NOT NULL UNIQUE
        CHECK (length(CAST(run_id AS BLOB)) BETWEEN 1 AND 64),
    node_id               INTEGER NOT NULL,
    worker_id             INTEGER NOT NULL,
    -- Both NULL for a check a worker made at startup.
    lease_id              INTEGER,
    ticket_id             INTEGER,
    scan_session_id       INTEGER,
    -- The file the job or scan was working on.
    storage_root_id       INTEGER,
    relative_path         TEXT,
    -- For a scanned file, set when the scan publishes it.
    file_version_id       INTEGER,
    purpose               TEXT NOT NULL,
    tool                  TEXT NOT NULL,
    tool_version          TEXT,
    program               TEXT NOT NULL,
    args                  TEXT NOT NULL
        CHECK (json_valid(args) AND json_type(args) = 'array'),
    cuda_visible_devices  TEXT,
    started_at            TEXT NOT NULL,
    -- NULL until the result arrives.
    duration_ms           INTEGER CHECK (duration_ms >= 0),
    exit_code             INTEGER,
    signal                INTEGER,
    failure               TEXT CHECK (length(CAST(failure AS BLOB)) <= 4096),
    log_tail              TEXT CHECK (length(CAST(log_tail AS BLOB)) <= 4096),
    -- A report arrived after the lease had ended.
    late                  INTEGER NOT NULL DEFAULT 0 CHECK (late IN (0, 1)),
    CHECK ((lease_id IS NULL) = (ticket_id IS NULL)),
    CHECK ((duration_ms IS NULL) = (log_tail IS NULL)),
    CHECK (duration_ms IS NOT NULL
        OR (exit_code IS NULL AND signal IS NULL AND failure IS NULL))
) STRICT;

CREATE INDEX tool_runs_by_lease
    ON tool_runs (lease_id) WHERE lease_id IS NOT NULL;
CREATE INDEX tool_runs_by_scanned_file
    ON tool_runs (scan_session_id, relative_path) WHERE scan_session_id IS NOT NULL;
