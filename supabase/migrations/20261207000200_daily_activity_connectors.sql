ALTER TABLE vox_connectors.accounts
    DROP CONSTRAINT accounts_provider_check,
    ADD CONSTRAINT accounts_provider_check
        CHECK (provider IN ('spotify', 'playstation', 'google_calendar', 'gmail', 'devrev',
                            'github', 'steam', 'youtube', 'strava')),
    ADD COLUMN github_repositories text[] NOT NULL DEFAULT '{}',
    ADD COLUMN github_synced_through timestamptz,
    ADD COLUMN github_branch_heads jsonb NOT NULL DEFAULT '{}'::jsonb;

ALTER TABLE vox_connectors.spotify_links
    DROP CONSTRAINT spotify_links_provider_check,
    ADD CONSTRAINT spotify_links_provider_check
        CHECK (provider IN ('spotify', 'google_calendar', 'gmail', 'steam'));
