-- Admission intent is independent of the active scan slot. A running
-- inventory can be the expected revision but cannot authorize a read.
CREATE TABLE scan_requests (
    id INTEGER PRIMARY KEY,
    storage_root_id INTEGER NOT NULL REFERENCES library_roots(id) ON DELETE RESTRICT,
    scope TEXT NOT NULL CHECK (scope IN ('verify', 'inventory', 'full')),
    entry_id INTEGER REFERENCES inventory_entries(id) ON DELETE RESTRICT,
    revision_id INTEGER REFERENCES scan_sessions(id) ON DELETE RESTRICT,
    walk_id INTEGER REFERENCES scan_sessions(id) ON DELETE RESTRICT,
    idle_timeout_seconds INTEGER NOT NULL CHECK (idle_timeout_seconds > 0),
    status TEXT NOT NULL CHECK (status IN
        ('waiting', 'admitted', 'retry', 'blocked', 'superseded', 'succeeded', 'failed', 'cancelled')),
    reason TEXT,
    CHECK ((scope = 'verify' AND entry_id IS NOT NULL AND coalesce(revision_id, walk_id) IS NOT NULL)
        OR (scope <> 'verify' AND entry_id IS NULL AND revision_id IS NULL AND walk_id IS NULL))
) STRICT;
CREATE UNIQUE INDEX outstanding_verification
    ON scan_requests(storage_root_id, entry_id, coalesce(revision_id, walk_id))
    WHERE scope = 'verify' AND status IN ('waiting', 'retry', 'admitted');
CREATE UNIQUE INDEX outstanding_walk ON scan_requests(storage_root_id)
    WHERE scope <> 'verify' AND status IN ('waiting', 'admitted');
CREATE INDEX scan_request_queue ON scan_requests(storage_root_id, id)
    WHERE status IN ('waiting', 'retry');
CREATE INDEX requests_by_entry ON scan_requests(entry_id);
CREATE INDEX requests_by_revision ON scan_requests(revision_id);
CREATE INDEX requests_by_walk ON scan_requests(walk_id);
CREATE INDEX requests_by_root ON scan_requests(storage_root_id);

-- Preserve the session, ticket, lease and group history of a previous
-- attempt. Do not invent requests for earlier releases' sessions.
CREATE TABLE scan_request_attempts (
    request_id INTEGER NOT NULL REFERENCES scan_requests(id) ON DELETE RESTRICT,
    attempt INTEGER NOT NULL CHECK (attempt IN (1, 2)),
    session_id INTEGER NOT NULL UNIQUE REFERENCES scan_sessions(id) ON DELETE RESTRICT,
    ticket_id INTEGER NOT NULL UNIQUE REFERENCES tickets(id) ON DELETE RESTRICT,
    -- An owner rejection can have the same text and ticket state as lost routing.
    failed_by_routing INTEGER NOT NULL DEFAULT 0 CHECK (failed_by_routing IN (0,1)),
    PRIMARY KEY (request_id, attempt)
) STRICT, WITHOUT ROWID;

-- Keep an independent link on admitted sessions. A missing attempt must
-- not make an admitted session look like a legacy or direct scan.
ALTER TABLE scan_sessions ADD COLUMN request_id INTEGER
    REFERENCES scan_requests(id) ON DELETE RESTRICT;
CREATE INDEX scan_sessions_by_request ON scan_sessions(request_id)
    WHERE request_id IS NOT NULL;
