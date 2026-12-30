#!/usr/bin/env bash
# Always use a fresh disposable database. Never point the tamper tests at a live store.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --locked --features postgres -p textcas-cli
container=$(docker run -d --rm -p 127.0.0.1::5432 -e POSTGRES_HOST_AUTH_METHOD=trust postgres:17)
trap 'docker stop -t 2 "$container" >/dev/null' EXIT
port=$(docker port "$container" 5432/tcp | cut -d: -f2)
export TEXTCAS_TEST_ADMIN="postgres://postgres@127.0.0.1:$port/postgres"
export TEXTCAS_TEST_PG="postgres://textcas_app@127.0.0.1:$port/postgres"
for i in {1..60}; do
    if pg_isready -q -d "$TEXTCAS_TEST_ADMIN"; then break; fi
    sleep 0.5
done
psql "$TEXTCAS_TEST_ADMIN" -X -v ON_ERROR_STOP=1 -f spec/postgres.sql
psql "$TEXTCAS_TEST_ADMIN" -X -v ON_ERROR_STOP=1 <<'SQL'
SHOW server_version;
-- Check the actual order, including ON CONFLICT attempts. Reset per statement.
CREATE FUNCTION textcas_test_order() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_LEVEL = 'STATEMENT' THEN
        PERFORM set_config('textcas.last_hash', '', true);
    ELSE
        IF NEW.hash <= current_setting('textcas.last_hash') COLLATE "C" THEN
            RAISE EXCEPTION 'duplicate or out-of-order chunk';
        END IF;
        PERFORM set_config('textcas.last_hash', NEW.hash, true);
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER reset_order BEFORE INSERT ON textcas_chunks
    FOR EACH STATEMENT EXECUTE FUNCTION textcas_test_order();
CREATE TRIGGER check_order BEFORE INSERT ON textcas_chunks
    FOR EACH ROW EXECUTE FUNCTION textcas_test_order();
CREATE ROLE textcas_app LOGIN;
GRANT SELECT, INSERT, DELETE ON textcas_chunks, textcas_manifests TO textcas_app;
SQL
cargo test --workspace --locked --features postgres,zstd -- --include-ignored
python3 scripts/interop.py "${CARGO_TARGET_DIR:-target}/debug/textcas"
