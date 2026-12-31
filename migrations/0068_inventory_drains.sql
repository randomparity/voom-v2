-- Identify the last direct sighting behind a retained timestamp.
-- Readers validate its publication and intervening observations.
ALTER TABLE inventory_entries ADD COLUMN verified_session_id INTEGER REFERENCES scan_sessions(id);
CREATE INDEX inventory_proof ON inventory_entries(verified_session_id);
CREATE INDEX inventory_walks ON scan_sessions(storage_root_id,id) WHERE scope IN ('inventory','full');
CREATE INDEX inventory_completed ON scan_sessions(storage_root_id,id)
 WHERE scope='inventory' AND status='succeeded';
CREATE INDEX inventory_retirements ON file_locations(storage_root_id,provider_relative_locator,retired_by_scan_session_id)
 WHERE retired_by_scan_session_id IS NOT NULL;
UPDATE inventory_entries AS i SET verified_session_id=(
 SELECT o.scan_session_id FROM scan_observations o
 CROSS JOIN scan_sessions s ON s.id=o.scan_session_id
 WHERE o.provider_relative_locator=i.provider_relative_locator
 AND o.scan_session_id<=i.last_session_id AND s.storage_root_id=i.storage_root_id
 AND s.scope IN ('full','verify') ORDER BY o.scan_session_id DESC LIMIT 1)
 WHERE verified_at IS NOT NULL;
