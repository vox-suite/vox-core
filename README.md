# Vox Core storage

Vox Core provisions typed resource tables in Supabase Postgres. Modules use the storage contract from a pinned Vox Connections commit. Core uses SeaORM for transactions and change records and SeaQuery for queries over connector-defined tables.

## Build

Run `cargo check --locked`. Cargo fetches Vox Connections from GitHub. See the [rewrite inventory](docs/storage-rewrite-status.md) for the current scope across Core, Connections, and Bridge.

## Spotify and PlayStation accounts

Apply the Supabase migrations as the database owner. Run `cargo run --locked --bin connector-api` with the configuration below.

| Environment | Value |
| --- | --- |
| `VOX_STORAGE_ADMIN_URL`, `VOX_STORAGE_RUNTIME_URL` | Owner and restricted runtime Postgres connections |
| `VOX_CONNECTOR_KEY` | A stable random 32-byte key encoded as 64 hex characters |
| `VOX_SUPABASE_URL`, `VOX_SUPABASE_ANON_KEY` | The Supabase Auth project used by Desktop |
| `SPOTIFY_CLIENT_ID`, `SPOTIFY_REDIRECT_URI` | Spotify application's client ID and registered URL ending in `/v1/connector-accounts/spotify/callback` |
| `PSN_CLIENT_ID`, `PSN_CLIENT_SECRET`, `PSN_REDIRECT_URI` | Authorized Sony client credentials and redirect URI |
| `VOX_CONNECTOR_BIND` | Listen address, defaults to `127.0.0.1:8787` |

Set Desktop's `VOX_CONNECTOR_API_URL` to this server, or route `/v1/connector-accounts` and its subpaths to it at Desktop's existing Core origin. Spotify redirects to the connector server. Desktop polls the authenticated setup and account status. Core verifies the Supabase session, resolves the tenant, and isolates each account's sync. Manual sync results and timestamps persist in Postgres.

The credential and pending setup tables remain private to Core. Automatic scheduling and disconnect with data removal are separate steps. Spotify requires deletion of a user's personal data on disconnect before rollout. [Spotify Developer Policy](https://developer.spotify.com/policy)

## Storage boundary

Apply the migration using the database owner, then give a separate backend login membership in the `vox_storage_runtime` role. Use direct or session-mode Postgres connections. Keep both database credentials in Core. Connector code receives only a scoped Rust storage handle.

A manifest declares the resource fields and their version. Provision it through trusted host code before issuing grants. The host derives the tenant and instance scope for every operation. Additive upgrades can add optional nullable fields. Writes commit the record, retry receipt where applicable, and change reference together. The outbox dispatcher and retention policy belong to a later phase.

Integers and exact decimals use strings in the JSON contract. Decimals are limited to the precision supported by Rust Decimal. PostgreSQL timestamps have microsecond precision, so inputs with smaller nonzero fractions are rejected. A delete keeps a tombstone and reserves the provider key.
