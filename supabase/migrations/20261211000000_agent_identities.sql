CREATE TABLE vox_connectors.agent_identities (
    tenant_id uuid PRIMARY KEY,
    identity jsonb NOT NULL CHECK (jsonb_typeof(identity) = 'object')
);
ALTER TABLE vox_connectors.agent_identities ENABLE ROW LEVEL SECURITY;
