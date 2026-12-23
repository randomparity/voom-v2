-- Migration 0054 (physical version 16): lookahead, B-frames, keyframe distance,
-- bitrate ceiling and adaptive quantization of a stored video profile
-- (issue #1249, ADR 0170), as one JSON object.
--
-- Every existing profile gets '{}', which leaves these choices to the encoder
-- as before.
--
-- Additive only. Rolling back means dropping this column or restoring the
-- pre-upgrade database copy; an older binary rejects physical version 16 with
-- DB_SCHEMA_TOO_NEW.

ALTER TABLE video_profiles ADD COLUMN tuning TEXT NOT NULL DEFAULT '{}'
  CHECK (json_valid(tuning) AND json_type(tuning) = 'object');
