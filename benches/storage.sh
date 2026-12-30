#!/usr/bin/env bash
# Only measure disposable stores. Never take a user-supplied database URL.
set -euo pipefail
cd "$(dirname "$0")/.."
container=$(docker run -d --rm -p 127.0.0.1::5432 -e POSTGRES_HOST_AUTH_METHOD=trust postgres:17)
trap 'docker stop -t 2 "$container" >/dev/null' EXIT
BENCH_PG_PORT=$(docker port "$container" 5432/tcp | cut -d: -f2)
export BENCH_PG_PORT
admin="postgres://postgres@127.0.0.1:$BENCH_PG_PORT/postgres"
for i in {1..60}; do
    if pg_isready -q -d "$admin"; then break; fi
    sleep 0.5
done
psql "$admin" -X -v ON_ERROR_STOP=1 -f spec/postgres.sql
psql "$admin" -X -v ON_ERROR_STOP=1 <<'SQL'
SHOW server_version;
CREATE ROLE bench LOGIN;
GRANT SELECT, INSERT, DELETE ON textcas_chunks, textcas_manifests TO bench;
SQL
if [[ ${1:-} == compare ]]; then
    shift
    timeout 60m python3 benches/compare.py "$@"
else
    timeout 20m python3 benches/measure.py storage
fi
deadlocks=$(psql "$admin" -XAt -v ON_ERROR_STOP=1 -c "SELECT deadlocks FROM pg_stat_database WHERE datname=current_database()")
echo "PostgreSQL deadlocks=$deadlocks"
test "$deadlocks" = 0
