#!/usr/bin/env bash
set -euo pipefail
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
cd "$root"

port=${PG_PORT:-5547}
container=${PG_CONTAINER:-nanocode-log-query-pg}
db=${PG_DB:-nanocode_log_query}
url="postgres://postgres:postgres@127.0.0.1:${port}/${db}?sslmode=disable"

cleanup() {
  if [ "${KEEP_PG:-0}" != "1" ]; then
    docker rm -fv "$container" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

docker rm -fv "$container" >/dev/null 2>&1 || true
docker run -d --name "$container" \
  --shm-size=4g \
  -e POSTGRES_PASSWORD=postgres \
  -e POSTGRES_DB="$db" \
  -p "127.0.0.1:${port}:5432" \
  postgres:18 \
  -c shared_buffers=4GB \
  -c effective_cache_size=16GB \
  -c max_connections=200 \
  -c work_mem=64MB \
  -c random_page_cost=1.1 \
  -c maintenance_work_mem=1GB \
  -c max_wal_size=12GB \
  -c checkpoint_timeout=15min \
  -c bgwriter_lru_maxpages=1000 \
  -c bgwriter_delay=20ms \
  -c checkpoint_completion_target=0.9 \
  -c wal_compression=lz4 \
  -c log_lock_waits=on \
  -c deadlock_timeout=100ms >/dev/null

for _ in $(seq 1 60); do
  if docker exec "$container" pg_isready -U postgres -d "$db" >/dev/null 2>&1; then
    break
  fi
  sleep 0.25
done

SHIPPY_REMOTE_BUILD=0 cargo build --release -p nanocode-log-query-pg
target=$(cargo metadata --format-version 1 --no-deps --offline 2>/dev/null | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
"$target/release/log-query-pg" "$url" "$@"
