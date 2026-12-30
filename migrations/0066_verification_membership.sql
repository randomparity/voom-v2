-- Verification uses a completed inventory without becoming a grouping source.
-- Pre-upgrade sessions have no row. Only authenticated start binds a lease.
-- The first attempt establishes a single assignment, even if no batch arrives.
CREATE TABLE verification_groups (
    inventory_session_id INTEGER NOT NULL,
    primary_locator TEXT NOT NULL,
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    PRIMARY KEY (inventory_session_id, primary_locator),
    FOREIGN KEY (inventory_session_id, primary_locator)
        REFERENCES inventory_groups(session_id, primary_locator) ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;

CREATE TABLE verification_membership (
    session_id INTEGER PRIMARY KEY REFERENCES scan_sessions(id) ON DELETE RESTRICT,
    inventory_session_id INTEGER NOT NULL,
    primary_locator TEXT NOT NULL,
    ticket_id INTEGER NOT NULL UNIQUE REFERENCES tickets(id) ON DELETE RESTRICT,
    lease_id INTEGER UNIQUE REFERENCES leases(id) ON DELETE RESTRICT,
    FOREIGN KEY (inventory_session_id, primary_locator)
        REFERENCES verification_groups(inventory_session_id, primary_locator) ON DELETE RESTRICT,
    CHECK (inventory_session_id < session_id)
) STRICT;
CREATE INDEX verification_by_inventory ON verification_membership(inventory_session_id, primary_locator);
