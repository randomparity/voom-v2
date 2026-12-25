-- Migration 0057 (physical version 19): replacing originals with their converted
-- files, and putting them back (issue #1290, ADR 0184).
--
-- Ids of other tables are plain numbers, not foreign keys: a record must
-- outlive the rows it names.
--
-- Additive only. Rolling back means restoring the pre-upgrade database copy; an
-- older binary rejects physical version 19 with DB_SCHEMA_TOO_NEW.

-- How many days a replaced original is held. NULL: originals of this root are
-- not replaced.
ALTER TABLE library_roots ADD COLUMN hold_originals_days INTEGER
    CHECK (hold_originals_days IS NULL OR hold_originals_days BETWEEN 1 AND 36500);

CREATE TABLE original_swaps (
    id                   INTEGER PRIMARY KEY,
    state                TEXT NOT NULL
        CHECK (state IN ('replacing', 'held', 'refused', 'undoing', 'undone')),
    -- 1: the files were left neither here nor there, for `reason`.
    stuck                INTEGER NOT NULL DEFAULT 0 CHECK (stuck IN (0, 1)),
    reason               TEXT,
    -- Goes up with every request of the user, so that the agent tries again.
    epoch                INTEGER NOT NULL DEFAULT 0 CHECK (epoch >= 0),
    file_asset_id        INTEGER NOT NULL,
    original_version_id  INTEGER NOT NULL,
    converted_version_id INTEGER NOT NULL,
    -- The check of the converted file against its original.
    check_ticket_id      INTEGER NOT NULL,
    -- The storage root of every address below but `converted_locator`.
    storage_root_id      INTEGER NOT NULL,
    original_locator     TEXT NOT NULL,
    held_locator         TEXT NOT NULL,
    converted_root_id    INTEGER NOT NULL,
    converted_locator    TEXT NOT NULL,
    title_locator        TEXT NOT NULL,
    undone_locator       TEXT NOT NULL,
    requested_at         TEXT NOT NULL,
    held_at              TEXT,
    changed_at           TEXT NOT NULL,
    CHECK (state != 'held' OR held_at IS NOT NULL),
    CHECK (stuck = 0 OR (reason IS NOT NULL AND state IN ('replacing', 'undoing')))
) STRICT;

CREATE UNIQUE INDEX original_swaps_one_open_per_asset ON original_swaps (file_asset_id)
    WHERE state IN ('replacing', 'held', 'undoing');
CREATE INDEX original_swaps_by_asset ON original_swaps (file_asset_id);
CREATE INDEX original_swaps_moving ON original_swaps (storage_root_id)
    WHERE state IN ('replacing', 'undoing');
