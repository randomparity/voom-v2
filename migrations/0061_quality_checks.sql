-- Migration 0061 (physical version 23): the scores of converted files against
-- their originals (issue #1397, ADR 0189). A new check adds rows and leaves
-- earlier ones as they are.
--
-- Ids of other tables are plain numbers, not foreign keys: a record must
-- outlive the rows it names.
--
-- Additive only. Rolling back means dropping these tables or restoring the
-- pre-upgrade database copy; an older binary rejects physical version 23 with
-- DB_SCHEMA_TOO_NEW.
CREATE TABLE quality_checks (
    id                   INTEGER PRIMARY KEY,
    file_version_id      INTEGER NOT NULL,
    original_version_id  INTEGER NOT NULL,
    requested_at         TEXT NOT NULL
) STRICT;

CREATE INDEX quality_checks_by_file_version ON quality_checks (file_version_id);

CREATE TABLE quality_check_scorers (
    check_id        INTEGER NOT NULL REFERENCES quality_checks(id) ON DELETE CASCADE,
    scorer          TEXT NOT NULL,
    ticket_id       INTEGER NOT NULL,
    -- Why this scorer could not score the files, while others of the same
    -- ticket could.
    failed          TEXT,
    -- The rest is set together, once the scorer has a result.
    scorer_version  TEXT,
    -- Each measure with its value, range and meaning, so that it can be read
    -- when no worker has this scorer any more.
    measures        TEXT CHECK (json_valid(measures)),
    -- The weakest scenes of each measure.
    scenes          TEXT CHECK (json_valid(scenes)),
    scored_at       TEXT,
    PRIMARY KEY (check_id, scorer),
    CHECK (failed IS NULL OR scored_at IS NULL),
    CHECK ((scored_at IS NULL) = (scorer_version IS NULL)),
    CHECK ((scored_at IS NULL) = (measures IS NULL)),
    CHECK ((scored_at IS NULL) = (scenes IS NULL))
) STRICT;

CREATE INDEX quality_check_scorers_by_ticket ON quality_check_scorers (ticket_id);
