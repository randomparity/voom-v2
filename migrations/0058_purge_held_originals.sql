-- Migration 0058 (physical version 20): deleting held files when their holding
-- time is over, and the free space of storage roots (issue #1291, ADR 0185).
--
-- `original_swaps` is built again, because SQLite cannot change a CHECK. No
-- other table refers to it. Every row is kept.
--
-- Rolling back means restoring the pre-upgrade database copy; an older binary
-- rejects physical version 20 with DB_SCHEMA_TOO_NEW.

CREATE TABLE original_swaps_new (
    id                   INTEGER PRIMARY KEY,
    -- 'deleting' and 'deleted' speak of the held file: the original, or the
    -- converted file when `undone_at` is set.
    state                TEXT NOT NULL
        CHECK (state IN ('replacing', 'held', 'refused', 'undoing', 'undone',
                         'deleting', 'deleted')),
    -- 1: the files were left neither here nor there, for `reason`.
    stuck                INTEGER NOT NULL DEFAULT 0 CHECK (stuck IN (0, 1)),
    reason               TEXT,
    -- Goes up with every request, so that the agent tries again.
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
    undone_at            TEXT,
    -- The last request to delete the held file.
    deletion_tried_at    TEXT,
    -- 1: the held file waits to be deleted. Its state changes only when the agent
    -- begins with it, so until then the file can be locked or put back.
    deletion_requested   INTEGER NOT NULL DEFAULT 0
        CHECK (deletion_requested = 0
               OR (deletion_requested = 1 AND state IN ('held', 'undone'))),
    changed_at           TEXT NOT NULL,
    CHECK (state != 'held' OR held_at IS NOT NULL),
    CHECK (state != 'undone' OR undone_at IS NOT NULL),
    CHECK (state NOT IN ('deleting', 'deleted') OR held_at IS NOT NULL OR undone_at IS NOT NULL),
    CHECK (stuck = 0 OR (reason IS NOT NULL AND state IN ('replacing', 'undoing')))
) STRICT;

INSERT INTO original_swaps_new
    (id, state, stuck, reason, epoch, file_asset_id, original_version_id,
     converted_version_id, check_ticket_id, storage_root_id, original_locator,
     held_locator, converted_root_id, converted_locator, title_locator,
     undone_locator, requested_at, held_at, undone_at, changed_at)
SELECT id, state, stuck, reason, epoch, file_asset_id, original_version_id,
       converted_version_id, check_ticket_id, storage_root_id, original_locator,
       held_locator, converted_root_id, converted_locator, title_locator,
       undone_locator, requested_at, held_at,
       CASE state WHEN 'undone' THEN changed_at END, changed_at
FROM original_swaps;

DROP TABLE original_swaps;
ALTER TABLE original_swaps_new RENAME TO original_swaps;

CREATE UNIQUE INDEX original_swaps_one_open_per_asset ON original_swaps (file_asset_id)
    WHERE state IN ('replacing', 'held', 'undoing')
       OR (state = 'deleting' AND undone_at IS NULL);
CREATE INDEX original_swaps_by_asset ON original_swaps (file_asset_id);
CREATE INDEX original_swaps_by_state ON original_swaps (state, storage_root_id);

-- What the agent of the owner node said last about the storage of a root.
CREATE TABLE storage_space (
    storage_root_id INTEGER PRIMARY KEY,
    total_bytes     INTEGER NOT NULL CHECK (total_bytes >= 0),
    free_bytes      INTEGER NOT NULL CHECK (free_bytes >= 0),
    reported_at     TEXT NOT NULL
) STRICT;
