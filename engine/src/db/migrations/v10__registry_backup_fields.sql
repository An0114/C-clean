-- issue #56: registry backup audit fields.
-- The original table only stored a key path and file path. Deletion history
-- needs to show which value was targeted and whether deletion succeeded.
ALTER TABLE registry_backup ADD COLUMN value_name TEXT NOT NULL DEFAULT '';
ALTER TABLE registry_backup ADD COLUMN value_data TEXT NOT NULL DEFAULT '';
ALTER TABLE registry_backup ADD COLUMN result TEXT NOT NULL DEFAULT 'success';

CREATE INDEX IF NOT EXISTS idx_registry_backup_created_at
    ON registry_backup(created_at DESC);
