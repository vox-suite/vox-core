ALTER TABLE vox_connectors.spotify_links
    ADD COLUMN state_hash bytea,
    ADD COLUMN status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'exchanging', 'authorized', 'failed', 'cancelled')),
    ALTER COLUMN authorization_ciphertext DROP NOT NULL;

CREATE UNIQUE INDEX spotify_links_state_hash ON vox_connectors.spotify_links (state_hash);

ALTER TABLE vox_connectors.accounts
    ADD COLUMN sync_run_id uuid,
    ADD COLUMN sync_deadline timestamptz,
    ADD COLUMN sync_state text NOT NULL DEFAULT 'never'
        CHECK (sync_state IN ('never', 'running', 'succeeded', 'failed')),
    ADD COLUMN sync_error text,
    ADD COLUMN last_attempt_at timestamptz,
    ADD COLUMN last_synced_at timestamptz,
    ADD COLUMN sync_counts jsonb;
