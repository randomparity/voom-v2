-- Only full traversals have authority to reconcile file locations.
ALTER TABLE scan_sessions ADD COLUMN scope TEXT NOT NULL DEFAULT 'full'
    CHECK (scope IN ('full', 'inventory', 'verify'));
ALTER TABLE scan_sessions ADD COLUMN target_locator TEXT
    CHECK ((scope = 'verify') = (target_locator IS NOT NULL));

-- A durable address points to its latest metadata observation, never to an
-- invented file version. One active session per root serializes updates.
CREATE TABLE inventory_entries (
    id INTEGER PRIMARY KEY,
    storage_root_id INTEGER NOT NULL REFERENCES library_roots(id) ON DELETE RESTRICT,
    provider_relative_locator TEXT NOT NULL,
    last_session_id INTEGER NOT NULL,
    verified_at TEXT,
    -- A later delivery to the same path has a different location and remains eligible.
    withheld_location_id INTEGER REFERENCES file_locations(id) ON DELETE RESTRICT,
    missing INTEGER NOT NULL DEFAULT 0 CHECK (missing IN (0, 1)),
    CHECK (verified_at IS NULL OR withheld_location_id IS NULL),
    UNIQUE (storage_root_id, provider_relative_locator),
    FOREIGN KEY (last_session_id, provider_relative_locator)
        REFERENCES scan_observations(scan_session_id, provider_relative_locator) ON DELETE RESTRICT
) STRICT;
CREATE INDEX inventory_by_root ON inventory_entries(storage_root_id, id);
CREATE INDEX inventory_by_observation ON inventory_entries(last_session_id, provider_relative_locator);
CREATE INDEX inventory_by_withheld_location ON inventory_entries(withheld_location_id);
