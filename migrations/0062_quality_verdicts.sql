-- Migration 0062 (physical version 24): limits, verdicts and decisions for the
-- scores of converted files, and issues of the kind `low_quality` (issue
-- #1399, ADR 0189).
--
-- `quality_checks` and `quality_check_scorers` only gain columns; existing
-- checks have no limits and so no verdict.
--
-- SQLite cannot alter a CHECK in place, so `issues` is rebuilt. Dropping it
-- would delete its links and is refused while a policy input names an issue.
-- PRAGMA foreign_keys cannot change inside ADR 0068's migration transaction,
-- so the links and those references are saved first and put back afterwards.
--
-- Rollback: an older binary rejects physical version 24 with
-- DB_SCHEMA_TOO_NEW. Restore the pre-upgrade database copy to roll back.

-- The job whose policy asked for the check.
ALTER TABLE quality_checks ADD COLUMN job_id INTEGER;
-- The limits at that time, such as ["vmaf.average >= 93"].
ALTER TABLE quality_checks ADD COLUMN limits TEXT CHECK (json_valid(limits));
-- Whether the user decides about a file that misses a limit.
ALTER TABLE quality_checks ADD COLUMN needs_review INTEGER NOT NULL DEFAULT 0
    CHECK (needs_review IN (0, 1));
-- Set when every scorer is done. Only a check with limits gets one.
ALTER TABLE quality_checks ADD COLUMN verdict TEXT
    CHECK (verdict IN ('passed', 'low', 'not_scored'));
-- Why no scorer could be asked.
ALTER TABLE quality_checks ADD COLUMN failed TEXT;

ALTER TABLE quality_check_scorers ADD COLUMN verdict TEXT
    CHECK (verdict IN ('passed', 'low', 'not_scored'));

CREATE INDEX quality_checks_by_original_version ON quality_checks (original_version_id);

-- What the user decided about a check. The newest counts.
CREATE TABLE quality_decisions (
    id          INTEGER PRIMARY KEY,
    check_id    INTEGER NOT NULL REFERENCES quality_checks(id) ON DELETE CASCADE,
    decision    TEXT NOT NULL CHECK (decision IN ('accepted', 'rejected')),
    decided_at  TEXT NOT NULL
) STRICT;

CREATE INDEX quality_decisions_by_check ON quality_decisions (check_id);

CREATE TEMP TABLE _0062_links AS SELECT * FROM issue_links;
CREATE TEMP TABLE _0062_inputs AS
    SELECT id, existing_issue_id FROM policy_issue_inputs WHERE existing_issue_id IS NOT NULL;
UPDATE policy_issue_inputs SET existing_issue_id = NULL WHERE existing_issue_id IS NOT NULL;

CREATE TABLE issues_0062_next (
    id                INTEGER PRIMARY KEY,
    kind              TEXT NOT NULL
        CHECK (kind IN (
            'unknown_identity','missing_subtitle','duplicate_candidate',
            'policy_noncompliant','health_failed','external_sync_failed',
            'artifact_unavailable','variant_retention_conflict',
            'worker_untrusted','terminal_failure','low_quality'
        )),
    severity          TEXT NOT NULL
        CHECK (severity IN ('critical','high','medium','low','info')),
    priority          TEXT NOT NULL
        CHECK (priority IN ('urgent','high','normal','low','someday')),
    priority_source   TEXT NOT NULL
        CHECK (priority_source IN ('system','user','policy','external')),
    priority_reason   TEXT,
    status            TEXT NOT NULL
        CHECK (status IN ('open','planned','resolved','suppressed','accepted')),
    suppressed_until  TEXT,
    title             TEXT NOT NULL,
    body              TEXT NOT NULL,
    created_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL,
    resolved_at       TEXT,
    epoch             INTEGER NOT NULL DEFAULT 0,
    dedupe_key        TEXT,
    -- Resolved status implies a resolved_at timestamp; non-resolved leaves it NULL.
    CHECK (
        (status = 'resolved' AND resolved_at IS NOT NULL)
     OR (status <> 'resolved' AND resolved_at IS NULL)
    ),
    -- Suppressed status implies a suppressed_until horizon; non-suppressed leaves it NULL.
    CHECK (
        (status = 'suppressed' AND suppressed_until IS NOT NULL)
     OR (status <> 'suppressed' AND suppressed_until IS NULL)
    )
) STRICT;

INSERT INTO issues_0062_next (
    id, kind, severity, priority, priority_source, priority_reason, status, suppressed_until,
    title, body, created_at, updated_at, resolved_at, epoch, dedupe_key
)
SELECT
    id, kind, severity, priority, priority_source, priority_reason, status, suppressed_until,
    title, body, created_at, updated_at, resolved_at, epoch, dedupe_key
FROM issues;

DROP TABLE issues;
ALTER TABLE issues_0062_next RENAME TO issues;

CREATE INDEX issues_by_status_priority
    ON issues (status, priority);
CREATE INDEX issues_by_kind
    ON issues (kind);
CREATE UNIQUE INDEX issues_dedupe_key_unique
    ON issues (dedupe_key)
    WHERE dedupe_key IS NOT NULL;

INSERT INTO issue_links SELECT * FROM _0062_links;
UPDATE policy_issue_inputs
    SET existing_issue_id = saved.existing_issue_id
    FROM _0062_inputs AS saved WHERE saved.id = policy_issue_inputs.id;

DROP TABLE _0062_links;
DROP TABLE _0062_inputs;
