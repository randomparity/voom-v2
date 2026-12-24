-- Migration 0055 (physical version 17): options of one encoder that a stored video
-- profile sets under the encoder's own names (issue #1250, ADR 0171), as one JSON
-- object of names and values.
--
-- Every existing profile gets '{}', which leaves these choices to the encoder
-- as before.
--
-- Additive only. Rolling back means dropping this column or restoring the
-- pre-upgrade database copy; an older binary rejects physical version 17 with
-- DB_SCHEMA_TOO_NEW.

ALTER TABLE video_profiles ADD COLUMN encoder_options TEXT NOT NULL DEFAULT '{}'
  CHECK (json_valid(encoder_options) AND json_type(encoder_options) = 'object');
