//! End-to-end integration tests for Stage 1 multi-project MCP slots
//! (`openspec/changes/add-mcp-multi-project-slots`).

use std::sync::Arc;
use std::time::Duration;

use atlas_mcp::McpServerConfig;
use atlas_mcp::tools::{ToolCallContext, ToolRouter};
use serde_json::{Value, json};

fn call_json(router: &ToolRouter, name: &str, args: Value) -> (Value, bool) {
    let res = router.call_tool(&ToolCallContext::empty(), name, &args);
    let is_error = res.is_error.unwrap_or(false);
    let text = res
        .content
        .into_iter()
        .next()
        .map(|b| match b {
            atlas_mcp::protocol::ContentBlock::Text { text } => text,
        })
        .unwrap_or_default();
    let parsed = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("expected JSON response for {name}, got '{text}': {e}"));
    (parsed, is_error)
}

fn write_repo_file(root: &std::path::Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

#[test]
fn concurrent_multi_project_queries_stay_isolated_and_preserve_default() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    write_repo_file(
        dir_a.path(),
        "src/alpha.rs",
        "pub fn alpha_only_entry() -> i32 { alpha_helper() }\nfn alpha_helper() -> i32 { 41 }\n",
    );
    write_repo_file(
        dir_b.path(),
        "src/beta.rs",
        "pub fn beta_only_entry() -> i32 { beta_helper() }\nfn beta_helper() -> i32 { 99 }\n",
    );
    let path_a = dir_a.path().canonicalize().unwrap();
    let path_b = dir_b.path().canonicalize().unwrap();
    let path_a_str = path_a.to_string_lossy().to_string();
    let path_b_str = path_b.to_string_lossy().to_string();

    let router = Arc::new(ToolRouter::new_unopened_with_config(McpServerConfig {
        max_open_projects: 4,
        sqlite_cache_mb: 8,
        sqlite_mmap_mb: 0,
        ..Default::default()
    }));

    // Open A as default active.
    let (open_a, err_a) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_a_str }),
    );
    assert!(!err_a, "{open_a}");
    assert_eq!(open_a["reused"], false);
    assert_eq!(open_a["open_slots"], 1);
    assert_eq!(open_a["default_active_project"], path_a_str);

    // Open B with activate=false -> default stays A.
    let (open_b, err_b) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_b_str, "activate": false }),
    );
    assert!(!err_b, "{open_b}");
    assert_eq!(open_b["reused"], false);
    assert_eq!(open_b["open_slots"], 2);
    assert_eq!(open_b["default_active_project"], path_a_str);

    // Re-open B -> reused=true.
    let (open_b2, err_b2) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_b_str, "activate": false }),
    );
    assert!(!err_b2, "{open_b2}");
    assert_eq!(open_b2["reused"], true);
    assert_eq!(open_b2["open_slots"], 2);

    // `project(action="list")` reports both slots and default=A.
    let (listed, list_err) = call_json(&router, "project", json!({ "action": "list" }));
    assert!(!list_err, "{listed}");
    assert_eq!(listed["open_slots"], 2);
    assert_eq!(listed["active_project"], path_a_str);

    // Concurrently search A and B across threads.
    let r1 = Arc::clone(&router);
    let pa = path_a_str.clone();
    let t1 = std::thread::spawn(move || {
        call_json(
            &r1,
            "search",
            json!({ "query": "alpha_only_entry", "scope": "src", "project_path": pa }),
        )
    });
    let r2 = Arc::clone(&router);
    let pb = path_b_str.clone();
    let t2 = std::thread::spawn(move || {
        call_json(
            &r2,
            "search",
            json!({ "query": "beta_only_entry", "scope": "src", "project_path": pb }),
        )
    });
    let (res_a, err_sa) = t1.join().unwrap();
    let (res_b, err_sb) = t2.join().unwrap();
    assert!(!err_sa, "{res_a}");
    assert!(!err_sb, "{res_b}");
    assert!(
        res_a["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "alpha_only_entry"),
        "project A should find alpha_only_entry: {res_a}"
    );
    assert!(
        res_b["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "beta_only_entry"),
        "project B should find beta_only_entry: {res_b}"
    );

    // Default call omitting project_path still hits A, NOT B.
    let (default_res, default_err) = call_json(
        &router,
        "search",
        json!({ "query": "beta_only_entry", "scope": "src" }),
    );
    assert!(!default_err, "{default_res}");
    assert!(
        default_res["results"].as_array().unwrap().is_empty(),
        "default project A must not see project B symbols: {default_res}"
    );
}

#[test]
fn unopened_and_lru_evicted_projects_return_structured_project_not_open() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_c = tempfile::tempdir().unwrap();
    write_repo_file(dir_a.path(), "src/a.rs", "pub fn fn_a() {}\n");
    write_repo_file(dir_b.path(), "src/b.rs", "pub fn fn_b() {}\n");
    write_repo_file(dir_c.path(), "src/c.rs", "pub fn fn_c() {}\n");
    let path_a = dir_a
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let path_b = dir_b
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let path_c = dir_c
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();

    let router = ToolRouter::new_unopened_with_config(McpServerConfig {
        max_open_projects: 2,
        ..Default::default()
    });

    // Status on unopened path returns isError=false with state=not_open and code=project_not_open.
    let (st, st_err) = call_json(
        &router,
        "project",
        json!({ "action": "status", "project_path": path_a }),
    );
    assert!(!st_err, "{st}");
    assert_eq!(st["state"], "not_open");
    assert_eq!(st["code"], "project_not_open");
    assert_eq!(st["open_required"], true);

    // Query on unopened path fails fast with project_not_open, retryable=false.
    let (err_body, is_err) = call_json(
        &router,
        "search",
        json!({ "query": "fn_a", "scope": "src", "project_path": path_a }),
    );
    assert!(is_err);
    assert_eq!(err_body["code"], "project_not_open");
    assert_eq!(err_body["retryable"], false);

    // Open A then B, touch B so A is LRU, then open C -> A evicted.
    let (_, e1) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_a }),
    );
    assert!(!e1);
    std::thread::sleep(Duration::from_millis(10));
    let (_, e2) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_b, "activate": false }),
    );
    assert!(!e2);
    let (open_c, e3) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_c, "activate": false }),
    );
    assert!(!e3, "{open_c}");
    assert_eq!(open_c["evicted_project"], path_a);
    assert_eq!(open_c["open_slots"], 2);

    // Querying evicted A must return project_not_open (never silently reopen).
    let (after_evict, is_err) = call_json(
        &router,
        "search",
        json!({ "query": "fn_a", "scope": "src", "project_path": path_a }),
    );
    assert!(is_err);
    assert_eq!(after_evict["code"], "project_not_open");
    assert_eq!(after_evict["retryable"], false);
}

#[test]
fn close_synchronously_releases_handles_so_directory_can_be_removed_immediately() {
    let parent = tempfile::tempdir().unwrap();
    let wt_dir = parent.path().join("wt-branch-1");
    std::fs::create_dir_all(&wt_dir).unwrap();
    write_repo_file(
        &wt_dir,
        "src/lib.rs",
        "pub fn worktree_target() -> i32 { 7 }\n",
    );
    let wt_path = wt_dir.canonicalize().unwrap().to_string_lossy().to_string();

    let router = ToolRouter::new_unopened_with_config(McpServerConfig {
        max_open_projects: 2,
        sqlite_cache_mb: 8,
        sqlite_mmap_mb: 0,
        ..Default::default()
    });

    let (opened, err) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": wt_path, "activate": false }),
    );
    assert!(!err, "{opened}");

    // Exercise graph + search so SQLite read pool, InventoryScanCache, and GraphSnapshot are warm.
    let (explored, err) = call_json(
        &router,
        "explore",
        json!({ "symbol": "worktree_target", "scope": "src", "project_path": wt_path }),
    );
    assert!(!err, "{explored}");

    // Synchronously close the slot.
    let (closed, err) = call_json(
        &router,
        "project",
        json!({ "action": "close", "project_path": wt_path, "drain_timeout_ms": 5000 }),
    );
    assert!(!err, "{closed}");
    assert_eq!(closed["ok"], true);
    assert_eq!(closed["closed_project"], wt_path);
    assert_eq!(closed["open_slots"], 0);

    // Immediately remove the entire worktree directory (including .atlas/atlas.db WAL).
    std::fs::remove_dir_all(&wt_dir).expect("worktree removal must succeed right after close");
    assert!(!wt_dir.exists());
}

#[test]
fn tasks_with_query_id_routes_to_owner_and_rejects_project_mismatch() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    write_repo_file(
        dir_a.path(),
        "src/alpha.rs",
        "pub fn alpha_task_sym() -> i32 { 1 }\n",
    );
    write_repo_file(
        dir_b.path(),
        "src/beta.rs",
        "pub fn beta_task_sym() -> i32 { 2 }\n",
    );
    let path_a = dir_a
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let path_b = dir_b
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();

    let router = ToolRouter::new_unopened_with_config(McpServerConfig {
        max_open_projects: 2,
        ..Default::default()
    });
    let (_, e1) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_a, "activate": true }),
    );
    assert!(!e1);
    let (_, e2) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_b, "activate": true }),
    );
    assert!(!e2);

    // Default active is now B; execute a search targeting A to emit a query_id owned by A.
    let (search_a, err_sa) = call_json(
        &router,
        "search",
        json!({ "query": "alpha_task_sym", "scope": "src", "project_path": path_a }),
    );
    assert!(!err_sa, "{search_a}");
    let qid = search_a["query_id"]
        .as_str()
        .expect("search emits query_id")
        .to_string();

    // `tasks(query_id=qid, project_path=B)` MUST reject with `project_mismatch`.
    let (mismatch, is_err) = call_json(
        &router,
        "tasks",
        json!({ "query_id": qid, "project_path": path_b }),
    );
    assert!(is_err, "{mismatch}");
    assert_eq!(mismatch["code"], "project_mismatch");
    assert_eq!(mismatch["retryable"], false);

    // `tasks(query_id=qid)` omitting project_path routes to owner A despite default being B.
    let (tasks_ok, is_err) = call_json(&router, "tasks", json!({ "query_id": qid }));
    assert!(!is_err, "{tasks_ok}");
    assert_eq!(tasks_ok["query"]["query_id"], qid);
    assert_eq!(tasks_ok["query"]["tool"], "search");
}

#[test]
fn shared_cas_cache_reuses_file_facts_across_worktrees_and_fails_open_on_corruption() {
    let cas_tmp = tempfile::tempdir().unwrap();
    let cas_dir = cas_tmp.path().join("shared-cas");
    let wt_a = tempfile::tempdir().unwrap();
    let wt_b = tempfile::tempdir().unwrap();
    let wt_c = tempfile::tempdir().unwrap();

    let shared_src = "pub fn shared_cas_entry() -> i32 { shared_cas_leaf() }\nfn shared_cas_leaf() -> i32 { 42 }\n";
    for wt in [&wt_a, &wt_b, &wt_c] {
        write_repo_file(wt.path(), "src/shared.rs", shared_src);
    }

    let path_a = wt_a
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let path_b = wt_b
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let path_c = wt_c
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();

    let router = ToolRouter::new_unopened_with_config(McpServerConfig {
        max_open_projects: 4,
        cas_dir: Some(cas_dir.clone()),
        cas_max_mb: 64,
        ..Default::default()
    });

    // Open worktree A and extract src/shared.rs -> populates CAS facts/.
    let (_, e1) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_a }),
    );
    assert!(!e1);
    let (exp_a, err_a) = call_json(
        &router,
        "explore",
        json!({ "symbol": "shared_cas_entry", "scope": "src", "project_path": path_a }),
    );
    assert!(!err_a, "{exp_a}");
    assert_eq!(exp_a["subject"]["name"], "shared_cas_entry", "{exp_a}");
    assert_eq!(
        exp_a["callEvidence"]["outgoing"]["examples"][0]["symbol"]["name"], "shared_cas_leaf",
        "{exp_a}"
    );
    assert!(
        !cas_dir.join("bloom").exists(),
        "TokenBloom disk CAS directory must not be created"
    );

    // Collect all `.v1.json` CAS entries created under `facts/`.
    let mut cas_files = Vec::new();
    for shard in std::fs::read_dir(cas_dir.join("facts")).unwrap().flatten() {
        if shard.path().is_dir() {
            for entry in std::fs::read_dir(shard.path()).unwrap().flatten() {
                if entry.path().extension().and_then(|e| e.to_str()) == Some("json") {
                    cas_files.push(entry.path());
                }
            }
        }
    }
    assert!(
        !cas_files.is_empty(),
        "expected FileFacts CAS entry after worktree A extraction"
    );

    // Open worktree B with identical file -> hits CAS and produces identical symbol facts.
    let (_, e2) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_b, "activate": false }),
    );
    assert!(!e2);
    let (exp_b, err_b) = call_json(
        &router,
        "explore",
        json!({ "symbol": "shared_cas_entry", "scope": "src", "project_path": path_b }),
    );
    assert!(!err_b, "{exp_b}");
    assert_eq!(exp_b["subject"]["name"], "shared_cas_entry", "{exp_b}");
    assert_eq!(
        exp_b["callEvidence"]["outgoing"]["examples"][0]["symbol"]["name"], "shared_cas_leaf",
        "{exp_b}"
    );

    // Corrupt every CAS JSON file -> worktree C must fail-open and extract cleanly.
    for path in &cas_files {
        std::fs::write(path, b"{truncated-corrupt-json").unwrap();
    }
    let (_, e3) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": path_c, "activate": false }),
    );
    assert!(!e3);
    let (exp_c, err_c) = call_json(
        &router,
        "explore",
        json!({ "symbol": "shared_cas_entry", "scope": "src", "project_path": path_c }),
    );
    assert!(!err_c, "{exp_c}");
    assert_eq!(exp_c["subject"]["name"], "shared_cas_entry", "{exp_c}");
    assert_eq!(
        exp_c["callEvidence"]["outgoing"]["examples"][0]["symbol"]["name"], "shared_cas_leaf",
        "{exp_c}"
    );
}

#[test]
fn refresh_updates_added_modified_deleted_files_cleans_fp_annotations_and_downgrades_full_cache() {
    let dir = tempfile::tempdir().unwrap();
    write_repo_file(
        dir.path(),
        "src/mod.c",
        "struct ops { void (*handler)(void); };\nvoid mod_v1(void) {}\n",
    );
    write_repo_file(dir.path(), "src/old.c", "void old_handler(void) {}\n");
    write_repo_file(
        dir.path(),
        "src/caller.c",
        "extern void old_handler(void);\nvoid call_old(void) { old_handler(); }\n",
    );
    let root = dir.path().canonicalize().unwrap();
    let root_str = root.to_string_lossy().to_string();

    // Run a full structural CLI index first so the DB has FullCache authority
    // (`indexed_pipeline_grade = structural` + `last_index_time`).
    {
        let atlas_dir = root.join(".atlas");
        std::fs::create_dir_all(&atlas_dir).unwrap();
        let store = Arc::new(atlas_engine::Store::open_db(&atlas_dir.join("atlas.db")).unwrap());
        store.init_schema().unwrap();
        let pipeline = atlas_engine::IndexPipeline::new(
            Arc::clone(&store),
            root.clone(),
            atlas_engine::IndexPipelineOptions::new(atlas_engine::ExtractionMode::Structural),
        );
        pipeline
            .run(&atlas_engine::NoopSink, &mut || false)
            .unwrap();

        // Add a non-cascading FK function_pointer_annotation referencing old_handler.
        let field_sym = store
            .find_symbols_by_name("handler")
            .unwrap()
            .into_iter()
            .next()
            .expect("ops.handler field indexed");
        let target_sym = store
            .find_symbols_by_name("old_handler")
            .unwrap()
            .into_iter()
            .next()
            .expect("old_handler indexed");
        store
            .upsert_fp_annotation(&atlas_engine::FpAnnotation {
                annotation_id: "fp_refresh_test".to_string(),
                source_symbol: field_sym.id,
                field_name: "handler".to_string(),
                target_symbol: target_sym.id,
                confidence: atlas_engine::Confidence::new(0.95),
            })
            .unwrap();
        assert!(
            store
                .get_metadata("indexed_pipeline_grade")
                .unwrap()
                .is_some()
        );
    }

    let router = ToolRouter::new_unopened_with_config(McpServerConfig {
        max_open_projects: 2,
        ..Default::default()
    });
    let (opened, err) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": root_str }),
    );
    assert!(!err, "{opened}");

    // Warm graph & search on FullCache before refresh.
    let (before_search, err) = call_json(
        &router,
        "search",
        json!({ "query": "old_handler", "scope": "src", "project_path": root_str }),
    );
    assert!(!err, "{before_search}");
    assert!(
        before_search["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "old_handler"),
        "pre-refresh search must see old_handler: {before_search}"
    );

    // Mutate disk: add src/new.c, modify src/mod.c, delete src/old.c.
    write_repo_file(&root, "src/new.c", "void brand_new_entry(void) {}\n");
    write_repo_file(&root, "src/mod.c", "void mod_v2_renamed(void) {}\n");
    std::fs::remove_file(root.join("src/old.c")).unwrap();

    // Run delta refresh.
    let (refreshed, err) = call_json(
        &router,
        "project",
        json!({
            "action": "refresh",
            "project_path": root_str,
            "changed_paths": ["src/new.c", "src/mod.c", "src/old.c"],
        }),
    );
    assert!(!err, "{refreshed}");
    assert_eq!(refreshed["ok"], true);
    assert_eq!(refreshed["added"], 1);
    assert_eq!(refreshed["modified"], 1);
    assert_eq!(refreshed["deleted"], 1);
    assert_eq!(refreshed["invalidated_annotations"], 1);
    assert_eq!(refreshed["graph_invalidated"], true);

    // Post-refresh queries MUST immediately see brand_new_entry and mod_v2_renamed,
    // and MUST NOT see deleted old_handler or stale mod_v1.
    let (new_res, err) = call_json(
        &router,
        "search",
        json!({ "query": "brand_new_entry", "scope": "src", "project_path": root_str }),
    );
    assert!(!err, "{new_res}");
    assert!(
        new_res["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "brand_new_entry"),
        "added file must be discoverable immediately after refresh: {new_res}"
    );

    let (mod_res, err) = call_json(
        &router,
        "search",
        json!({ "query": "mod_v2_renamed", "scope": "src", "project_path": root_str }),
    );
    assert!(!err, "{mod_res}");
    assert!(
        mod_res["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "mod_v2_renamed"),
        "modified file must reflect updated symbol: {mod_res}"
    );

    let (old_res, err) = call_json(
        &router,
        "search",
        json!({ "query": "old_handler", "scope": "src", "project_path": root_str }),
    );
    assert!(!err, "{old_res}");
    assert!(
        old_res["results"].as_array().unwrap().is_empty(),
        "deleted file symbol must no longer appear after refresh: {old_res}"
    );

    // Refreshing an unchanged file is a clean no-op with graph_invalidated=false.
    let (noop, err) = call_json(
        &router,
        "project",
        json!({
            "action": "refresh",
            "project_path": root_str,
            "changed_paths": ["src/new.c"],
        }),
    );
    assert!(!err, "{noop}");
    assert_eq!(noop["added"], 0);
    assert_eq!(noop["modified"], 0);
    assert_eq!(noop["deleted"], 0);
    assert_eq!(noop["unchanged"], 1);
    assert_eq!(noop["graph_invalidated"], false);
}

#[test]
fn refresh_rejects_traversal_absolute_oversized_and_symlink_escape_without_mutating_db() {
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("outside.rs");
    std::fs::write(&secret, "pub fn outside_secret() {}\n").unwrap();

    let dir = tempfile::tempdir().unwrap();
    write_repo_file(dir.path(), "src/safe.rs", "pub fn safe_fn() {}\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, dir.path().join("src/evil_link.rs")).unwrap();

    let root = dir.path().canonicalize().unwrap();
    let root_str = root.to_string_lossy().to_string();

    let router = ToolRouter::new_unopened_with_config(McpServerConfig::default());
    let (_, err) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": root_str }),
    );
    assert!(!err);

    // Reject traversal, absolute path, empty path, and symlink escape.
    for bad_paths in [
        vec!["../escape.rs".to_string()],
        vec!["/etc/passwd".to_string()],
        vec!["".to_string()],
        #[cfg(unix)]
        vec!["src/safe.rs".to_string(), "src/evil_link.rs".to_string()],
    ] {
        let (resp, is_err) = call_json(
            &router,
            "project",
            json!({
                "action": "refresh",
                "project_path": root_str,
                "changed_paths": bad_paths,
            }),
        );
        assert!(is_err, "bad changed_paths must be rejected: {resp}");
    }

    // Reject > 1000 unique paths.
    let too_many: Vec<String> = (0..1001).map(|i| format!("src/f{i}.rs")).collect();
    let (resp, is_err) = call_json(
        &router,
        "project",
        json!({
            "action": "refresh",
            "project_path": root_str,
            "changed_paths": too_many,
        }),
    );
    assert!(is_err, "over-1000 changed_paths must be rejected: {resp}");

    // Slot must remain Active and safe_fn still searchable.
    let (search_ok, err) = call_json(
        &router,
        "search",
        json!({ "query": "safe_fn", "scope": "src", "project_path": root_str }),
    );
    assert!(!err, "{search_ok}");
    assert!(
        search_ok["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "safe_fn"),
        "slot must remain healthy after rejected refresh: {search_ok}"
    );
}

#[test]
fn refresh_cli_indexed_noop_preserves_full_cache_edit_backfills_inventory_clears_trace_cache_and_handles_file_to_dir()
 {
    let dir = tempfile::tempdir().unwrap();
    write_repo_file(
        dir.path(),
        "src/mod.c",
        "int mod_trace_fn(int x) {\n    int v = x + 1; // OLD_MARKER_TEXT\n    return v;\n}\n",
    );
    write_repo_file(
        dir.path(),
        "src/caller.c",
        "int untouched_cli_symbol(void) { return 42; }\n",
    );
    write_repo_file(
        dir.path(),
        "src/to_become_dir.c",
        "void dir_replaced_sym(void) {}\n",
    );
    let root = dir.path().canonicalize().unwrap();
    let root_str = root.to_string_lossy().to_string();

    // Run a CLI full index so `files` is populated while `file_inventory` is empty.
    {
        let atlas_dir = root.join(".atlas");
        std::fs::create_dir_all(&atlas_dir).unwrap();
        let store = Arc::new(atlas_engine::Store::open_db(&atlas_dir.join("atlas.db")).unwrap());
        store.init_schema().unwrap();
        let pipeline = atlas_engine::IndexPipeline::new(
            Arc::clone(&store),
            root.clone(),
            atlas_engine::IndexPipelineOptions::new(atlas_engine::ExtractionMode::Full),
        );
        pipeline
            .run(&atlas_engine::NoopSink, &mut || false)
            .unwrap();
        assert_eq!(store.file_inventory_count().unwrap(), 0);
        assert_eq!(store.count_files().unwrap(), 3);
    }

    let router = ToolRouter::new_unopened_with_config(McpServerConfig::default());
    let (_, err) = call_json(
        &router,
        "project",
        json!({ "action": "open", "project_path": root_str }),
    );
    assert!(!err);

    // 1. P1-3b: No-op refresh on CLI-indexed untouched file MUST report unchanged=1,
    //    modified=0, graph_invalidated=false (preserving FullCache!).
    let (noop, err) = call_json(
        &router,
        "project",
        json!({
            "action": "refresh",
            "project_path": root_str,
            "changed_paths": ["src/caller.c"],
        }),
    );
    assert!(!err, "{noop}");
    assert_eq!(noop["unchanged"], 1, "{noop}");
    assert_eq!(noop["modified"], 0, "{noop}");
    assert_eq!(noop["graph_invalidated"], false, "{noop}");

    // 2. Warm TraceEngine.file_cache via `trace(kind="point")` on `mod_trace_fn`
    //    and confirm OLD_MARKER_TEXT is returned in the trace snippet.
    let (trace_before, err) = call_json(
        &router,
        "trace",
        json!({
            "kind": "point",
            "file_path": "src/mod.c",
            "line": 2,
            "column": 9,
            "project_path": root_str,
        }),
    );
    assert!(!err, "{trace_before}");
    assert!(
        trace_before.to_string().contains("OLD_MARKER_TEXT"),
        "pre-refresh trace should include OLD_MARKER_TEXT: {trace_before}"
    );

    // 3. Edit src/mod.c AND replace src/to_become_dir.c with a directory (NIT-5).
    write_repo_file(
        &root,
        "src/mod.c",
        "int mod_trace_fn(int x) {\n    int v = x + 2; // NEW_MARKER_TEXT\n    return v;\n}\n",
    );
    std::fs::remove_file(root.join("src/to_become_dir.c")).unwrap();
    std::fs::create_dir(root.join("src/to_become_dir.c")).unwrap();

    let (refreshed, err) = call_json(
        &router,
        "project",
        json!({
            "action": "refresh",
            "project_path": root_str,
            "changed_paths": ["src/mod.c", "src/to_become_dir.c"],
        }),
    );
    assert!(!err, "{refreshed}");
    assert_eq!(refreshed["modified"], 1, "{refreshed}");
    assert_eq!(refreshed["deleted"], 1, "{refreshed}");
    assert_eq!(refreshed["skipped"], 0, "{refreshed}");
    assert_eq!(refreshed["graph_invalidated"], true, "{refreshed}");

    // 4. P1-3a: Untouched CLI-indexed `src/caller.c` must remain discoverable in Focus mode
    //    after FullCache downgrade (Tier 0 backfills file_inventory).
    let (caller_search, err) = call_json(
        &router,
        "search",
        json!({ "query": "untouched_cli_symbol", "scope": "src", "project_path": root_str }),
    );
    assert!(!err, "{caller_search}");
    assert!(
        caller_search["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "untouched_cli_symbol"),
        "untouched CLI-indexed file must stay searchable after refresh downgrade: {caller_search}"
    );

    // 5. NIT-5: Symbol from file replaced by a directory must be removed.
    let (gone_search, err) = call_json(
        &router,
        "search",
        json!({ "query": "dir_replaced_sym", "scope": "src", "project_path": root_str }),
    );
    assert!(!err, "{gone_search}");
    assert!(
        gone_search["results"].as_array().unwrap().is_empty(),
        "file replaced by directory must have its stale symbols deleted: {gone_search}"
    );

    // 6. P1-5: TraceEngine.file_cache was cleared on refresh -> trace returns NEW_MARKER_TEXT.
    let (trace_after, err) = call_json(
        &router,
        "trace",
        json!({
            "kind": "point",
            "file_path": "src/mod.c",
            "line": 2,
            "column": 9,
            "project_path": root_str,
        }),
    );
    assert!(!err, "{trace_after}");
    let after_str = trace_after.to_string();
    assert!(
        after_str.contains("NEW_MARKER_TEXT") && !after_str.contains("OLD_MARKER_TEXT"),
        "post-refresh trace must serve fresh file snippets instead of cached OLD_MARKER_TEXT: {trace_after}"
    );
}

#[test]
fn new_empty_with_config_wires_cas_dir_into_initial_project() {
    let cas_tmp = tempfile::tempdir().unwrap();
    let cas_dir = cas_tmp.path().join("cas_init");
    let repo = tempfile::tempdir().unwrap();
    write_repo_file(
        repo.path(),
        "src/init_cas.rs",
        "pub fn init_cas_fn() -> i32 { 7 }\n",
    );
    let root = repo.path().canonicalize().unwrap();
    let atlas_dir = root.join(".atlas");
    std::fs::create_dir_all(&atlas_dir).unwrap();
    let store = Arc::new(atlas_engine::Store::open_db(&atlas_dir.join("atlas.db")).unwrap());
    store.init_schema().unwrap();

    let router = ToolRouter::new_empty_with_config(
        store,
        root.clone(),
        McpServerConfig {
            cas_dir: Some(cas_dir.clone()),
            ..Default::default()
        },
    );
    let (res, is_err) = call_json(
        &router,
        "explore",
        json!({ "symbol": "init_cas_fn", "scope": "src" }),
    );
    assert!(!is_err, "{res}");
    assert_eq!(res["subject"]["name"], "init_cas_fn", "{res}");
    assert!(
        cas_dir.join("facts").exists(),
        "initial project constructed via new_empty_with_config must write to configured cas_dir"
    );
}
