CREATE SCHEMA vox_connectors;
REVOKE ALL ON SCHEMA vox_connectors FROM PUBLIC;

CREATE TABLE vox_connectors.spotify_links (
    id uuid PRIMARY KEY,
    tenant_id uuid NOT NULL,
    authorization_ciphertext bytea NOT NULL,
    expires_at timestamptz NOT NULL DEFAULT now() + interval '10 minutes'
);
CREATE INDEX spotify_links_tenant_expiry ON vox_connectors.spotify_links (tenant_id, expires_at);

CREATE TABLE vox_connectors.accounts (
    instance_id uuid PRIMARY KEY,
    tenant_id uuid NOT NULL,
    provider text NOT NULL CHECK (provider IN ('spotify', 'playstation')),
    account_id text NOT NULL,
    display_name text,
    credentials bytea NOT NULL,
    FOREIGN KEY (tenant_id, instance_id) REFERENCES vox_storage.bindings (tenant_id, instance_id),
    UNIQUE (tenant_id, provider, account_id)
);
