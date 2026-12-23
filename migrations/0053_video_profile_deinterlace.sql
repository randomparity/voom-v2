-- Migration 0053 (physical version 15): whether a stored video profile
-- deinterlaces files that are marked interlaced (issue #1248, ADR 0169).
--
-- Every existing profile gets 'off', which is how it behaved before.
--
-- Additive only. Rolling back means dropping this column or restoring the
-- pre-upgrade database copy; an older binary rejects physical version 15 with
-- DB_SCHEMA_TOO_NEW.

ALTER TABLE video_profiles ADD COLUMN deinterlace TEXT NOT NULL DEFAULT 'off'
  CHECK (deinterlace IN ('off', 'auto'));
