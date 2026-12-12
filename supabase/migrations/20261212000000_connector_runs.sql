ALTER TABLE vox_connectors.accounts
    DROP CONSTRAINT accounts_sync_state_check,
    ADD CONSTRAINT accounts_sync_state_check
        CHECK (sync_state IN ('never', 'running', 'paused', 'succeeded', 'failed'));

CREATE TABLE vox_connectors.sync_runs (
    id uuid PRIMARY KEY,
    tenant_id uuid NOT NULL,
    instance_id uuid NOT NULL REFERENCES vox_connectors.accounts(instance_id) ON DELETE CASCADE,
    origin text NOT NULL CHECK (origin IN ('manual', 'scheduled', 'import')),
    started_at timestamptz NOT NULL,
    deadline timestamptz NOT NULL,
    finished_at timestamptz,
    error_code text,
    counts jsonb,
    steps jsonb NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(steps) = 'array' AND jsonb_array_length(steps) <= 24)
);

CREATE INDEX sync_runs_account_history ON vox_connectors.sync_runs (instance_id, started_at DESC, id);
ALTER TABLE vox_connectors.sync_runs ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON vox_connectors.sync_runs FROM PUBLIC, anon, authenticated;
