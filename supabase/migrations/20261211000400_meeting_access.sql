CREATE TABLE vox_connectors.meeting_access (
    tenant_id uuid PRIMARY KEY REFERENCES auth.users(id) ON DELETE CASCADE,
    summary boolean NOT NULL DEFAULT false,
    transcript boolean NOT NULL DEFAULT false
);
ALTER TABLE vox_connectors.meeting_access ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON vox_connectors.meeting_access FROM PUBLIC, anon, authenticated;
