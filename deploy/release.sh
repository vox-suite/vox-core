#!/usr/bin/env bash
set -euo pipefail
umask 077

bundle=$(cd "$(dirname "$0")" && pwd)
root=${VOX_DEPLOY_ROOT:-$HOME/vox}
mkdir -p "$root"
root=$(cd "$root" && pwd)
exec 9>"$root/release.lock"
flock 9

test -s "$bundle/stack.env" && test -f "$bundle/core.env"
previous=$(readlink "$root/current" || true)

compose() {
  local release=$1
  shift
  docker compose --project-name vox --env-file "$release/stack.env" \
    --env-file "$release/images.env" -f "$release/compose.yaml" "$@"
}

gzip -dc "$bundle/images.tar.gz" | docker load
if compose "$bundle" up -d --wait --wait-timeout 150 &&
   python3 "$bundle/smoke.py" \
     --core "http://$(compose "$bundle" port core 8787)" \
     --bridge "http://$(compose "$bundle" port bridge 8080)"; then
  ln -sfn "$bundle" "$root/current"
else
  compose "$bundle" ps --all
  if [[ -n "$previous" && "$previous" != "$bundle" ]]; then
    compose "$previous" up -d --wait --wait-timeout 150
  elif [[ -z "$previous" ]]; then
    compose "$bundle" stop bridge core
  fi
  exit 1
fi
