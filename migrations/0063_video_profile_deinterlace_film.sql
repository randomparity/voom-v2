-- Migration 0063 (physical version 25): a stored video profile can ask for the
-- pictures of a film (issue #1446, ADR 0191).
--
-- SQLite cannot alter a CHECK in place, so the column is replaced. Existing
-- values stay as they are.
--
-- Rollback: an older binary rejects physical version 25 with
-- DB_SCHEMA_TOO_NEW. Restore the pre-upgrade database copy to roll back.

ALTER TABLE video_profiles ADD COLUMN deinterlace_0063 TEXT NOT NULL DEFAULT 'off'
  CHECK (deinterlace_0063 IN ('off', 'auto', 'film'));
UPDATE video_profiles SET deinterlace_0063 = deinterlace;
ALTER TABLE video_profiles DROP COLUMN deinterlace;
ALTER TABLE video_profiles RENAME COLUMN deinterlace_0063 TO deinterlace;
