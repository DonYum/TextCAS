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

fn run_cli_with_stdin(args: &[&str], stdin_bytes: &[u8]) -> std::process::Output {
    let mut child = Command::new(bin())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn textcas binary");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(stdin_bytes)
        .expect("failed to write stdin");
    child.wait_with_output().expect("failed to wait on textcas")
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
        std::fs::write(chunk_path, "b".repeat(300)).unwrap();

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

        // Matching expected-version 1 + --skip-if-unchanged must FAIL with integrity exit code 5.
        let out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
            "--expected-version", "1", "--skip-if-unchanged",
        ]);
        assert_eq!(out.status.code(), Some(5));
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
            std::fs::write(chunk_path, "b".repeat(300)).unwrap();
        }

        // Stale expected-version 0 must STILL return exit code 3 (conflict precedence).
        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
            "--expected-version", "0", "--skip-if-unchanged",
        ]);
        assert_eq!(out.status.code(), Some(3));

        // Matching expected-version 1 + --skip-if-unchanged must FAIL with integrity exit code 5.
        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "save", "recover", "--text", &original,
            "--expected-version", "1", "--skip-if-unchanged",
        ]);
        assert_eq!(out.status.code(), Some(5));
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

fn clean_cmd() -> Command {
    let mut cmd = Command::new(bin());
    for key in [
        "TEXTCAS_STORE",
        "TEXTCAS_BACKEND",
        "TEXTCAS_SCOPE",
        "TEXTCAS_INLINE_THRESHOLD",
        "TEXTCAS_STRATEGY",
        "TEXTCAS_COLOR",
        "NO_COLOR",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

#[test]
fn zero_config_workspace_lifecycle_and_json_exit_code_contracts() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    let nested = ws.join("docs").join("nested");
    let isolated = tmp.path().join("no-workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&isolated).unwrap();

    // 1. Running outside any workspace with no --store / env returns exit code 4 (workspace_not_found).
    let out = clean_cmd()
        .current_dir(&isolated)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "ls"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert!(out.stdout.is_empty());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"], "workspace_not_found");
    assert_eq!(err["code"], 4);

    // 2. `textcas init --json` creates `.textcas/config.toml` and `.textcas/store.db`.
    let out = clean_cmd()
        .current_dir(&ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--scope", "acme", "--json", "init"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let init_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(init_json["initialized"], true);
    assert_eq!(init_json["backend"], "sqlite");
    assert_eq!(init_json["scope"], "acme");
    assert!(ws.join(".textcas/config.toml").is_file());
    assert!(ws.join(".textcas/store.db").is_file());

    // Re-running init without --force fails with code 1 (config_error).
    let out = clean_cmd()
        .current_dir(&ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "init"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let init_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(init_err["error"], "config_error");
    assert_eq!(init_err["code"], 1);

    // 3. Upward `.textcas/` discovery from nested subdirectory works without any flags!
    let p1 = "第一段共享长内容，用来验证跨版本去重与两阶段跳过机制。".repeat(12);
    let p2_v1 = "第二段初始版本内容，待后续修改。".repeat(12);
    let p2_v2 = "第二段已修订内容，新增治理条款。".repeat(12);
    let p2_draft = "第二段草稿预览内容，尚未写入存储。".repeat(12);

    let v1_text = format!("# Spec\n\n{}\n\n## Details\n\n{}\n", p1, p2_v1);
    let v2_text = format!("# Spec\n\n{}\n\n## Details\n\n{}\n", p1, p2_v2);
    let draft_text = format!("# Spec\n\n{}\n\n## Details\n\n{}\n", p1, p2_draft);

    let v1_file = nested.join("spec.md");
    std::fs::write(&v1_file, &v1_text).unwrap();

    // `put --file` from nested directory
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args([
            "--json",
            "put",
            "spec.md",
            "--file",
            v1_file.to_str().unwrap(),
            "--expected-version",
            "0",
            "--author",
            "agent",
            "-m",
            "initial",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let put1: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(put1["manifest"]["scope_id"], "acme");
    assert_eq!(put1["manifest"]["version"], 1);
    assert_eq!(put1["unchanged"], false);

    // `put --skip-unchanged` via stdin skips creating v2
    let mut child = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "put", "spec.md", "--skip-unchanged"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(v1_text.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let put_skip: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(put_skip["manifest"]["version"], 1);
    assert_eq!(put_skip["unchanged"], true);

    // `put` v2
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args([
            "--json",
            "put",
            "spec.md",
            "--text",
            &v2_text,
            "--expected-version",
            "1",
            "-m",
            "v2",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let put2: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(put2["manifest"]["version"], 2);
    assert_eq!(put2["chunks_reused"], 1);

    // Put a second doc to test `ls` sorting & prefix filter
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["put", "notes/todo.md", "--text", "# Todo\n\nShip CLI\n"])
        .output()
        .unwrap();
    assert!(out.status.success());

    // 4. `ls --json` and `ls <prefix> --json`
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "ls"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let ls_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = ls_json.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["doc_id"], "notes/todo.md");
    assert_eq!(arr[1]["doc_id"], "spec.md");
    assert_eq!(arr[1]["latest_version"], 2);
    assert_eq!(arr[1]["version_count"], 2);

    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "ls", "notes/"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let ls_pfx: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(ls_pfx.as_array().unwrap().len(), 1);

    // 5. `log --json` and `log --limit 1`
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "log", "spec.md", "--limit", "1"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let log_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(log_json.as_array().unwrap().len(), 1);
    assert_eq!(log_json[0]["version"], 2);

    // 6. `diff` with `--color always` emits ANSI codes; `--color never` emits plain text
    let out_colored = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--color", "always", "diff", "spec.md", "1", "2"])
        .output()
        .unwrap();
    assert!(out_colored.status.success());
    assert!(String::from_utf8_lossy(&out_colored.stdout).contains("\x1b["));

    let out_plain = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--color", "never", "diff", "spec.md", "1", "2"])
        .output()
        .unwrap();
    assert!(out_plain.status.success());
    assert!(!String::from_utf8_lossy(&out_plain.stdout).contains("\x1b["));

    // 7. `diff-draft --json` and human output (zero writes, with `-U` and `--inline`)
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args([
            "--json",
            "diff-draft",
            "spec.md",
            "-U",
            "2",
            "--inline",
            "--text",
            &draft_text,
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let draft_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(draft_json["old_version"], 2);
    assert_eq!(draft_json["new_version"], Value::Null);
    assert_eq!(draft_json["new_label"], "draft");
    assert_eq!(draft_json["stats"]["is_identical"], false);
    assert_eq!(draft_json["stats"]["skipped_chunks"], 1);

    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["diff-draft", "spec.md", "--version", "1", "--text", &v1_text])
        .output()
        .unwrap();
    assert!(out.status.success());
    let draft_text_out = String::from_utf8_lossy(&out.stdout);
    assert!(draft_text_out.contains("@draft"));
    assert!(draft_text_out.contains("no differences"));

    // 8. `get --output` writes reconstructed file
    let export_path = nested.join("exported.md");
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args([
            "get",
            "spec.md",
            "--version",
            "1",
            "--output",
            export_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(std::fs::read_to_string(&export_path).unwrap(), v1_text);

    // 9. `restore`, `verify` (all docs in scope), and `stats --json`
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "restore", "spec.md", "1", "--expected-version", "2"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let rest_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rest_json["version"], 3);
    assert_eq!(rest_json["restored_from"], 1);

    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "verify"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let verify_all: Value = serde_json::from_slice(&out.stdout).unwrap();
    // notes/todo.md (1 version) + spec.md (3 versions) = 4 verified versions
    assert_eq!(verify_all.as_array().unwrap().len(), 4);

    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "stats"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stats_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats_json["scope_id"], "acme");
    assert_eq!(stats_json["document_count"], 2);
    assert_eq!(stats_json["version_count"], 4);
    assert!(stats_json["dedup_saved_bytes"].as_u64().unwrap() > 0);

    // Human stats output renders cleanly
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["stats"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("dedup saved:"));

    // 10. Semantic exit codes:
    // 10a. Missing document -> exit code 4
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "get", "does-not-exist.md"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    let nf_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(nf_err["error"], "not_found");
    assert_eq!(nf_err["resource"], "document");
    assert_eq!(nf_err["code"], 4);

    // 10b. Missing version -> exit code 4
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "get", "spec.md", "--version", "99"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    let vf_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(vf_err["error"], "not_found");
    assert_eq!(vf_err["resource"], "version");
    assert_eq!(vf_err["version"], 99);

    // 10c. Invalid CLI argument -> exit code 2 (clap)
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--unknown-flag"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // 10d. Tampered chunk -> `verify` returns exit code 5 (integrity_error)
    {
        let conn = rusqlite::Connection::open(ws.join(".textcas/store.db")).unwrap();
        conn.execute(
            "UPDATE chunks SET data = X'626164' WHERE scope_id = 'acme'",
            [],
        )
        .unwrap();
    }
    let out = clean_cmd()
        .current_dir(&nested)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(["--json", "verify", "spec.md", "--version", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(5));
    let int_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(int_err["error"], "integrity_error");
    assert_eq!(int_err["code"], 5);
}

#[test]
fn env_vars_and_user_config_and_completions_work() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg = home.join(".config");
    let cfg_dir = xdg.join("textcas");
    let cwd = tmp.path().join("anywhere");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();

    // User-level `~/.config/textcas/config.toml` with FS backend
    let fs_store = tmp.path().join("global-fs-store");
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "backend = \"fs\"\nstore = '{}'\nscope = \"user-default\"\n",
            fs_store.display()
        ),
    )
    .unwrap();

    let out = clean_cmd()
        .current_dir(&cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["--json", "put", "memo.md", "--text", "hello from user config\n"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let put_user: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(put_user["manifest"]["scope_id"], "user-default");
    assert!(fs_store.join("scopes").is_dir());

    // Environment variables override user config (`TEXTCAS_STORE` / `TEXTCAS_BACKEND` / `TEXTCAS_SCOPE`)
    let env_db = tmp.path().join("env.db");
    let out = clean_cmd()
        .current_dir(&cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("TEXTCAS_BACKEND", "sqlite")
        .env("TEXTCAS_STORE", env_db.to_str().unwrap())
        .env("TEXTCAS_SCOPE", "env-team")
        .args(["--json", "put", "env-doc.md", "--text", "hello from env\n"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let put_env: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(put_env["manifest"]["scope_id"], "env-team");
    assert!(env_db.is_file());

    // Completions work without any workspace for bash, zsh, and fish
    for (shell, marker) in [
        ("bash", "_textcas_completions"),
        ("zsh", "#compdef textcas"),
        ("fish", "complete -c textcas"),
    ] {
        let out = clean_cmd()
            .current_dir(&cwd)
            .env("HOME", tmp.path().join("empty-home"))
            .env("XDG_CONFIG_HOME", tmp.path().join("empty-xdg"))
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(out.status.success(), "completions {shell} failed");
        let script = String::from_utf8(out.stdout).unwrap();
        assert!(script.contains(marker), "{shell} missing {marker}");
        assert!(script.contains("diff-draft"), "{shell} missing diff-draft");
        assert!(script.contains("stats"), "{shell} missing stats");
    }

    // Without `postgres` feature, passing postgres:// URI gives clear actionable error.
    #[cfg(not(feature = "postgres"))]
    {
        let out = clean_cmd()
            .current_dir(&cwd)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .args([
                "--json",
                "--store",
                "postgres://user:pass@localhost:5432/textcas",
                "ls",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "feature_disabled");
        assert!(err["message"].as_str().unwrap().contains("--features postgres"));
    }
}

#[test]
fn cli_e2e_diff_boundary_regressions_on_sqlite_and_fs() {
    // Verify --strategy help text reflects both save and draft diff usage.
    let help_out = run_cli(&["--help"]);
    assert!(help_out.status.success());
    let help_text = String::from_utf8(help_out.stdout).unwrap();
    assert!(
        !help_text.contains("used only when saving"),
        "help text should not claim --strategy is save-only:\n{}",
        help_text
    );
    assert!(help_text.contains("draft"), "help text:\n{}", help_text);

    let huge_u = ((usize::MAX / 2) + 1).to_string();

    for backend in ["sqlite", "fs"] {
        let dir = TempDir::new().unwrap();
        let store_path = if backend == "sqlite" {
            dir.path().join("reg.db")
        } else {
            dir.path().join("reg-fs")
        };
        let store_str = store_path.to_str().unwrap();

        // 1. Mid-line indentation regression: "a\n\nsame\n" -> "a\n\n  same\n"
        assert!(run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "save", "indent.md", "--text", "a\n\nsame\n",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "save", "indent.md", "--text", "a\n\n  same\n",
        ]).status.success());

        for out in [
            run_cli(&[
                "--backend", backend, "--store", store_str, "--scope", "reg",
                "diff", "indent.md", "1", "2", "-U", "0",
            ]),
            run_cli(&[
                "--backend", backend, "--store", store_str, "--scope", "reg",
                "diff-draft", "indent.md", "--version", "1", "--text", "a\n\n  same\n", "-U", "0",
            ]),
        ] {
            assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
            let s = String::from_utf8(out.stdout).unwrap();
            assert!(s.contains("@@ -3,1 +3,1 @@"), "{}: got:\n{}", backend, s);
            assert!(s.contains("-same\n"), "{}: got:\n{}", backend, s);
            assert!(s.contains("+  same\n"), "{}: got:\n{}", backend, s);
            assert!(!s.contains("No newline at end of file"), "{}: got:\n{}", backend, s);
        }

        // 1b. Mid-line indentation followed by a >256-byte chunk:
        //     diff must NOT load the unchanged chunk and falls back to exact byte range;
        //     diff-draft skips the chunk yet renders the complete line-3 replacement.
        let long_line = format!("{}\n", "长段落内容用于验证半行边界未加载块时的行为。".repeat(6));
        let long_v1 = format!("a\n\n{}", long_line);
        let long_v2 = format!("a\n\n  {}", long_line);
        assert!(run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "save", "indent-chunk.md", "--text", &long_v1,
        ]).status.success());
        assert!(run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "save", "indent-chunk.md", "--text", &long_v2,
        ]).status.success());

        let out_diff = run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "diff", "indent-chunk.md", "1", "2", "-U", "0",
        ]);
        assert!(out_diff.status.success());
        let s_diff = String::from_utf8(out_diff.stdout).unwrap();
        assert!(s_diff.contains("@@ bytes -3..3 +3..5"), "{}: got:\n{}", backend, s_diff);
        assert!(s_diff.contains("skipped_chunks=1 | loaded_chunks=0"), "{}: got:\n{}", backend, s_diff);
        assert!(!s_diff.contains("@@ -2,0 +3,1 @@"), "{}: got:\n{}", backend, s_diff);
        assert!(!s_diff.contains("No newline at end of file"), "{}: got:\n{}", backend, s_diff);

        let out_draft = run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "diff-draft", "indent-chunk.md", "--version", "1", "--text", &long_v2, "-U", "0",
        ]);
        assert!(out_draft.status.success());
        let s_draft = String::from_utf8(out_draft.stdout).unwrap();
        assert!(s_draft.contains("@@ -3,1 +3,1 @@"), "{}: got:\n{}", backend, s_draft);
        assert!(s_draft.contains("skipped_chunks=1 | loaded_chunks=0"), "{}: got:\n{}", backend, s_draft);
        assert!(!s_draft.contains("No newline at end of file"), "{}: got:\n{}", backend, s_draft);

        // 2. Standalone CR regression: "# h\r\rold\r" -> "# h\r\rnew\r"
        assert!(run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "save", "cr.md", "--text", "# h\r\rold\r",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "save", "cr.md", "--text", "# h\r\rnew\r",
        ]).status.success());

        for out in [
            run_cli(&[
                "--backend", backend, "--store", store_str, "--scope", "reg",
                "diff", "cr.md", "1", "2", "-U", "0",
            ]),
            run_cli(&[
                "--backend", backend, "--store", store_str, "--scope", "reg",
                "diff-draft", "cr.md", "--version", "1", "--text", "# h\r\rnew\r", "-U", "0",
            ]),
        ] {
            assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
            let s = String::from_utf8(out.stdout).unwrap();
            assert!(s.contains("@@ -3,1 +3,1 @@"), "{}: got:\n{}", backend, s);
            assert!(!s.contains("No newline at end of file"), "{}: got:\n{}", backend, s);
        }

        // 3. Large -U context radius must not panic/overflow.
        assert!(run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "save", "huge-ctx.md", "--text", "a\nold\n",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", backend, "--store", store_str, "--scope", "reg",
            "save", "huge-ctx.md", "--text", "a\nnew\n",
        ]).status.success());

        for out in [
            run_cli(&[
                "--backend", backend, "--store", store_str, "--scope", "reg",
                "diff", "huge-ctx.md", "1", "2", "-U", &huge_u,
            ]),
            run_cli(&[
                "--backend", backend, "--store", store_str, "--scope", "reg",
                "diff-draft", "huge-ctx.md", "--version", "1", "--text", "a\nnew\n", "-U", &huge_u,
            ]),
        ] {
            assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
            let s = String::from_utf8(out.stdout).unwrap();
            assert!(s.contains("@@ -1,2 +1,2 @@"), "{}: got:\n{}", backend, s);
        }
    }
}

#[test]
fn verify_detects_missing_history_versions_and_truncated_manifests_with_exit_5() {
    // --- SQLite: v1 -> v2 -> restore v1 (v3), delete v2 -> verify --all / doc / v3 all exit 5 ---
    {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("chain.db");
        let db_str = db.to_str().unwrap();

        assert!(run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "put", "doc.md", "--text", "v1\n",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "put", "doc.md", "--text", "v2\n",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "restore", "doc.md", "1",
        ]).status.success());

        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute(
                "DELETE FROM manifests WHERE scope_id='s1' AND doc_id='doc.md' AND version=2",
                [],
            )
            .unwrap();
        }

        for extra in [
            vec!["--json", "verify", "--all"],
            vec!["--json", "verify", "doc.md"],
            vec!["--json", "verify", "doc.md", "--version", "3"],
        ] {
            let mut args = vec!["--backend", "sqlite", "--store", db_str, "--scope", "s1"];
            args.extend(extra);
            let out = run_cli(&args);
            assert_eq!(out.status.code(), Some(5), "args={:?} stderr={}", args, String::from_utf8_lossy(&out.stderr));
            assert!(out.stdout.is_empty());
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(err["error"], "integrity_error");
            assert_eq!(err["code"], 5);
        }

        // Truncated manifest JSON in SQLite also returns exit code 5.
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE manifests SET manifest_json = '{\"schema\":1' WHERE scope_id='s1' AND doc_id='doc.md' AND version=1",
                [],
            )
            .unwrap();
        }
        let out = run_cli(&[
            "--backend", "sqlite", "--store", db_str, "--scope", "s1",
            "--json", "verify", "doc.md", "--version", "1",
        ]);
        assert_eq!(out.status.code(), Some(5));
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "integrity_error");
        assert_eq!(err["code"], 5);
    }

    // --- FS: v1 -> v2 -> restore v1 (v3), delete v2 AND truncate v2 JSON -> exit code 5 ---
    {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("chain-fs");
        let root_str = root.to_str().unwrap();

        assert!(run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "put", "doc.md", "--text", "v1\n",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "put", "doc.md", "--text", "v2\n",
        ]).status.success());
        assert!(run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "restore", "doc.md", "1",
        ]).status.success());

        let scope_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, "s1");
        let doc_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, "doc.md");
        let doc_dir = root
            .join("scopes")
            .join(scope_hash.as_str())
            .join("docs")
            .join(doc_hash.as_str());
        let v2_path = doc_dir.join("v0000000002.json");

        // Case A: Truncated v2 JSON -> exit code 5
        let saved_v2 = std::fs::read(&v2_path).unwrap();
        std::fs::write(&v2_path, b"{\"schema\": 1, \"broken").unwrap();
        for extra in [
            vec!["--json", "verify", "--all"],
            vec!["--json", "verify", "doc.md"],
            vec!["--json", "verify", "doc.md", "--version", "2"],
        ] {
            let mut args = vec!["--backend", "fs", "--store", root_str, "--scope", "s1"];
            args.extend(extra);
            let out = run_cli(&args);
            assert_eq!(out.status.code(), Some(5), "truncated FS args={:?} stderr={}", args, String::from_utf8_lossy(&out.stderr));
            assert!(out.stdout.is_empty());
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(err["error"], "integrity_error");
            assert_eq!(err["code"], 5);
        }

        // Case B: Deleted v2 -> exit code 5
        std::fs::remove_file(&v2_path).unwrap();
        for extra in [
            vec!["--json", "verify", "--all"],
            vec!["--json", "verify", "doc.md"],
            vec!["--json", "verify", "doc.md", "--version", "3"],
        ] {
            let mut args = vec!["--backend", "fs", "--store", root_str, "--scope", "s1"];
            args.extend(extra);
            let out = run_cli(&args);
            assert_eq!(out.status.code(), Some(5), "deleted FS v2 args={:?} stderr={}", args, String::from_utf8_lossy(&out.stderr));
            assert!(out.stdout.is_empty());
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(err["error"], "integrity_error");
            assert_eq!(err["code"], 5);
        }

        // Case C: Restore v2, add v4 restoring v2, then delete v2 -> v4 restored_from=2 (>= min_retained=1) is dangling -> exit code 5
        std::fs::write(&v2_path, saved_v2).unwrap();
        assert!(run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "restore", "doc.md", "2",
        ]).status.success());
        std::fs::remove_file(&v2_path).unwrap();
        let out = run_cli(&[
            "--backend", "fs", "--store", root_str, "--scope", "s1",
            "--json", "verify", "doc.md", "--version", "4",
        ]);
        assert_eq!(out.status.code(), Some(5));
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "integrity_error");
        assert_eq!(err["code"], 5);
    }
}

#[test]
fn json_contracts_for_completions_arg_errors_log_missing_and_config_fallback_and_init_redaction() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let xdg = home.join(".config");
    let global_cfg_dir = xdg.join("textcas");
    let ws = tmp.path().join("ws-scope-only");
    let pg_ws = tmp.path().join("pg-init-ws");
    std::fs::create_dir_all(&global_cfg_dir).unwrap();
    std::fs::create_dir_all(ws.join(".textcas")).unwrap();
    std::fs::create_dir_all(&pg_ws).unwrap();

    // 1. `--json completions bash|zsh|fish` emits valid structured JSON.
    for (shell, marker) in [
        ("bash", "_textcas_completions"),
        ("zsh", "#compdef textcas"),
        ("fish", "complete -c textcas"),
    ] {
        let out = clean_cmd()
            .current_dir(&ws)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .args(["--json", "completions", shell])
            .output()
            .unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["shell"], shell);
        assert!(parsed["script"].as_str().unwrap().contains(marker));
    }

    // 2. `--json put` missing required arg emits structured JSON on stderr with exit code 2.
    let out = clean_cmd()
        .current_dir(&ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["--json", "put"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let arg_err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(arg_err["error"], "invalid_arguments");
    assert_eq!(arg_err["code"], 2);
    assert!(!arg_err["message"].as_str().unwrap().is_empty());

    // 3. Workspace config setting ONLY `scope` falls back to global user config's `store` & `backend`.
    let global_db = tmp.path().join("global.db");
    std::fs::write(
        global_cfg_dir.join("config.toml"),
        format!("backend = \"sqlite\"\nstore = '{}'\nscope = \"global\"\n", global_db.display()),
    )
    .unwrap();
    std::fs::write(ws.join(".textcas/config.toml"), "scope = \"ws-only\"\n").unwrap();

    let out = clean_cmd()
        .current_dir(&ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["--json", "stats"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stats: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["scope_id"], "ws-only");
    assert_eq!(stats["document_count"], 0);

    // 4. `log missing` returns exit code 4 with structured `not_found` JSON.
    let out = clean_cmd()
        .current_dir(&ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["--json", "log", "missing-doc.md"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert!(out.stdout.is_empty());
    let nf: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(nf["error"], "not_found");
    assert_eq!(nf["resource"], "document");
    assert_eq!(nf["code"], 4);

    // 5. `init` with PostgreSQL URI redacts password in both JSON and plain output & sets 0600 permissions.
    let pg_uri = "postgres://alice:s3cr3t-pass@db.internal:5432/textcas";
    let out_json = clean_cmd()
        .current_dir(&pg_ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args([
            "--json",
            "--backend",
            "postgres",
            "--store",
            pg_uri,
            "init",
        ])
        .output()
        .unwrap();
    assert!(out_json.status.success(), "stderr: {}", String::from_utf8_lossy(&out_json.stderr));
    let stdout_json = String::from_utf8(out_json.stdout).unwrap();
    assert!(!stdout_json.contains("s3cr3t-pass"));
    let parsed_init: Value = serde_json::from_str(&stdout_json).unwrap();
    assert_eq!(
        parsed_init["store"],
        "postgres://alice:***@db.internal:5432/textcas"
    );

    let out_human = clean_cmd()
        .current_dir(&pg_ws)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args([
            "--backend",
            "postgres",
            "--store",
            pg_uri,
            "init",
            "--force",
        ])
        .output()
        .unwrap();
    assert!(out_human.status.success(), "stderr: {}", String::from_utf8_lossy(&out_human.stderr));
    let stdout_human = String::from_utf8(out_human.stdout).unwrap();
    assert!(!stdout_human.contains("s3cr3t-pass"));
    assert!(stdout_human.contains("postgres://alice:***@db.internal:5432/textcas"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(pg_ws.join(".textcas/config.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "expected 0600 permissions on config.toml, got {:o}", mode);
    }
}

#[test]
fn cli_e2e_lifecycle_gc_prune_and_cross_backend_export_import() {
    let dir = TempDir::new().unwrap();
    let sqlite_db = dir.path().join("src.db");
    let fs_store = dir.path().join("dst-fs");
    let archive_file = dir.path().join("backup.ndjson");
    let sqlite_str = sqlite_db.to_str().unwrap();
    let fs_str = fs_store.to_str().unwrap();
    let archive_str = archive_file.to_str().unwrap();

    let shared = format!("shared-{}", "跨文档共享段落内容。".repeat(20));
    let unique_a1 = format!("unique-a1-{}", "文档A第一版独有段落。".repeat(20));
    let unique_a2 = format!("unique-a2-{}", "文档A第二版独有段落。".repeat(20));
    let unique_b = format!("unique-b-{}", "文档B独有段落内容。".repeat(20));

    let doc_a_v1 = format!("# A\n\n{}\n\n{}\n", shared, unique_a1);
    let doc_a_v2 = format!("# A\n\n{}\n\n{}\n", shared, unique_a2);
    let doc_b_v1 = format!("# B\n\n{}\n\n{}\n", shared, unique_b);

    // Seed SQLite backend
    for (doc, body) in [
        ("a.md", doc_a_v1.as_str()),
        ("a.md", doc_a_v2.as_str()),
        ("b.md", doc_b_v1.as_str()),
    ] {
        let out = run_cli(&[
            "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
            "put", doc, "--text", body,
        ]);
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    }
    // Restore a.md v1 -> v3
    let out = run_cli(&[
        "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
        "restore", "a.md", "1",
    ]);
    assert!(out.status.success());

    // 1. Prune a.md defaults to dry-run preview (zero side effects) when --execute is omitted!
    let dry_prune = run_cli(&[
        "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
        "--json", "prune", "a.md", "--retain-latest", "2",
    ]);
    assert!(dry_prune.status.success());
    let dp: Value = serde_json::from_slice(&dry_prune.stdout).unwrap();
    assert_eq!(dp["dry_run"], true);
    assert_eq!(dp["pruned_versions"], 1);
    assert_eq!(dp["retained_versions"], 2);
    // Still 3 versions in SQLite after default dry-run prune.
    let log_before = run_cli(&[
        "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
        "--json", "log", "a.md",
    ]);
    assert_eq!(serde_json::from_slice::<Value>(&log_before.stdout).unwrap().as_array().unwrap().len(), 3);

    let real_prune = run_cli(&[
        "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
        "--json", "prune", "a.md", "--retain-latest", "2", "--execute",
    ]);
    assert!(real_prune.status.success());
    let rp: Value = serde_json::from_slice(&real_prune.stdout).unwrap();
    assert_eq!(rp["dry_run"], false);
    assert_eq!(rp["pruned_versions"], 1);

    // Pruned store still passes full verify!
    let verify_pruned = run_cli(&[
        "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
        "verify", "--all",
    ]);
    assert!(
        verify_pruned.status.success(),
        "verify after prune failed: {}",
        String::from_utf8_lossy(&verify_pruned.stderr)
    );

    // 1b. Export MUST refuse to overwrite the active SQLite database or its sidecar files!
    for conflicting in [
        sqlite_str.to_string(),
        format!("{}-wal", sqlite_str),
        format!("{}-shm", sqlite_str),
        format!("{}-journal", sqlite_str),
    ] {
        let bad_exp = run_cli(&[
            "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
            "--json", "export", "--output", &conflicting,
        ]);
        assert_eq!(
            bad_exp.status.code(),
            Some(2),
            "export over '{}' must fail with exit 2",
            conflicting
        );
        let err: Value = serde_json::from_slice(&bad_exp.stderr).unwrap();
        assert_eq!(err["error"], "invalid_arguments");
    }
    // SQLite store must remain intact and pass verify after refused overwrites!
    assert!(run_cli(&[
        "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
        "verify", "--all",
    ]).status.success());

    // 2. Export SQLite -> NDJSON file -> Import into FS backend -> verify --all
    let exp = run_cli(&[
        "--backend", "sqlite", "--store", sqlite_str, "--scope", "prod",
        "--json", "export", "--output", archive_str,
    ]);
    assert!(exp.status.success(), "stderr: {}", String::from_utf8_lossy(&exp.stderr));
    let exp_json: Value = serde_json::from_slice(&exp.stdout).unwrap();
    assert_eq!(exp_json["documents"], 2);
    assert_eq!(exp_json["manifests"], 3);

    let imp = run_cli(&[
        "--backend", "fs", "--store", fs_str,
        "--json", "import", "--input", archive_str,
    ]);
    assert!(imp.status.success(), "stderr: {}", String::from_utf8_lossy(&imp.stderr));
    let imp_json: Value = serde_json::from_slice(&imp.stdout).unwrap();
    assert_eq!(imp_json["source_scope_id"], "prod");
    assert_eq!(imp_json["target_scope_id"], "prod");
    assert_eq!(imp_json["manifests_inserted"], 3);
    assert_eq!(imp_json["manifests_skipped"], 0);

    // Export into active FS store directory MUST also be refused with exit 2!
    let nested_fs_out = fs_store.join("nested").join("bad.ndjson");
    let bad_fs_exp = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "--json", "export", "--output", nested_fs_out.to_str().unwrap(),
    ]);
    assert_eq!(bad_fs_exp.status.code(), Some(2));
    assert!(!nested_fs_out.exists());

    // Re-importing same archive is idempotent
    let imp2 = run_cli(&[
        "--backend", "fs", "--store", fs_str,
        "--json", "import", "--input", archive_str,
    ]);
    assert!(imp2.status.success());
    let imp2_json: Value = serde_json::from_slice(&imp2.stdout).unwrap();
    assert_eq!(imp2_json["manifests_inserted"], 0);
    assert_eq!(imp2_json["manifests_skipped"], 3);

    // Full verify on FS backend succeeds!
    let verify_fs = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "verify", "--all",
    ]);
    assert!(
        verify_fs.status.success(),
        "verify on FS after import failed: {}",
        String::from_utf8_lossy(&verify_fs.stderr)
    );

    // 3. Pipe export (stdout `-`) -> import (stdin `-`) with --target-scope into a fresh SQLite DB
    let pipe_exp = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "export", "--doc", "a.md", "--output", "-",
    ]);
    assert!(pipe_exp.status.success());
    let sqlite_pipe_db = dir.path().join("piped.db");
    let pipe_imp = run_cli_with_stdin(
        &[
            "--backend", "sqlite", "--store", sqlite_pipe_db.to_str().unwrap(),
            "--json", "import", "--input", "-", "--target-scope", "staging",
        ],
        &pipe_exp.stdout,
    );
    assert!(
        pipe_imp.status.success(),
        "pipe import failed: {}",
        String::from_utf8_lossy(&pipe_imp.stderr)
    );
    let pipe_json: Value = serde_json::from_slice(&pipe_imp.stdout).unwrap();
    assert_eq!(pipe_json["source_scope_id"], "prod");
    assert_eq!(pipe_json["target_scope_id"], "staging");
    assert_eq!(pipe_json["documents_imported"], 1);
    assert_eq!(pipe_json["manifests_inserted"], 2);

    assert!(run_cli(&[
        "--backend", "sqlite", "--store", sqlite_pipe_db.to_str().unwrap(), "--scope", "staging",
        "verify", "--all",
    ]).status.success());

    // 4. Tampered archive fails import with exit code 5 (integrity_error)
    let tampered_path = dir.path().join("tampered.ndjson");
    let raw_archive = std::fs::read_to_string(&archive_file).unwrap();
    std::fs::write(&tampered_path, raw_archive.replacen("unique-b-", "TAMPERED-", 1)).unwrap();
    let bad_imp = run_cli(&[
        "--backend", "sqlite", "--store", sqlite_pipe_db.to_str().unwrap(),
        "--json", "import", "--input", tampered_path.to_str().unwrap(),
    ]);
    assert_eq!(bad_imp.status.code(), Some(5));
    let bad_err: Value = serde_json::from_slice(&bad_imp.stderr).unwrap();
    assert_eq!(bad_err["error"], "integrity_error");

    // 5. `rm` defaults to dry-run preview without --execute; passing --execute deletes doc a.md!
    let rm_a_preview = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "--json", "rm", "a.md",
    ]);
    assert!(rm_a_preview.status.success());
    let rm_a_prev_json: Value = serde_json::from_slice(&rm_a_preview.stdout).unwrap();
    assert_eq!(rm_a_prev_json["dry_run"], true);
    assert_eq!(rm_a_prev_json["deleted_versions"], 2);
    // a.md still exists!
    assert!(run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "get", "a.md",
    ]).status.success());

    let rm_a = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "--json", "rm", "a.md", "--execute",
    ]);
    assert!(rm_a.status.success());
    let rm_a_json: Value = serde_json::from_slice(&rm_a.stdout).unwrap();
    assert_eq!(rm_a_json["dry_run"], false);
    assert_eq!(rm_a_json["deleted_versions"], 2);

    // `gc` defaults to dry-run AND default 5m min-age (protects freshly written orphans!).
    let gc_default = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "--json", "gc",
    ]);
    assert!(gc_default.status.success());
    let gc_def_json: Value = serde_json::from_slice(&gc_default.stdout).unwrap();
    assert_eq!(gc_def_json["dry_run"], true);
    assert_eq!(gc_def_json["reclaimed_chunks"], 0);

    // `gc --min-age 0s` without --execute previews 2 reclaimable chunks with zero side effects.
    let gc_dry = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "--json", "gc", "--min-age", "0s",
    ]);
    assert!(gc_dry.status.success());
    let gc_dry_json: Value = serde_json::from_slice(&gc_dry.stdout).unwrap();
    assert_eq!(gc_dry_json["dry_run"], true);
    assert_eq!(gc_dry_json["reclaimed_chunks"], 2); // unique_a1 + unique_a2

    // `gc --execute --min-age 0s` actually reclaims unique_a1 + unique_a2 while preserving shared!
    let gc_real = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "--json", "gc", "--execute", "--min-age", "0s",
    ]);
    assert!(gc_real.status.success());
    let gc_real_json: Value = serde_json::from_slice(&gc_real.stdout).unwrap();
    assert_eq!(gc_real_json["dry_run"], false);
    assert_eq!(gc_real_json["reclaimed_chunks"], 2);
    assert_eq!(gc_real_json["reachable_chunks"], 2); // shared + unique_b

    // b.md still reconstructs and verifies cleanly!
    let get_b = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "get", "b.md",
    ]);
    assert!(get_b.status.success());
    assert_eq!(String::from_utf8(get_b.stdout).unwrap(), doc_b_v1);

    // 6. rm --entire-scope defaults to dry-run preview; --execute wipes remaining docs & chunks
    let rm_scope_prev = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "--json", "rm", "--entire-scope",
    ]);
    assert!(rm_scope_prev.status.success());
    let rm_scope_prev_json: Value = serde_json::from_slice(&rm_scope_prev.stdout).unwrap();
    assert_eq!(rm_scope_prev_json["dry_run"], true);
    assert_eq!(rm_scope_prev_json["deleted_documents"], 1);
    assert!(run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "get", "b.md",
    ]).status.success());

    let rm_scope = run_cli(&[
        "--backend", "fs", "--store", fs_str, "--scope", "prod",
        "--json", "rm", "--entire-scope", "--execute",
    ]);
    assert!(rm_scope.status.success());
    let rm_scope_json: Value = serde_json::from_slice(&rm_scope.stdout).unwrap();
    assert_eq!(rm_scope_json["dry_run"], false);
    assert_eq!(rm_scope_json["deleted_documents"], 1);
    assert_eq!(rm_scope_json["deleted_chunks"], 2);

    // 7. Invalid CLI usage (rm without args, prune without policy, invalid --min-age, --dry-run + --execute) -> exit code 2
    for bad_args in [
        vec!["rm"],
        vec!["prune"],
        vec!["gc", "--min-age", "not-a-duration"],
        vec!["gc", "--dry-run", "--execute"],
        vec!["prune", "--retain-latest", "1", "--dry-run", "--execute"],
        vec!["rm", "a.md", "--dry-run", "--execute"],
    ] {
        let mut full = vec!["--backend", "fs", "--store", fs_str, "--scope", "prod", "--json"];
        full.extend(bad_args);
        let out = run_cli(&full);
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {:?}", full);
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "invalid_arguments");
        assert_eq!(err["code"], 2);
    }
}

#[test]
fn cli_cross_process_fs_gc_vs_put_reuse_and_sqlite_concurrent_import_vs_gc() {
    use std::time::{Duration, SystemTime};

    // --- Part 1: FS cross-process GC (with 1,200 old orphans & --min-age 5m) vs concurrent `put` reusing last orphan ---
    {
        let dir = TempDir::new().unwrap();
        let fs_root = dir.path().join("fs-xproc");
        let fs_str = fs_root.to_str().unwrap();
        let scope = "xproc-fs";

        let store = textcas_store::FsStore::open(&fs_root).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut last_body = String::new();
        let old_time = SystemTime::now() - Duration::from_secs(600);
        let scope_hash = textcas_core::hash_str(textcas_core::HashAlg::Sha256, scope);
        let chunks_root = fs_root.join("scopes").join(scope_hash.as_str()).join("chunks");

        rt.block_on(async {
            let mut payloads = Vec::with_capacity(1200);
            for i in 0..1200usize {
                let block = format!("orphan-{:05}-{}", i, "跨进程FS垃圾回收复用测试内容块。".repeat(12));
                let body = format!("{}\n", block);
                let bytes = body.as_bytes().to_vec();
                let hash = textcas_core::hash_bytes(textcas_core::HashAlg::Sha256, &bytes);
                payloads.push(textcas_core::ChunkPayload { hash, bytes });
                if i == 1199 {
                    last_body = body;
                }
            }
            use textcas_store::ChunkStore;
            store.put_chunks(scope, &payloads).await.unwrap();
        });

        // Backdate all 1,200 orphan chunks by 10 minutes so `--min-age 5m` will sweep them.
        for prefix in std::fs::read_dir(chunks_root).unwrap() {
            let prefix = prefix.unwrap();
            if !prefix.file_type().unwrap().is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(prefix.path()).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    let f = std::fs::OpenOptions::new()
                        .write(true)
                        .open(entry.path())
                        .unwrap();
                    f.set_modified(old_time).unwrap();
                }
            }
        }

        // Spawn Process A (`gc --execute --min-age 5m`) and Process B (`put` reusing last orphan) concurrently!
        let gc_child = Command::new(bin())
            .args([
                "--backend", "fs", "--store", fs_str, "--scope", scope,
                "--json", "gc", "--execute", "--min-age", "5m",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        // Give GC a tiny head start so it enters the sweep loop, then run `put` in Process B.
        std::thread::sleep(Duration::from_millis(5));
        let put_out = run_cli(&[
            "--backend", "fs", "--store", fs_str, "--scope", scope,
            "--json", "put", "reused-live.md", "--text", &last_body,
        ]);
        let gc_out = gc_child.wait_with_output().unwrap();

        assert!(
            gc_out.status.success(),
            "FS gc failed: {}",
            String::from_utf8_lossy(&gc_out.stderr)
        );
        assert!(
            put_out.status.success(),
            "FS put failed: {}",
            String::from_utf8_lossy(&put_out.stderr)
        );

        let verify = run_cli(&[
            "--backend", "fs", "--store", fs_str, "--scope", scope,
            "verify", "--all",
        ]);
        assert!(
            verify.status.success(),
            "FS verify after cross-process GC+put failed: {}",
            String::from_utf8_lossy(&verify.stderr)
        );
        let got = run_cli(&[
            "--backend", "fs", "--store", fs_str, "--scope", scope,
            "get", "reused-live.md",
        ]);
        assert!(got.status.success());
        assert_eq!(String::from_utf8(got.stdout).unwrap(), last_body);
    }

    // --- Part 2: SQLite cross-process large import (400 docs) vs concurrent zero-min-age GC loop ---
    {
        let dir = TempDir::new().unwrap();
        let src_db = dir.path().join("src-import.db");
        let dst_db = dir.path().join("dst-import.db");
        let archive = dir.path().join("bulk.ndjson");
        let scope = "bulk-import";

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let store = textcas_store::SqliteStore::open(&src_db).unwrap();
            let cas = textcas_store::TextCas::new(store.clone(), store);
            for i in 0..400usize {
                let body = format!(
                    "# Bulk Doc {:04}\n\n{}\n",
                    i,
                    format!("bulk-chunk-{:04}-", i).repeat(30)
                );
                cas.save_version(
                    scope,
                    &format!("doc-{:04}.md", i),
                    &body,
                    textcas_store::SaveOptions::default(),
                )
                .await
                .unwrap();
            }
            let mut file = std::fs::File::create(&archive).unwrap();
            cas.export_ndjson(scope, textcas_store::ExportOptions::default(), &mut file)
                .await
                .unwrap();
            // Initialize dst_db ahead of time so both processes open the existing WAL database.
            let _ = textcas_store::SqliteStore::open(&dst_db).unwrap();
        });

        let dst_str = dst_db.to_str().unwrap().to_string();
        let archive_str = archive.to_str().unwrap().to_string();

        let mut import_child = Command::new(bin())
            .args([
                "--backend", "sqlite", "--store", &dst_str,
                "--json", "import", "--input", &archive_str,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        // Concurrently hammer dst_db with zero-min-age GC processes while import is running!
        let mut gc_runs = 0usize;
        while import_child.try_wait().unwrap().is_none() && gc_runs < 15 {
            let gc_out = run_cli(&[
                "--backend", "sqlite", "--store", &dst_str, "--scope", scope,
                "--json", "gc", "--execute", "--min-age", "0s",
            ]);
            assert!(
                gc_out.status.success(),
                "concurrent SQLite gc failed: {}",
                String::from_utf8_lossy(&gc_out.stderr)
            );
            gc_runs += 1;
        }
        let import_out = import_child.wait_with_output().unwrap();
        assert!(
            import_out.status.success(),
            "SQLite import failed: {}",
            String::from_utf8_lossy(&import_out.stderr)
        );
        let imp_json: Value = serde_json::from_slice(&import_out.stdout).unwrap();
        assert_eq!(imp_json["documents_imported"], 400);
        assert_eq!(imp_json["manifests_inserted"], 400);

        let verify = run_cli(&[
            "--backend", "sqlite", "--store", &dst_str, "--scope", scope,
            "--json", "verify", "--all",
        ]);
        assert!(
            verify.status.success(),
            "SQLite verify --all after concurrent import+GC failed: {}",
            String::from_utf8_lossy(&verify.stderr)
        );
        let reports: Value = serde_json::from_slice(&verify.stdout).unwrap();
        assert_eq!(reports.as_array().unwrap().len(), 400);
    }
}

#[test]
fn compressed_chunk_read_and_reuse_errors() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("compressed.db");
    let invoke = |args: &[&str]| {
        let mut base = vec![
            "--backend",
            "sqlite",
            "--store",
            path.to_str().unwrap(),
            "--scope",
            "s",
            "--json",
        ];
        base.extend_from_slice(args);
        run_cli(&base)
    };
    let raw = "a".repeat(300);
    let save = ["save", "doc", "--text", &raw];
    assert!(invoke(&save).status.success());
    let conn = rusqlite::Connection::open(&path).unwrap();
    // TextCAS v1 envelope + a real level-3 zstd frame of 300 ASCII 'a' bytes.
    // Keep it independent of the decoder feature so both builds use identical bytes.
    let mut encoded=b"\xffTCZ\x01\x2c\x01\x00\x00\x28\xb5\x2f\xfd\x60\x2c\x00\x4d\x00\x00\x10\x61\x61\x01\x00\x27\x2a\xc0\x02".to_vec();
    let replace = |bytes: &[u8]| {
        assert_eq!(
            conn.execute("UPDATE chunks SET data=?1,size=length(?1)", [bytes])
                .unwrap(),
            1
        )
    };
    replace(&encoded);
    let get = ["get", "doc"];
    let assert_error = |args: &[&str], code: i32, kind: &str| {
        let out = invoke(args);
        assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], kind);
        assert_eq!(err["code"], code);
    };
    // Workspace builds can enable the dependency feature through feature unification.
    let decoded = invoke(&get).status.success();
    #[cfg(feature = "zstd")]
    assert!(decoded, "a zstd-enabled CLI must read the compressed chunk");
    if decoded {
        assert!(invoke(&["verify", "doc"]).status.success());
        encoded[9] ^= 1;
        replace(&encoded);
        for args in [&get[..], &["verify", "doc"], &save[..]] {
            assert_error(args, 5, "integrity_error");
        }
    } else {
        assert_error(&get, 1, "feature_disabled");
        assert_error(&save, 1, "feature_disabled");
    }
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM manifests", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}
