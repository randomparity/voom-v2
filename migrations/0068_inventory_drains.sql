CREATE TABLE verification_limits (
 storage_root_id INTEGER PRIMARY KEY REFERENCES library_roots(id),
 budget_bytes INTEGER NOT NULL CHECK(budget_bytes>0),
 window_seconds INTEGER NOT NULL CHECK(window_seconds BETWEEN 1 AND 4294967295),
 window_start TEXT NOT NULL, used_bytes INTEGER NOT NULL CHECK(used_bytes BETWEEN 0 AND budget_bytes),
 paused INTEGER NOT NULL CHECK(paused IN(0,1)),
 foreground INTEGER NOT NULL CHECK(foreground BETWEEN 0 AND 3)
) STRICT;
CREATE TABLE inventory_drains (
 inventory_id INTEGER PRIMARY KEY REFERENCES scan_sessions(id),
 storage_root_id INTEGER NOT NULL REFERENCES verification_limits(storage_root_id),
 original_budget INTEGER NOT NULL CHECK(original_budget>0),
 root_epoch INTEGER NOT NULL CHECK(root_epoch >= 0), total INTEGER NOT NULL, visited INTEGER NOT NULL,
 superseded INTEGER NOT NULL, verified INTEGER NOT NULL, cursor TEXT,
 walk_id INTEGER REFERENCES scan_sessions(id),
 CHECK(total BETWEEN 0 AND 100000 AND visited BETWEEN 0 AND total),
 CHECK(superseded>=0 AND verified>=0 AND superseded+verified<=visited),
 CHECK((visited=0)=(cursor IS NULL))
) STRICT;
CREATE INDEX drains_root ON inventory_drains(storage_root_id,inventory_id);
CREATE INDEX drains_walk ON inventory_drains(walk_id);
ALTER TABLE scan_requests ADD COLUMN background INTEGER NOT NULL DEFAULT 0
 CHECK(background IN(0,1) AND (background=0 OR scope='verify'));
ALTER TABLE scan_requests ADD COLUMN included INTEGER NOT NULL DEFAULT 0
 CHECK(included IN(0,1) AND (included=0 OR scope='verify'));
CREATE UNIQUE INDEX drain_request ON scan_requests(revision_id,entry_id) WHERE included=1;
-- A deferred price only accelerates selection. NULL needs pricing, zero
-- exceeds the largest SQLite cap. Recheck the group at admission.
ALTER TABLE scan_requests ADD COLUMN deferred_bytes INTEGER CHECK(deferred_bytes>=0);
CREATE INDEX priced_queue ON scan_requests(storage_root_id,background,id,deferred_bytes)
 WHERE status IN('waiting','retry');
