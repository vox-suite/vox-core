#!/usr/bin/env bash
set -euo pipefail
cd /bundle

# One connection holds the migration lock across all files and role grants.
{
  cat <<'SQL'
SELECT pg_advisory_lock(306593127);
CREATE SCHEMA IF NOT EXISTS vox_deploy;
REVOKE ALL ON SCHEMA vox_deploy FROM PUBLIC;
CREATE TABLE IF NOT EXISTS vox_deploy.migrations (name text PRIMARY KEY, sha256 text NOT NULL);
SQL
  for file in migrations/*.sql; do
    name=${file##*/}
    [[ $name =~ ^[a-zA-Z0-9_]+\.sql$ ]] || exit 1
    checksum=$(sha256sum "$file")
    checksum=${checksum%% *}
    cat <<SQL
SELECT NOT EXISTS (SELECT FROM vox_deploy.migrations WHERE name = '$name') AS pending,
       NOT EXISTS (SELECT FROM vox_deploy.migrations WHERE name = '$name' AND sha256 <> '$checksum') AS intact
\gset
\if :intact
\else
  DO \$\$ BEGIN RAISE EXCEPTION 'Previously applied migration changed: $name'; END \$\$;
\endif
\if :pending
  BEGIN;
  \i $file
  INSERT INTO vox_deploy.migrations VALUES ('$name', '$checksum');
  COMMIT;
\endif
SQL
  done
  cat <<'SQL'
BEGIN;
\getenv runtime_password VOX_RUNTIME_PASSWORD
\getenv bridge_password VOX_BRIDGE_PASSWORD
SELECT 'CREATE ROLE vox_runtime LOGIN' WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'vox_runtime') \gexec
SELECT 'CREATE ROLE vox_voice LOGIN' WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'vox_voice') \gexec
ALTER ROLE vox_runtime PASSWORD :'runtime_password';
ALTER ROLE vox_voice PASSWORD :'bridge_password';
GRANT vox_storage_runtime TO vox_runtime;
ALTER TABLE public.voice_sessions ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON public.voice_sessions FROM PUBLIC, anon, authenticated;
GRANT USAGE ON SCHEMA public TO vox_voice;
GRANT SELECT, INSERT, UPDATE ON public.voice_sessions TO vox_voice;
SELECT 'CREATE POLICY vox_voice_service ON public.voice_sessions TO vox_voice USING (true) WITH CHECK (true)'
WHERE NOT EXISTS (
    SELECT FROM pg_policies WHERE schemaname = 'public' AND tablename = 'voice_sessions'
        AND policyname = 'vox_voice_service'
) \gexec
COMMIT;
SQL
} | psql -X -v ON_ERROR_STOP=1 ${VOX_DATABASE_URL:+--dbname="${VOX_DATABASE_URL}"}
