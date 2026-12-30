-- Install once as the schema owner in a UTF8 database (safe to re-run to upgrade v0.1 schemas).
-- The application needs USAGE on the schema and SELECT, INSERT, DELETE on both tables.
-- Do not grant UPDATE (chunk bodies and published manifests remain immutable).
-- PostgreSQL text already excludes NUL. C collation preserves exact identities.
BEGIN;
DO $$
BEGIN
    IF current_setting('server_encoding') <> 'UTF8' THEN
        RAISE EXCEPTION 'TextCAS requires a UTF8 database';
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS textcas_chunks (
    scope_id text COLLATE "C" NOT NULL CHECK (octet_length(scope_id) BETWEEN 1 AND 256),
    hash text COLLATE "C" NOT NULL CHECK (hash ~ '^[0-9a-f]{64}$'),
    size bigint NOT NULL CHECK (size >= 0),
    body bytea NOT NULL CHECK (octet_length(body) = size),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_id, hash)
);

-- Idempotent upgrade for v0.1 installations that predate created_at.
ALTER TABLE textcas_chunks
    ADD COLUMN IF NOT EXISTS created_at timestamptz NOT NULL DEFAULT now();

-- All writers take this transaction lock BEFORE reading latest in a separate
-- READ COMMITTED statement. Then check expected_version and insert chunks
-- in ascending hash order before inserting the manifest and committing.
-- SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2)); -- scope_id, doc_id
CREATE TABLE IF NOT EXISTS textcas_manifests (
    scope_id text COLLATE "C" NOT NULL CHECK (octet_length(scope_id) BETWEEN 1 AND 256),
    doc_id text COLLATE "C" NOT NULL CHECK (octet_length(doc_id) BETWEEN 1 AND 256),
    version bigint NOT NULL CHECK (version > 0),
    parent_version bigint,
    restored_from bigint,
    manifest jsonb NOT NULL,
    PRIMARY KEY (scope_id, doc_id, version),
    CHECK ((version = 1 AND parent_version IS NULL) OR
           (version > 1 AND parent_version IS NOT NULL AND parent_version = version - 1)),
    CHECK (restored_from IS NULL OR restored_from BETWEEN 1 AND version - 1),
    CHECK (manifest @> jsonb_build_object('schema', 1, 'hash_alg', 'sha256',
            'scope_id', scope_id, 'doc_id', doc_id, 'version', version)),
    CHECK (COALESCE(manifest->'parent_version', 'null'::jsonb)
           = COALESCE(to_jsonb(parent_version), 'null'::jsonb)),
    CHECK (COALESCE(manifest->'restored_from', 'null'::jsonb)
           = COALESCE(to_jsonb(restored_from), 'null'::jsonb)),
    CHECK (((manifest->>'content_hash') COLLATE "C" ~ '^[0-9a-f]{64}$') IS TRUE)
);

-- Idempotent upgrade for v0.1 installations: drop legacy self-referencing foreign keys on
-- parent_version / restored_from so older versions can be pruned without mutating surviving manifests.
DO $$
DECLARE
    fk RECORD;
BEGIN
    FOR fk IN
        SELECT conname
        FROM pg_constraint
        WHERE conrelid = 'textcas_manifests'::regclass
          AND contype = 'f'
          AND confrelid = 'textcas_manifests'::regclass
    LOOP
        EXECUTE format('ALTER TABLE textcas_manifests DROP CONSTRAINT IF EXISTS %I', fk.conname);
    END LOOP;
END $$;
COMMIT;
