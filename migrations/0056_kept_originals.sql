-- Migration 0056 (physical version 18): one row each time a video step ended
-- with the original kept (issue #1270, ADR 0174). Later runs with the same file
-- version and settings skip the step.
--
-- Ids of other tables are plain numbers, not foreign keys: a record must
-- outlive the rows it names.
--
-- Additive only. Rolling back means dropping this table or restoring the
-- pre-upgrade database copy; an older binary rejects physical version 18 with
-- DB_SCHEMA_TOO_NEW.
CREATE TABLE kept_originals (
    id               INTEGER PRIMARY KEY,
    file_version_id  INTEGER NOT NULL,
    -- The video settings as the policy states them.
    settings         TEXT NOT NULL CHECK (json_valid(settings)),
    -- The reason and its numbers.
    kept             TEXT NOT NULL CHECK (json_valid(kept)),
    ticket_id        INTEGER NOT NULL,
    created_at       TEXT NOT NULL
) STRICT;

CREATE INDEX kept_originals_by_file_version ON kept_originals (file_version_id);
