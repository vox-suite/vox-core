CREATE TABLE vox_connectors.desktop_voice_tickets (
    tenant_id uuid PRIMARY KEY,
    session_id uuid NOT NULL,
    ticket_hash text NOT NULL UNIQUE,
    expires_at timestamptz NOT NULL
);
ALTER TABLE vox_connectors.desktop_voice_tickets ENABLE ROW LEVEL SECURITY;
