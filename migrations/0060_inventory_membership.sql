-- Completed membership is a revision of the observed primary, not evidence.
-- Nonempty groups may be staged while the root session runs. Only completion
-- installs current references. Existing sightings have no grouping proof.
CREATE TABLE inventory_groups (
    session_id INTEGER NOT NULL,
    primary_locator TEXT NOT NULL,
    sidecars_json TEXT NOT NULL CHECK (json_valid(sidecars_json) AND json_type(sidecars_json) = 'array'),
    PRIMARY KEY (session_id, primary_locator),
    FOREIGN KEY (session_id, primary_locator)
        REFERENCES scan_observations(scan_session_id, provider_relative_locator) ON DELETE RESTRICT
) STRICT;
ALTER TABLE inventory_entries ADD COLUMN membership_session_id INTEGER
    REFERENCES scan_sessions(id) ON DELETE RESTRICT;
ALTER TABLE scan_sessions ADD COLUMN scoped_lease_id INTEGER
    REFERENCES leases(id) ON DELETE RESTRICT CHECK (scoped_lease_id IS NULL OR scope = 'inventory');
CREATE INDEX inventory_entries_by_membership ON inventory_entries(membership_session_id);
CREATE INDEX scan_sessions_by_scoped_lease ON scan_sessions(scoped_lease_id);
CREATE INDEX inventory_sessions_by_root ON scan_sessions(storage_root_id,id) WHERE scope='inventory';
CREATE INDEX scan_observations_by_locator ON scan_observations(provider_relative_locator,scan_session_id);
