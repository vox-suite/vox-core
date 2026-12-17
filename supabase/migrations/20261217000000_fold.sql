-- Only connector infrastructure lives here. Finance records use StorageHost.
CREATE TABLE vox_connectors.fold_links (
    tenant_id uuid PRIMARY KEY REFERENCES auth.users(id) ON DELETE CASCADE,
    state_hash text UNIQUE,
    pending bytea,
    expires_at timestamptz,
    credentials bytea,
    next_sync timestamptz NOT NULL DEFAULT now(),
    lease uuid,
    last_success timestamptz,
    failed boolean NOT NULL DEFAULT false,
    CHECK ((pending IS NULL) = (state_hash IS NULL))
);
ALTER TABLE vox_connectors.fold_links ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON vox_connectors.fold_links FROM PUBLIC, anon, authenticated;
