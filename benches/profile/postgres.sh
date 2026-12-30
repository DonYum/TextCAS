#!/usr/bin/env bash
# Collect statement statistics and lock waits from a disposable PG17 instance.
set -euo pipefail
cd "$(dirname "$0")/../.."
out=$PWD/benches/target/profiles
mkdir -p "$out"
container=$(docker run -d --rm -p 127.0.0.1::5432 -e POSTGRES_HOST_AUTH_METHOD=trust postgres:17 \
    -c shared_preload_libraries=pg_stat_statements -c track_io_timing=on -c log_lock_waits=on -c deadlock_timeout=1ms)
trap 'docker stop -t 2 "$container" >/dev/null' EXIT
BENCH_PG_PORT=$(docker port "$container" 5432/tcp | cut -d: -f2)
export BENCH_PG_PORT
admin="postgres://postgres@127.0.0.1:$BENCH_PG_PORT/postgres"
for i in {1..60}; do
    if pg_isready -q -d "$admin"; then break; fi
    sleep 0.5
done
sql() { psql "$admin" -XAt -v ON_ERROR_STOP=1 "$@"; }
sql -f spec/postgres.sql
sql -c 'CREATE EXTENSION pg_stat_statements; CREATE ROLE bench LOGIN; GRANT SELECT, INSERT, DELETE ON textcas_chunks, textcas_manifests TO bench;'
for op in mixed race; do
    sql -c 'SELECT pg_stat_statements_reset()'
    benches/target/release/textcas-bench "$op" pg > "$out/pg-$op.json"
    sql -c "SELECT calls,round(total_exec_time::numeric,2),round(max_exec_time::numeric,2),left(replace(query,chr(10),' '),100) FROM pg_stat_statements WHERE userid='bench'::regrole ORDER BY total_exec_time DESC" > "$out/pg-$op.sqlstats"
    sql -c "SELECT deadlocks FROM pg_stat_database WHERE datname=current_database()"
done
docker logs "$container" > "$out/pg.log" 2>&1
