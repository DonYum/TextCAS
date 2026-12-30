"""Exercise both directions with PostgreSQL, psql, Python 3 and the Rust CLI."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import uuid

DB = os.environ["TEXTCAS_TEST_PG"]
CLI = sys.argv[1] if len(sys.argv) > 1 else "textcas"
RUN = uuid.uuid4().hex
PY_SCOPE = "python-" + RUN
RUST_SCOPE = "rust-" + RUN
VECTORS = Path(__file__).resolve().parents[1] / "spec/vectors/v1-interop.json"


def sql(statement, **params):
    command = ["psql", DB, "-XqAt", "-v", "ON_ERROR_STOP=1"]
    for name, value in params.items():
        command.extend(["-v", f"{name}={value}"])
    return subprocess.run(command, input=statement.encode(), stdout=subprocess.PIPE,
                          check=True).stdout.decode().strip()


def cli(*args, data=b"", conflict=False, scope=RUST_SCOPE):
    output = subprocess.run([CLI, "--backend", "postgres", "--store", DB,
                             "--scope", scope, *args], input=data, capture_output=True)
    if conflict:
        if output.returncode != 3 or b"version conflict" not in output.stderr:
            raise RuntimeError("expected version conflict")
    elif output.returncode:
        raise RuntimeError(output.stderr.decode())
    return output.stdout


def digest(data):
    return hashlib.sha256(data).hexdigest()


def check(ok, name):
    if not ok:
        raise ValueError(f"mismatch in {name}")


def python_write(case, doc):
    # Each case uses a new document and scope. The manifest comes from the
    # independent fixture, never from Rust's save response.
    m = dict(case["manifest"], scope_id=PY_SCOPE, doc_id=doc)
    params = dict(scope=PY_SCOPE, doc=doc, manifest=json.dumps(m, ensure_ascii=False))
    statements = ["BEGIN ISOLATION LEVEL READ COMMITTED;",
                  "SELECT pg_advisory_xact_lock(hashtext(:'scope'), hashtext(:'doc'));"]
    for i, (key, body) in enumerate(sorted(case["chunks"].items())):
        raw = body.encode()
        check(digest(raw) == key, doc)
        params[f"hash{i}"] = key
        params[f"body{i}"] = raw.hex()
        statements.append(f"""
            INSERT INTO textcas_chunks(scope_id,hash,size,body)
            VALUES (:'scope', :'hash{i}', {len(raw)}, decode(:'body{i}', 'hex'))
            ON CONFLICT DO NOTHING;
            SELECT 1 / (count(*)::int) FROM textcas_chunks
            WHERE scope_id=:'scope' AND hash=:'hash{i}' AND size={len(raw)}
              AND body=decode(:'body{i}', 'hex');""")
    statements.append("""
        INSERT INTO textcas_manifests(scope_id,doc_id,version,manifest)
        VALUES (:'scope', :'doc', 1, :'manifest'::jsonb);
        COMMIT;""")
    sql("\n".join(statements), **params)


def python_read(case, doc):
    m = json.loads(sql("""SELECT manifest FROM textcas_manifests
                      WHERE scope_id=:'scope' AND doc_id=:'doc' AND version=1;""",
                       scope=RUST_SCOPE, doc=doc))
    check((m["scope_id"], m["doc_id"], m["version"]) == (RUST_SCOPE, doc, 1), doc)
    check(m["entries"] == case["manifest"]["entries"], doc)
    raw = bytearray()
    for entry in m["entries"]:
        if entry["type"] == "inline":
            raw.extend(entry["text"].encode())
        else:
            key = entry["hash"]
            data = bytes.fromhex(sql("""SELECT encode(body,'hex') FROM textcas_chunks
                                   WHERE scope_id=:'scope' AND hash=:'key';""",
                                     scope=RUST_SCOPE, key=key))
            check(len(data) == entry["size"] and digest(data) == key, doc)
            raw.extend(data)
    check(len(raw) == m["total_bytes"] and raw == case["expected_text"].encode(), doc)
    check(digest(raw) == m["content_hash"] == case["manifest"]["content_hash"], doc)


def main():
    cases = json.loads(VECTORS.read_text(encoding="utf-8"))
    for case in cases:
        doc = case["name"]
        raw = case["expected_text"].encode()
        python_write(case, doc)
        check(cli("get", doc, scope=PY_SCOPE) == raw, doc)
        cli("verify", doc, scope=PY_SCOPE)
        rust_doc = "rust-" + doc
        cli("--strategy", case["strategy"], "--inline-threshold", str(case["inline_threshold"]),
            "save", rust_doc, "--expected-version", "0", data=raw)
        python_read(case, rust_doc)
        cli("save", rust_doc, "--expected-version", "0", data=b"stale", conflict=True)
        cli("restore", rust_doc, "1", "--expected-version", "0", conflict=True)
        cli("restore", rust_doc, "1", "--expected-version", "1")
        check(cli("get", rust_doc, "--version", "2") == raw, doc)
    print(f"{len(cases)} Python -> Rust and {len(cases)} Rust -> Python cases passed")


if __name__ == "__main__":
    main()
