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

    // 9. Scope isolation via CLI: team-b cannot see team-a's document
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
