# Vox Core storage

Vox Core provisions typed resource tables in Supabase Postgres. Modules use the storage contract in the adjacent `vox-connections` checkout. Core uses SeaORM for transactions and change records and SeaQuery for queries over connector-defined tables.

## Run the storage tests

Keep the replacement `vox-core` and `vox-connections` checkouts as siblings. With Rust, Docker, and the Supabase CLI installed, run `cargo test --locked` in Vox Connections and `./scripts/test-postgres.sh` in Vox Core. The latter starts the separate local `vox-storage-rewrite` database on port 55442, applies migrations, and tests with a restricted Postgres login.

## Storage boundary

Apply the migration using the database owner, then give a separate backend login membership in the `vox_storage_runtime` role. Use direct or session-mode Postgres connections. Keep both database credentials in Core. Connector code receives only a scoped Rust storage handle.

A manifest declares the resource fields and their version. Provision it through trusted host code before issuing grants. The host derives the tenant and instance scope for every operation. Additive upgrades can add optional nullable fields. Writes commit the record, retry receipt where applicable, and change reference together. The outbox dispatcher and retention policy belong to a later phase.

Integers and exact decimals use strings in the JSON contract. Decimals are limited to the precision supported by Rust Decimal. PostgreSQL timestamps have microsecond precision, so inputs with smaller nonzero fractions are rejected. A delete keeps a tombstone and reserves the provider key.
