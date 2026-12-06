ALTER TABLE vox_storage.changes ADD COLUMN recorded_at timestamptz;
ALTER TABLE vox_storage.changes ALTER COLUMN recorded_at SET DEFAULT clock_timestamp();

CREATE INDEX changes_latest_by_instance
    ON vox_storage.changes (tenant_id, instance_id, recorded_at DESC, id DESC)
    WHERE recorded_at IS NOT NULL;
