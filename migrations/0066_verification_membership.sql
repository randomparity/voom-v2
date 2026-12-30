-- Verification uses a completed inventory without becoming a grouping source.
-- Pre-upgrade sessions have no row. Only authenticated start binds a lease.
CREATE TABLE verification_membership (
    session_id INTEGER PRIMARY KEY REFERENCES scan_sessions(id) ON DELETE RESTRICT,
    inventory_session_id INTEGER NOT NULL REFERENCES scan_sessions(id) ON DELETE RESTRICT,
    ticket_id INTEGER NOT NULL UNIQUE REFERENCES tickets(id) ON DELETE RESTRICT,
    lease_id INTEGER UNIQUE REFERENCES leases(id) ON DELETE RESTRICT,
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    CHECK (inventory_session_id < session_id)
) STRICT;
CREATE INDEX verification_by_inventory ON verification_membership(inventory_session_id);
