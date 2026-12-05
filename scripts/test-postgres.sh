#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
supabase db start --agent no
supabase migration up --agent no

container=supabase_db_vox-storage-rewrite
docker port "$container" 5432/tcp | grep -q ':55442$'
docker exec -i "$container" psql -X -U postgres -d postgres -v ON_ERROR_STOP=1 <<'SQL'
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'vox_storage_test') THEN
        CREATE ROLE vox_storage_test LOGIN PASSWORD 'local-vox-storage';
    END IF;
END $$;
GRANT vox_storage_runtime TO vox_storage_test;
SQL

export VOX_STORAGE_ADMIN_URL=postgresql://postgres:postgres@127.0.0.1:55442/postgres
export VOX_STORAGE_RUNTIME_URL=postgresql://vox_storage_test:local-vox-storage@127.0.0.1:55442/postgres
cargo test --locked --test module_storage -- --ignored
