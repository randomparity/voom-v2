-- The mark records publication at acceptance. Completion-only writers omit it.
ALTER TABLE scan_observation_batches
ADD COLUMN published_at_acceptance INTEGER NOT NULL DEFAULT 0
    CHECK (published_at_acceptance IN (0, 1));
