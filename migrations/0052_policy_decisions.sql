-- Migration 0052 (physical version 14): one row for each policy statement and
-- file a run decided on, and the policy version of each job (issue #1247,
-- ADR 0168).
--
-- Ids of other tables are plain numbers, not foreign keys: a record must
-- outlive the rows it names.
--
-- Additive only. Rolling back means dropping this table and column or
-- restoring the pre-upgrade database copy; an older binary rejects physical
-- version 14 with DB_SCHEMA_TOO_NEW.

-- NULL for jobs opened before this migration and for jobs that run no policy.
ALTER TABLE jobs ADD COLUMN policy_version_id INTEGER;

CREATE TABLE policy_decisions (
    id                 INTEGER PRIMARY KEY,
    job_id             INTEGER NOT NULL,
    branch_id          TEXT NOT NULL,
    phase_ordinal      INTEGER NOT NULL CHECK (phase_ordinal >= 0),
    phase_name         TEXT NOT NULL,
    statement_ordinal  INTEGER NOT NULL CHECK (statement_ordinal >= 0),
    policy_version_id  INTEGER,
    -- The file as it was when the phase was planned, and the facts used.
    file_version_id    INTEGER NOT NULL,
    media_snapshot_id  INTEGER NOT NULL,
    -- Where the statement stands in the phase.
    location           TEXT NOT NULL,
    kind               TEXT NOT NULL,
    statement          TEXT NOT NULL CHECK (json_valid(statement)),
    conditions         TEXT NOT NULL
        CHECK (json_valid(conditions) AND json_type(conditions) = 'array'),
    outcome            TEXT NOT NULL
        CHECK (outcome IN ('run', 'already_compliant', 'blocked', 'skipped')),
    reason             TEXT NOT NULL,
    -- NULL for a skipped statement.
    settings           TEXT CHECK (json_valid(settings)),
    -- The plan node the statement led to; statements can share one.
    node_id            TEXT,
    created_at         TEXT NOT NULL,
    UNIQUE (job_id, branch_id, phase_ordinal, statement_ordinal),
    CHECK ((outcome = 'skipped') = (node_id IS NULL)),
    CHECK ((settings IS NULL) = (node_id IS NULL))
) STRICT;

CREATE INDEX tool_runs_by_file_version
    ON tool_runs (file_version_id) WHERE file_version_id IS NOT NULL;
