# Vox Core storage

Vox Core provisions typed resource tables in Supabase Postgres. Modules use the storage contract from a pinned Vox Connections commit. Core uses SeaORM for transactions and change records and SeaQuery for queries over connector-defined tables.

## Build

Run `cargo check --locked`. Cargo fetches Vox Connections from GitHub. See the [rewrite inventory](docs/storage-rewrite-status.md) for the current scope across Core, Connections, and Bridge.

## Spotify and PlayStation accounts

Apply both Supabase migrations as the database owner. Construct `connections::ConnectionService` with a `StorageHost`, a secret 32-byte credential encryption key, and the configured provider clients. Keep the key in the backend secret store and reuse it across restarts. Pass the tenant ID established by host authentication to every call.

- Spotify uses `begin_spotify_link` to create a ten-minute setup and return the provider URL. Preserve the setup ID in the initiating session and pass it with the callback state and code to `complete_spotify_link`.
- PlayStation uses `link_playstation` with the user's NPSSO token and a Sony client configured with its authorized redirect URI.
- Both link calls return an instance ID. `list_accounts` returns account metadata. `refresh` rotates the stored credentials on demand. `sync` refreshes expiring credentials, commits any rotation, then writes to the instance's scoped resource.

The credential and pending setup tables are private to Core. Hosting the OAuth callback, scheduling syncs, and adding disconnect with data removal are separate steps. Spotify requires deletion of a user's personal data on disconnect before rollout. [Spotify Developer Policy](https://developer.spotify.com/policy)

## Storage boundary

Apply the migration using the database owner, then give a separate backend login membership in the `vox_storage_runtime` role. Use direct or session-mode Postgres connections. Keep both database credentials in Core. Connector code receives only a scoped Rust storage handle.

A manifest declares the resource fields and their version. Provision it through trusted host code before issuing grants. The host derives the tenant and instance scope for every operation. Additive upgrades can add optional nullable fields. Writes commit the record, retry receipt where applicable, and change reference together. The outbox dispatcher and retention policy belong to a later phase.

Integers and exact decimals use strings in the JSON contract. Decimals are limited to the precision supported by Rust Decimal. PostgreSQL timestamps have microsecond precision, so inputs with smaller nonzero fractions are rejected. A delete keeps a tombstone and reserves the provider key.
