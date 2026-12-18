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
  local files=(-f "$release/compose.yaml")
  if [[ -f "$root/webtransport.enabled" && -f "$release/compose.webtransport.yaml" ]]; then
    export VOX_ACTIVITY_TLS_DIR="$root/activity-tls"
    files+=(-f "$release/compose.webtransport.yaml")
  fi
  docker compose --project-name vox --env-file "$release/stack.env" \
    --env-file "$release/images.env" "${files[@]}" "$@"
}

gzip -dc "$bundle/images.tar.gz" | docker load
policy_upgrade=false
for migration in 20261207000500_timeline_module.sql 20261211000200_replay_calendar_cancellations.sql; do
  if [[ -n "$previous" && -f "$bundle/migrations/$migration" && ! -f "$previous/migrations/$migration" ]]; then
    policy_upgrade=true
    compose "$previous" stop core
    break
  fi
done
if compose "$bundle" up -d --wait --wait-timeout 150 &&
   python3 "$bundle/smoke.py" \
     --core "http://$(compose "$bundle" port core 8787)" \
     --bridge "http://$(compose "$bundle" port bridge 8080)"; then
  ln -sfn "$bundle" "$root/current"
else
  compose "$bundle" ps --all
  compose "$bundle" logs --no-color --no-log-prefix --tail=20 core |
    grep -E '^(Error: (Backend|Denied|SchemaConflict)$|Storage connection unavailable during startup|Connector API listening on )' || true
  if [[ "$policy_upgrade" == true ]]; then
    compose "$bundle" stop core
    echo "Core remains stopped. Restore a release compatible with the module permissions and delivery schema." >&2
  elif [[ -n "$previous" && "$previous" != "$bundle" ]]; then
    compose "$previous" up -d --wait --wait-timeout 150
  elif [[ -z "$previous" ]]; then
    compose "$bundle" stop bridge core
  fi
  exit 1
fi
