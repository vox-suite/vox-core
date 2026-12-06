ALTER TABLE vox_connectors.accounts
    DROP CONSTRAINT accounts_provider_check,
    ADD CONSTRAINT accounts_provider_check
        CHECK (provider IN ('spotify', 'playstation', 'google_calendar', 'gmail', 'devrev'));

ALTER TABLE vox_connectors.spotify_links
    ADD COLUMN provider text NOT NULL DEFAULT 'spotify'
        CHECK (provider IN ('spotify', 'google_calendar', 'gmail'));
