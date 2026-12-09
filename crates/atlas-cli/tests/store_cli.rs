//! End-to-end CLI tests for `~/.atlas-store` global DB registration, disk-usage
//! reporting (`atlas store list|stats`), stale pruning (`atlas store prune`),
//! and safe cleanup (`atlas store clean`).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn atlas_binary() -> &'static str {
    env!("CARGO_BIN_EXE_atlas")
}

fn run_atlas_with_registry(registry: &Path, args: &[&str]) -> Output {
    Command::new(atlas_binary())
        .env("ATLAS_STORE_REGISTRY", registry)
        .args(args)
        .output()
        .expect("atlas process must start")
}

#[test]
fn cli_index_records_into_atlas_store_and_store_subcommands_inspect_prune_and_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = tmp.path().join(".atlas-store");

    let repo_a = tmp.path().join("repo_a");
    let repo_b = tmp.path().join("repo_b");
    fs::create_dir_all(repo_a.join("src")).unwrap();
    fs::create_dir_all(repo_b.join("src")).unwrap();
    fs::write(repo_a.join("src/a.rs"), "pub fn alpha() -> i32 { 1 }\n").unwrap();
    fs::write(repo_b.join("src/b.rs"), "pub fn beta() -> i32 { 2 }\n").unwrap();

    // 1. Index both projects -> both databases must be recorded in the registry.
    for repo in [&repo_a, &repo_b] {
        let out = run_atlas_with_registry(
            &registry,
            &[
                "index",
                "--project",
                repo.to_str().unwrap(),
                "--analysis",
                "manifest",
            ],
        );
        assert!(
            out.status.success(),
            "atlas index failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        registry.is_file(),
        "atlas index must create ~/.atlas-store registry file"
    );

    // 2. `atlas store` (default list) and `atlas store stats` report both DBs.
    let list_out = run_atlas_with_registry(&registry, &["store"]);
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_stdout.contains("2 total (2 present, 0 missing)"),
        "{list_stdout}"
    );
    assert!(list_stdout.contains("repo_a"), "{list_stdout}");
    assert!(list_stdout.contains("repo_b"), "{list_stdout}");

    let stats_out = run_atlas_with_registry(&registry, &["store", "stats"]);
    assert!(stats_out.status.success());
    let stats_stdout = String::from_utf8_lossy(&stats_out.stdout);
    assert!(
        stats_stdout.contains("Atlas Store Disk Usage"),
        "{stats_stdout}"
    );
    assert!(
        stats_stdout.contains("2 total (2 present, 0 missing)"),
        "{stats_stdout}"
    );

    // 3. `atlas store clean` without selector must fail safely without deleting DBs.
    let no_selector = run_atlas_with_registry(&registry, &["store", "clean"]);
    assert!(!no_selector.status.success());
    assert!(repo_a.join(".atlas/atlas.db").is_file());
    assert!(repo_b.join(".atlas/atlas.db").is_file());

    // 4. `atlas store clean --project repo_a --dry-run` previews without deleting.
    let dry_out = run_atlas_with_registry(
        &registry,
        &[
            "store",
            "clean",
            "--project",
            repo_a.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert!(dry_out.status.success());
    let dry_stdout = String::from_utf8_lossy(&dry_out.stdout);
    assert!(
        dry_stdout.contains("Would remove DBs:      1"),
        "{dry_stdout}"
    );
    assert!(repo_a.join(".atlas/atlas.db").is_file());

    // 5. Real `atlas store clean --project repo_a` deletes repo_a DB and keeps repo_b.
    let clean_a = run_atlas_with_registry(
        &registry,
        &["store", "clean", "--project", repo_a.to_str().unwrap()],
    );
    assert!(clean_a.status.success());
    assert!(!repo_a.join(".atlas/atlas.db").exists());
    assert!(
        repo_a.join("src/a.rs").is_file(),
        "source files must stay untouched"
    );
    assert!(repo_b.join(".atlas/atlas.db").is_file());

    // 6. Externally delete repo_b -> `atlas store prune` removes stale entry.
    fs::remove_dir_all(&repo_b).unwrap();
    let prune_out = run_atlas_with_registry(&registry, &["store", "prune"]);
    assert!(prune_out.status.success());
    let prune_stdout = String::from_utf8_lossy(&prune_out.stdout);
    assert!(
        prune_stdout.contains("Pruned stale:  1 DB(s)"),
        "{prune_stdout}"
    );

    let final_stats = run_atlas_with_registry(&registry, &["store", "stats"]);
    assert!(final_stats.status.success());
    let final_stdout = String::from_utf8_lossy(&final_stats.stdout);
    assert!(
        final_stdout.contains("0 total (0 present, 0 missing)"),
        "{final_stdout}"
    );
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_open_and_cas_dir_record_into_atlas_store_and_clean_include_cas_removes_both() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let tmp = tempfile::tempdir().unwrap();
    let registry = tmp.path().join(".atlas-store");
    let cas_dir = tmp.path().join("shared_cas");
    let repo = tmp.path().join("mcp_repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn mcp_recorded() -> i32 { 9 }\n",
    )
    .unwrap();

    let mut child = Command::new(atlas_binary())
        .env("ATLAS_STORE_REGISTRY", &registry)
        .args(["mcp", "--cas-dir", cas_dir.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn atlas mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    fn send_and_read(
        stdin: &mut std::process::ChildStdin,
        stdout: &mut BufReader<std::process::ChildStdout>,
        msg: serde_json::Value,
    ) -> serde_json::Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("valid JSON-RPC response")
    }

    let _init = send_and_read(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "store_cli_test", "version": "0.1.0" }
            }
        }),
    );
    writeln!(
        stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let open_resp = send_and_read(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "project",
                "arguments": {
                    "action": "open",
                    "project_path": repo.to_str().unwrap()
                }
            }
        }),
    );
    assert_eq!(open_resp["result"]["isError"], false, "{open_resp}");

    // Close cleanly before exiting MCP so SQLite handles drop.
    let close_resp = send_and_read(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "project",
                "arguments": {
                    "action": "close",
                    "project_path": repo.to_str().unwrap()
                }
            }
        }),
    );
    assert_eq!(close_resp["result"]["isError"], false, "{close_resp}");
    drop(stdin);
    let _ = child.wait();

    let list_out = run_atlas_with_registry(&registry, &["store", "list"]);
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_stdout.contains("1 total (1 present, 0 missing)"),
        "{list_stdout}"
    );
    assert!(
        list_stdout.contains("CAS caches:      1 total (1 present)"),
        "{list_stdout}"
    );

    let clean_out =
        run_atlas_with_registry(&registry, &["store", "clean", "--all", "--include-cas"]);
    assert!(clean_out.status.success());
    let clean_stdout = String::from_utf8_lossy(&clean_out.stdout);
    assert!(
        clean_stdout.contains("Removed DBs:      1"),
        "{clean_stdout}"
    );
    assert!(
        clean_stdout.contains("Removed CAS dirs: 1"),
        "{clean_stdout}"
    );
    assert!(!repo.join(".atlas/atlas.db").exists());
    assert!(!cas_dir.exists());
}
