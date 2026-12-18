#!/usr/bin/env bash
set -euo pipefail

core=$(cd "$(dirname "$0")/.." && pwd)
bridge=$(cd "${1:?Bridge checkout required}" && pwd)
shared=$(cd "${2:?Shared checkout required}" && pwd)
bundle=${3:?Bundle directory required}
platform=${VOX_RELEASE_PLATFORM:-linux/arm64}
case "$platform" in
  linux/amd64|linux/arm64) ;;
  *) printf 'Unsupported release platform: %s\n' "$platform" >&2; exit 1 ;;
esac
arch=${platform#linux/}
mkdir -p "$bundle/migrations"

core_rev=$(git -C "$core" rev-parse HEAD)
bridge_rev=$(git -C "$bridge" rev-parse HEAD)
bridge_shared_rev=$(sed -nE 's/^vox-db = .*rev = "([0-9a-f]+)".*/\1/p' "$bridge/Cargo.toml")
test "${#bridge_shared_rev}" -eq 40

# Keep credentials and local build output out of Docker contexts.
for repo in core bridge; do
  if [[ $repo == core ]]; then bin=connector-api; rev=$core_rev; else bin=vox-bridge-2; rev=$bridge_rev; fi
  context=$(mktemp -d)
  trap 'rm -rf "$context"' EXIT
  cp -R "${!repo}/src" "${!repo}/Cargo.toml" "${!repo}/Cargo.lock" "$context"
  mkdir "$context/git-deps"
  if [[ $repo == bridge ]]; then
    test "$(git -C "$shared" rev-parse HEAD)" = "$bridge_shared_rev"
    git -C "$shared" bundle create "$context/git-deps/vox-shared.bundle" HEAD
  fi
  docker build --platform "$platform" -f "$core/deploy/Dockerfile" --build-arg "BIN=$bin" -t "vox-$repo:$rev-$arch" "$context"
  rm -rf "$context"
  trap - EXIT
done

cp "$core"/supabase/migrations/*.sql "$bundle/migrations/"
git -C "$shared" show "$bridge_shared_rev:crates/vox-db/migrations/2026-11-05-113708-0000_create_voice_sessions/up.sql" \
  > "$bundle/migrations/20261105000000_voice_sessions.sql"
cp "$core/deploy/"{compose.yaml,compose.webtransport.yaml,gcloud-env.py,migrate.sh,smoke.py,release.sh,supabase-ca.crt} "$bundle/"
printf 'VOX_CORE_IMAGE=vox-core:%s-%s\nVOX_BRIDGE_IMAGE=vox-bridge:%s-%s\n' "$core_rev" "$arch" "$bridge_rev" "$arch" > "$bundle/images.env"
docker save "vox-core:$core_rev-$arch" "vox-bridge:$bridge_rev-$arch" | gzip > "$bundle/images.tar.gz"
