#!/usr/bin/env bash
set -euo pipefail
umask 077

bundle=$(cd "${1:?Bundle directory required}" && pwd)
project="vox-e2e-$$"
mkdir "$bundle/verification"
fixture="$bundle/verification"
cat > "$bundle/core.env" <<'CONFIG'
SPOTIFY_CLIENT_ID=fixture-client
SPOTIFY_REDIRECT_URI=http://127.0.0.1:8787/v1/connectors/spotify/callback
FOLD_REDIRECT_URI=https://api.example.test/v1/connectors/fold/callback
GOOGLE_CONNECTOR_REDIRECT_URI=https://api.example.test/v1/connectors/google/callback
GOOGLE_CLIENT_ID=google-fixture.apps.googleusercontent.com
GOOGLE_CLIENT_SECRET=google-fixture
VOX_GMAIL_ENABLED=true
VOX_DEVREV_ENABLED=true
STEAM_CONNECTOR_REDIRECT_URI=https://api.example.test/v1/connectors/steam/callback
STEAM_WEB_API_KEY=steam-fixture
CONFIG
cat > "$fixture/stack.env" <<'CONFIG'
VOX_DB_PASSWORD=local-admin
VOX_RUNTIME_PASSWORD=local-runtime
VOX_BRIDGE_PASSWORD=local-voice
VOX_VOICE_SERVICE_TOKEN=local-voice-fixture
VOX_SUPABASE_URL=http://auth-fixture:9000
VOX_SUPABASE_ANON_KEY=fixture-anon
VOX_CONNECTOR_KEY=0000000000000000000000000000000000000000000000000000000000000001
VOX_BRIDGE_HOST=voice.example.test
TWILIO_AUTH_TOKEN=local-twilio-token
ASSEMBLY_AI_API_KEY=unused-local-key
VOX_CORE_PORT=0
VOX_BRIDGE_PORT=0
CONFIG
cat > "$fixture/compose.yaml" <<'CONFIG'
services:
  db:
    ports: ["127.0.0.1::5432"]
  auth-fixture:
    image: python:3.13-slim
    command: [python, /smoke.py, --serve-auth-fixture]
    volumes:
      - ./smoke.py:/smoke.py:ro
CONFIG
compose() {
  docker compose --project-name "$project" --profile local-db --env-file "$fixture/stack.env" \
    --env-file "$bundle/images.env" -f "$bundle/compose.yaml" -f "$fixture/compose.yaml" "$@"
}
trap 'compose down -v >/dev/null' EXIT

pull_test_image() {
  local image=$1 delay
  local postgres_mirror=docker.io/supabase/postgres@sha256:1fe65f6411963e7aee04b9bbf4dbec784879cf179e447ca54b040454bb01e6a7
  if docker image inspect "$image" >/dev/null 2>&1; then
    return
  fi
  for delay in 0 15 30 60; do
    sleep "$delay"
    if docker pull "$image"; then
      return
    fi
    # Supabase publishes the same image digest to both registries.
    if [[ "$image" == public.ecr.aws/supabase/postgres:17.12.0.006 ]] &&
       docker pull "$postgres_mirror" && docker tag "$postgres_mirror" "$image"; then
      return
    fi
  done
  return 1
}

# Pull the shared Postgres image once before Compose starts both services.
images=$(compose config --images)
while IFS= read -r image; do
  pull_test_image "$image"
done < <(printf '%s\n' "$images" | sort -u)
if ! compose up -d --pull never --wait --wait-timeout 150; then
  compose logs --tail=35
  exit 1
fi
TWILIO_AUTH_TOKEN=local-twilio-token VOX_VOICE_SERVICE_TOKEN=local-voice-fixture python3 "$bundle/smoke.py" --test-fixtures \
  --core "http://$(compose port core 8787)" --bridge "http://$(compose port bridge 8080)"
# Running the migrator twice also verifies its deployment retry behavior.
compose run --rm migrate
db=$(compose port db 5432)
VOX_TEST_ADMIN_URL="postgres://postgres:local-admin@$db/postgres" \
VOX_TEST_RUNTIME_URL="postgres://vox_runtime:local-runtime@$db/postgres" \
cargo test --locked --manifest-path "$(dirname "$0")/../Cargo.toml" --lib --bin connector-api --test storage_e2e -- --include-ignored
