-- Packs and raw grabs. A tracked download may hold many items:
-- `content_kind` is what a raw grab or pack is (`audiobook`, `radio`, ...) and `content_ids`
-- the radio episodes or books it was attached to (JSON array, empty = match by name).
ALTER TABLE tracked_downloads ADD COLUMN content_kind TEXT;
ALTER TABLE tracked_downloads ADD COLUMN content_ids TEXT NOT NULL DEFAULT '[]';

-- One row per audio file (radio) or book folder (audiobooks) of a pack import, keyed on the
-- tracked download and the source path, so a second run files nothing twice. `state` is
-- `filed` (attached by Reelix), `held` (waiting for review, `reason` says why) or `extra`
-- (matches nothing wanted; left in the download folder). `how` is `auto` or `manual`.
CREATE TABLE pack_import_files (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    tracked_id  INTEGER NOT NULL,
    download_id TEXT    NOT NULL,
    kind        TEXT    NOT NULL,
    source      TEXT    NOT NULL,
    item_id     INTEGER,
    confidence  TEXT    NOT NULL,
    reason      TEXT    NOT NULL,
    state       TEXT    NOT NULL CHECK (state IN ('filed', 'held', 'extra')),
    destination TEXT,
    how         TEXT    NOT NULL DEFAULT 'auto',
    updated_at  INTEGER NOT NULL,
    UNIQUE (tracked_id, source)
);
CREATE INDEX idx_pack_import_files_download ON pack_import_files(download_id);
