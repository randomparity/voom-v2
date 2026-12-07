-- Migration 0048 (physical version 11): drop the destructive commit gate's
-- tables (issue #996, ADR 0152). No production path ever wrote them. The
-- guard fails the whole migration if either table holds a row, so only empty
-- tables are dropped. Scope members go first: they reference commit_intents.
--
-- Rollback: a pre-0048 binary rejects physical version 11 with
-- DB_SCHEMA_TOO_NEW. Restore the pre-upgrade database copy to roll back.

CREATE TEMP TABLE _0048_no_commit_intent_rows (
    no_rows INTEGER NOT NULL CHECK (no_rows = 1)
);
INSERT INTO _0048_no_commit_intent_rows (no_rows)
SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM commit_intents)
             AND NOT EXISTS (SELECT 1 FROM commit_intent_scope_members)
       THEN 1 END;
DROP TABLE _0048_no_commit_intent_rows;

DROP TABLE commit_intent_scope_members;
DROP TABLE commit_intents;
