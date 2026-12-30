use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::Value;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_textcas")
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .args(args)
        .output()
        .expect("failed to execute textcas binary")
}

fn exercise_cli_workflow(backend: &str, store_path: &str) {
    let long_a = "这是第一段超过256字节的稳定性测试内容，用于验证分块、复用和两阶段Diff跳过。".repeat(8);
    let long_b_v1 = "这是第二段将在版本二中修改的内容，用于验证精确行级差异输出。".repeat(8);
    let long_b_v2 = "这是第二段在版本二中已完成更新的内容，新增了审计字段验证。".repeat(8);

    let v1 = format!("# 设计宪章\n\n{}\n\n## 细则\n\n{}\n", long_a, long_b_v1);
    let v2 = format!("# 设计宪章\n\n{}\n\n## 细则\n\n{}\n", long_a, long_b_v2);

    // 1. Save v1
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "save",
        "charter.md",
        "--text",
        &v1,
        "--author",
        "yunfeng",
        "-m",
        "v1 init",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j1: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j1["manifest"]["version"], 1);
    assert_eq!(j1["manifest"]["parent_version"], Value::Null);
    assert_eq!(j1["chunks_written"], 2);
    assert_eq!(j1["unchanged"], false);

    // 2. Save v2
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "save",
        "charter.md",
        "--text",
        &v2,
        "--author",
        "yunfeng",
        "-m",
        "v2 update",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j2: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j2["manifest"]["version"], 2);
    assert_eq!(j2["manifest"]["parent_version"], 1);
    assert_eq!(j2["chunks_written"], 1);
    assert_eq!(j2["chunks_reused"], 1);

    // 3. Diff v1 -> v2 (1 chunk skipped, 2 chunks loaded)
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "diff",
        "charter.md",
        "1",
        "2",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let jd: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(jd["stats"]["skipped_chunks"], 1);
    assert_eq!(jd["stats"]["loaded_chunks"], 2);
    assert_eq!(jd["stats"]["is_identical"], false);

    // 4. Restore v1 -> creates v3
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "restore",
        "charter.md",
        "1",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let jr: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(jr["version"], 3);
    assert_eq!(jr["parent_version"], 2);
    assert_eq!(jr["restored_from"], 1);

    // 5. Get latest (v3) matches v1 byte-for-byte
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "get",
        "charter.md",
    ]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), v1);

    // 6. Verify all versions
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "verify",
        "charter.md",
    ]);
    assert!(out.status.success());
    let jv: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(jv.as_array().unwrap().len(), 3);

    // 7. List & Inspect & Human-readable diff
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "list",
        "charter.md",
    ]);
    assert!(out.status.success());
    let list_text = String::from_utf8(out.stdout).unwrap();
    assert!(list_text.contains("v1") && list_text.contains("v2") && list_text.contains("v3"));

    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "inspect",
        "charter.md",
    ]);
    assert!(out.status.success());
    let ji: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(ji["schema"], 1);
    assert_eq!(ji["version"], 3);
    assert_eq!(ji["parent_version"], 2);
    assert_eq!(ji["restored_from"], 1);

    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "diff",
        "charter.md",
        "1",
        "2",
    ]);
    assert!(out.status.success());
    let diff_text = String::from_utf8(out.stdout).unwrap();
    assert!(diff_text.contains("skipped_chunks=1"));
    assert!(diff_text.contains("loaded_chunks=2"));

    // 8. Save via stdin pipe and via --file
    let mut child = Command::new(bin())
        .args([
            "--backend",
            backend,
            "--store",
            store_path,
            "--scope",
            "team-a",
            "save",
            "stdin-doc",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"# From Stdin\n\nhello\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());

    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "get",
        "stdin-doc",
    ]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "# From Stdin\n\nhello\n");

    // 9. Enhanced diff flags (-U / --context, --inline, --json) and diff-draft (--text, --file, stdin, --version)
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "diff",
        "charter.md",
        "1",
        "2",
        "-U",
        "0",
        "--inline",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let inline_diff_text = String::from_utf8(out.stdout).unwrap();
    assert!(inline_diff_text.contains("[-"));
    assert!(inline_diff_text.contains("{+"));
    assert!(inline_diff_text.contains("skipped_chunks=1"));

    // diff-draft via --text against explicit --version 1 (zero persistence, skips unchanged chunk, exact line numbers)
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "diff-draft",
        "charter.md",
        "--version",
        "1",
        "--text",
        &v2,
        "-U",
        "0",
        "--inline",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let draft_text_out = String::from_utf8(out.stdout).unwrap();
    assert!(draft_text_out.contains("+++ team-a/charter.md@draft"));
    assert!(draft_text_out.contains("@@ -7,1 +7,1 @@"));
    assert!(draft_text_out.contains("[-"));
    assert!(draft_text_out.contains("{+"));
    assert!(draft_text_out.contains("skipped_chunks=1"));
    assert!(draft_text_out.contains("loaded_chunks=1"));

    // diff-draft via --file and --json against default latest (v3 == v1)
    let draft_file_dir = TempDir::new().unwrap();
    let draft_file = draft_file_dir.path().join("draft.md");
    std::fs::write(&draft_file, &v2).unwrap();
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "diff-draft",
        "charter.md",
        "--file",
        draft_file.to_str().unwrap(),
        "--context",
        "0",
        "--inline",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let jdd: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(jdd["old_version"], 3);
    assert_eq!(jdd["new_version"], Value::Null);
    assert_eq!(jdd["new_label"], "draft");
    assert_eq!(jdd["stats"]["skipped_chunks"], 1);
    assert_eq!(jdd["stats"]["loaded_chunks"], 1);
    assert_eq!(jdd["hunks"][0]["old_start_line"], 7);
    assert_eq!(jdd["hunks"][0]["new_start_line"], 7);
    assert!(!jdd["hunks"][0]["lines"][0]["inline_spans"]
        .as_array()
        .unwrap()
        .is_empty());

    // diff-draft via stdin pipe (identical to latest v3 -> 0 loaded chunks)
    let mut child = Command::new(bin())
        .args([
            "--backend",
            backend,
            "--store",
            store_path,
            "--scope",
            "team-a",
            "--json",
            "diff-draft",
            "charter.md",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(v1.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let jdd_same: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(jdd_same["stats"]["is_identical"], true);
    assert_eq!(jdd_same["stats"]["skipped_chunks"], 2);
    assert_eq!(jdd_same["stats"]["loaded_chunks"], 0);

    // Confirm diff-draft did NOT persist any new version (still 3 versions)
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "list",
        "charter.md",
    ]);
    assert!(out.status.success());
    let list_after_draft: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list_after_draft.as_array().unwrap().len(), 3);

    // 10. Scope isolation via CLI: team-b cannot see team-a's document
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-b",
        "get",
        "charter.md",
    ]);
    assert!(!out.status.success());

    // 10. CLI --expected-version, --skip-if-unchanged, --json unchanged & conflict exit code 3
    // 10a. Expecting v1 on non-existent doc fails with exit code 3 and structured conflict JSON.
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "save",
        "occ-cli.md",
        "--text",
        &v1,
        "--expected-version",
        "1",
    ]);
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    let conflict_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(conflict_err["error"], "version_conflict");
    assert_eq!(conflict_err["code"], 3);
    assert_eq!(conflict_err["scope_id"], "team-a");
    assert_eq!(conflict_err["doc_id"], "occ-cli.md");
    assert_eq!(conflict_err["expected"], 1);
    assert_eq!(conflict_err["actual"], 0);

    // 10b. --expected-version 0 creates v1 with unchanged=false.
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "save",
        "occ-cli.md",
        "--text",
        &v1,
        "--expected-version",
        "0",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j_occ1: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j_occ1["manifest"]["version"], 1);
    assert_eq!(j_occ1["unchanged"], false);

    // 10c. --expected-version 0 again conflicts with code 3 (actual=1) and does not append v2.
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "save",
        "occ-cli.md",
        "--text",
        &v2,
        "--expected-version",
        "0",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let conflict_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(conflict_err["error"], "version_conflict");
    assert_eq!(conflict_err["expected"], 0);
    assert_eq!(conflict_err["actual"], 1);

    // 10d. --skip-if-unchanged with identical content returns v1, unchanged=true, chunks_written=0.
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "save",
        "occ-cli.md",
        "--text",
        &v1,
        "--expected-version",
        "1",
        "--skip-if-unchanged",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j_skip: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j_skip["manifest"]["version"], 1);
    assert_eq!(j_skip["unchanged"], true);
    assert_eq!(j_skip["chunks_written"], 0);

    // Human-readable output for --skip-if-unchanged mentions "unchanged".
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "save",
        "occ-cli.md",
        "--text",
        &v1,
        "--skip-if-unchanged",
    ]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("unchanged "));

    // 10e. Saving new content with --expected-version 1 --skip-if-unchanged creates v2.
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "save",
        "occ-cli.md",
        "--text",
        &v2,
        "--expected-version",
        "1",
        "--skip-if-unchanged",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j_occ2: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j_occ2["manifest"]["version"], 2);
    assert_eq!(j_occ2["unchanged"], false);

    // 10f. Stale --expected-version 1 with --skip-if-unchanged and matching v2 text still conflicts (code 3).
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "save",
        "occ-cli.md",
        "--text",
        &v2,
        "--expected-version",
        "1",
        "--skip-if-unchanged",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let conflict_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(conflict_err["expected"], 1);
    assert_eq!(conflict_err["actual"], 2);

    // 10g. restore with stale --expected-version 1 conflicts with code 3 and does not append v3.
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "restore",
        "occ-cli.md",
        "1",
        "--expected-version",
        "1",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let conflict_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(conflict_err["error"], "version_conflict");
    assert_eq!(conflict_err["expected"], 1);
    assert_eq!(conflict_err["actual"], 2);

    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "list",
        "occ-cli.md",
    ]);
    assert!(out.status.success());
    let list_occ: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list_occ.as_array().unwrap().len(), 2);

    // 10h. restore with matching --expected-version 2 succeeds and creates v3.
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "--json",
        "restore",
        "occ-cli.md",
        "1",
        "--expected-version",
        "2",
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let j_restored: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j_restored["version"], 3);
    assert_eq!(j_restored["parent_version"], 2);
    assert_eq!(j_restored["restored_from"], 1);

    // Non-JSON conflict also returns exit code 3.
    let out = run_cli(&[
        "--backend",
        backend,
        "--store",
        store_path,
        "--scope",
        "team-a",
        "restore",
        "occ-cli.md",
        "1",
        "--expected-version",
        "2",
    ]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("version conflict"));
}

#[test]
fn cli_e2e_sqlite_backend() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("store.db");
    exercise_cli_workflow("sqlite", db.to_str().unwrap());
}

#[test]
fn cli_e2e_fs_backend() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("fs-store");
    exercise_cli_workflow("fs", root.to_str().unwrap());
}

#[test]
fn cli_rejects_corrupt_chunk_reuse_and_mismatched_manifest_on_sqlite_and_fs() {
    let original = "a".repeat(300);

    // --- SQLite ---
    {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("sec.db");
        let db_str = db.to_str().unwrap();

        let out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
        ]);
        assert!(out.status.success());

        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE chunks SET data = ?1 WHERE scope_id = 's1'",
                rusqlite::params!["b".repeat(300).into_bytes()],
            )
            .unwrap();
        }

        // Re-saving same text must fail and NOT create v2.
        let out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "save", "recover", "--text", &original,
        ]);
        assert!(!out.status.success());
        let out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "--json", "list", "recover",
        ]);
        assert!(out.status.success());
        let list: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);

        // Tamper v2 manifest version=3 -> verify --version 2 and restore 2 must fail.
        assert!(run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "save", "audit", "--text", "v1\n",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "save", "audit", "--text", "v2\n",
        ]).status.success());
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            let raw: String = conn
                .query_row(
                    "SELECT manifest_json FROM manifests WHERE scope_id='s1' AND doc_id='audit' AND version=2",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let mut j: Value = serde_json::from_str(&raw).unwrap();
            j["version"] = serde_json::json!(3);
            conn.execute(
                "UPDATE manifests SET manifest_json = ?1 WHERE scope_id='s1' AND doc_id='audit' AND version=2",
                rusqlite::params![serde_json::to_string(&j).unwrap()],
            )
            .unwrap();
        }
        assert!(!run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "verify", "audit", "--version", "2",
        ]).status.success());
        assert!(!run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "restore", "audit", "2",
        ]).status.success());
    }

    // --- FS ---
    {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("fs-sec");
        let root_str = root.to_str().unwrap();

        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
        ]);
        assert!(out.status.success());
        let saved: Value = serde_json::from_slice(&out.stdout).unwrap();
        let chunk_hash = saved["manifest"]["entries"][0]["hash"].as_str().unwrap();
        let scope_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, "s1");
        let chunk_path = root
            .join("scopes")
            .join(scope_hash.as_str())
            .join("chunks")
            .join(&chunk_hash[0..2])
            .join(chunk_hash);
        std::fs::write(&chunk_path, "b".repeat(300)).unwrap();

        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "save", "recover", "--text", &original,
        ]);
        assert!(!out.status.success());
        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "list", "recover",
        ]);
        assert!(out.status.success());
        let list: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);

        // Tamper v2 manifest version=3 -> verify --version 2 and restore 2 must fail.
        assert!(run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "save", "audit", "--text", "v1\n",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "save", "audit", "--text", "v2\n",
        ]).status.success());
        let doc_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, "audit");
        let v2_path = root
            .join("scopes")
            .join(scope_hash.as_str())
            .join("docs")
            .join(doc_hash.as_str())
            .join("v0000000002.json");
        let mut j: Value = serde_json::from_slice(&std::fs::read(&v2_path).unwrap()).unwrap();
        j["version"] = serde_json::json!(3);
        std::fs::write(&v2_path, serde_json::to_vec_pretty(&j).unwrap()).unwrap();

        assert!(!run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "verify", "audit", "--version", "2",
        ]).status.success());
        assert!(!run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "restore", "audit", "2",
        ]).status.success());
    }
}

#[test]
fn interop_vectors_round_trip_under_default_reader_settings() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("vectors.db");
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../../../spec/vectors/v1-interop.json")).unwrap();
    for v in cases {
        let m = &v["manifest"];
        let id = m["doc_id"].as_str().unwrap();
        let text = v["expected_text"].as_str().unwrap();
        let invoke = |args: &[&str]| {
            let out = Command::new(bin())
                .arg("--store")
                .arg(&db)
                .args(["--scope", m["scope_id"].as_str().unwrap()])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}: {}",
                id,
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        let output = invoke(&[
            "--json",
            "--strategy",
            v["strategy"].as_str().unwrap(),
            "--inline-threshold",
            &v["inline_threshold"].to_string(),
            "save",
            id,
            "--text",
            text,
        ]);
        let saved: Value = serde_json::from_slice(&output).unwrap();
        for field in [
            "entries",
            "total_bytes",
            "content_hash",
            "scope_id",
            "doc_id",
            "version",
        ] {
            assert_eq!(saved["manifest"][field], m[field], "{id}: {field}");
        }
        assert_eq!(invoke(&["get", id]), text.as_bytes());
        invoke(&["verify", id]);
    }
}

#[cfg(feature = "postgres")]
#[test]
#[ignore = "run scripts/test-postgres.sh with an isolated PG17 database"]
fn postgres_cli_workflow() {
    exercise_cli_workflow("postgres", &std::env::var("TEXTCAS_TEST_PG").unwrap());
}

#[test]
fn cli_skip_if_unchanged_rejects_corrupted_and_missing_chunks_on_sqlite_and_fs() {
    let original = "a".repeat(300);

    // --- SQLite ---
    for delete_chunk in [false, true] {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("skip-sec.db");
        let db_str = db.to_str().unwrap();

        let out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
        ]);
        assert!(out.status.success());

        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            if delete_chunk {
                conn.execute("DELETE FROM chunks WHERE scope_id = 's1'", [])
                    .unwrap();
            } else {
                conn.execute(
                    "UPDATE chunks SET data = ?1 WHERE scope_id = 's1'",
                    rusqlite::params!["b".repeat(300).into_bytes()],
                )
                .unwrap();
            }
        }

        // Stale expected-version 0 must STILL return exit code 3 (conflict precedence).
        let out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
            "--expected-version", "0", "--skip-if-unchanged",
        ]);
        assert_eq!(out.status.code(), Some(3));

        // Matching expected-version 1 + --skip-if-unchanged must FAIL (exit 1, not unchanged=true).
        let out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
            "--expected-version", "1", "--skip-if-unchanged",
        ]);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());

        let list_out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "--json", "list", "recover",
        ]);
        assert!(list_out.status.success());
        let list: Value = serde_json::from_slice(&list_out.stdout).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
    }

    // --- FS ---
    for delete_chunk in [false, true] {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("fs-skip-sec");
        let root_str = root.to_str().unwrap();

        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
        ]);
        assert!(out.status.success());
        let saved: Value = serde_json::from_slice(&out.stdout).unwrap();
        let chunk_hash = saved["manifest"]["entries"][0]["hash"].as_str().unwrap();
        let scope_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, "s1");
        let chunk_path = root
            .join("scopes")
            .join(scope_hash.as_str())
            .join("chunks")
            .join(&chunk_hash[0..2])
            .join(chunk_hash);
        if delete_chunk {
            std::fs::remove_file(&chunk_path).unwrap();
        } else {
            std::fs::write(&chunk_path, "b".repeat(300)).unwrap();
        }

        // Stale expected-version 0 must STILL return exit code 3 (conflict precedence).
        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
            "--expected-version", "0", "--skip-if-unchanged",
        ]);
        assert_eq!(out.status.code(), Some(3));

        // Matching expected-version 1 + --skip-if-unchanged must FAIL (exit 1, not unchanged=true).
        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
            "--expected-version", "1", "--skip-if-unchanged",
        ]);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());

        let list_out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "list", "recover",
        ]);
        assert!(list_out.status.success());
        let list: Value = serde_json::from_slice(&list_out.stdout).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
    }
}

#[test]
fn cli_sqlite_cold_start_concurrent_processes() {
    use std::sync::{Arc, Barrier};

    // 10 rounds x 6 simultaneous OS processes targeting a brand-new, non-existent SQLite DB file.
    let mut total_ok = 0usize;
    let mut total_conflict = 0usize;

    for round in 0..10 {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join(format!("cold-{}.db", round));
        let db_str = db.to_str().unwrap().to_string();
        let barrier = Arc::new(Barrier::new(6));

        let mut threads = Vec::new();
        for i in 0..6 {
            let db_arg = db_str.clone();
            let b = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let text = format!("# Round {} Proc {}\n\n{}\n", round, i, "x".repeat(300));
                b.wait();
                run_cli(&[
                    "--backend",
                    "sqlite",
                    "--store",
                    &db_arg,
                    "--scope",
                    "cold-scope",
                    "--json",
                    "save",
                    "doc",
                    "--text",
                    &text,
                    "--expected-version",
                    "0",
                ])
            }));
        }

        let mut round_ok = 0usize;
        let mut round_conflict = 0usize;
        for t in threads {
            let out = t.join().unwrap();
            match out.status.code() {
                Some(0) => {
                    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
                    assert_eq!(j["manifest"]["version"], 1);
                    assert_eq!(j["unchanged"], false);
                    round_ok += 1;
                }
                Some(3) => {
                    let j: Value = serde_json::from_slice(&out.stderr).unwrap();
                    assert_eq!(j["error"], "version_conflict");
                    assert_eq!(j["expected"], 0);
                    assert_eq!(j["actual"], 1);
                    round_conflict += 1;
                }
                other => panic!(
                    "round {} unexpected exit {:?}: stdout='{}' stderr='{}'",
                    round,
                    other,
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            }
        }
        assert_eq!(round_ok, 1, "round {} expected 1 winner", round);
        assert_eq!(round_conflict, 5, "round {} expected 5 conflicts", round);
        total_ok += round_ok;
        total_conflict += round_conflict;
    }

    assert_eq!(total_ok, 10);
    assert_eq!(total_conflict, 50);

    // Also verify cold-start concurrent `--skip-if-unchanged` across 6 processes on a fresh DB.
    for round in 0..5 {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join(format!("cold-dedup-{}.db", round));
        let db_str = db.to_str().unwrap().to_string();
        let shared_text = format!("# Cold Dedup {}\n\n{}\n", round, "y".repeat(300));
        let barrier = Arc::new(Barrier::new(6));

        let mut threads = Vec::new();
        for _ in 0..6 {
            let db_arg = db_str.clone();
            let text = shared_text.clone();
            let b = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                b.wait();
                run_cli(&[
                    "--backend",
                    "sqlite",
                    "--store",
                    &db_arg,
                    "--scope",
                    "cold-scope",
                    "--json",
                    "save",
                    "dedup-doc",
                    "--text",
                    &text,
                    "--skip-if-unchanged",
                ])
            }));
        }

        let mut created = 0usize;
        let mut skipped = 0usize;
        for t in threads {
            let out = t.join().unwrap();
            assert!(
                out.status.success(),
                "round {} stderr: {}",
                round,
                String::from_utf8_lossy(&out.stderr)
            );
            let j: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(j["manifest"]["version"], 1);
            if j["unchanged"] == true {
                skipped += 1;
            } else {
                created += 1;
            }
        }
        assert_eq!(created, 1);
        assert_eq!(skipped, 5);

        let list_out = run_cli(&[
            "--backend",
            "sqlite",
            "--store",
            &db_str,
            "--scope",
            "cold-scope",
            "--json",
            "list",
            "dedup-doc",
        ]);
        assert!(list_out.status.success());
        let list: Value = serde_json::from_slice(&list_out.stdout).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
    }
}
