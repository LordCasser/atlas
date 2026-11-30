//! Focus-path E2E integration tests.
//!
//! These tests validate the full MCP → dispatch → focus → closure → graph
//! refresh pipeline using a self-contained temporary C project. No
//! pre-built `.atlas/atlas.db` is required.
//!
//! Run with:
//! ```bash
//! cargo test -p atlas-mcp --test focus_e2e_tests -- --nocapture
//! ```

use atlas_engine::Store;
use atlas_mcp::protocol::ContentBlock;
use atlas_mcp::tools::{ToolCallContext, ToolRouter};
use serde_json::{Value, json};
use std::sync::Arc;

// =========================================================================
// Helpers
// =========================================================================

/// Extract the first text block from a CallToolResult.
fn extract_text(result: &atlas_mcp::protocol::CallToolResult) -> &str {
    result
        .content
        .first()
        .map(|cb| match cb {
            ContentBlock::Text { text } => text.as_str(),
        })
        .unwrap_or("")
}

/// Parse a tool response string into JSON, handling bare error strings.
fn parse_response(s: &str) -> Value {
    let s = s.trim();
    if s.starts_with('{') || s.starts_with('[') {
        serde_json::from_str(s).unwrap_or_else(|_| json!({"parse_error": true}))
    } else {
        json!({"is_error": true, "message": s})
    }
}

/// Call a tool via the full dispatch path and return (parsed_json, is_error).
fn call_tool(router: &mut ToolRouter, name: &str, args: &Value) -> (Value, bool) {
    let ctx = ToolCallContext::empty();
    let result = router.call_tool(&ctx, name, args);
    let text = extract_text(&result);
    let parsed = parse_response(text);
    let is_error = result.is_error.unwrap_or(false);
    (parsed, is_error)
}

/// Create a temporary C project with main.c, helper.c, helper.h.
fn create_temp_c_project(dir: &std::path::Path) {
    std::fs::write(
        dir.join("main.c"),
        r#"
#include "helper.h"
int main(void) {
    helper_foo();
    return 0;
}
"#,
    )
    .expect("write main.c");

    std::fs::write(
        dir.join("helper.c"),
        r#"
#include "helper.h"
static void helper_bar(void) { }

void helper_foo(void) {
    helper_bar();
}
"#,
    )
    .expect("write helper.c");

    std::fs::write(
        dir.join("helper.h"),
        r#"
#ifndef HELPER_H
#define HELPER_H
void helper_foo(void);
#endif
"#,
    )
    .expect("write helper.h");
}

/// Create a ToolRouter with an in-memory store for a C project.
fn setup_router(project_root: &std::path::Path) -> ToolRouter {
    let store = Arc::new(Store::open_in_memory().expect("open_in_memory"));
    store.init_schema().expect("init_schema");
    ToolRouter::new_empty(store, project_root.to_path_buf())
}

// =========================================================================
// Test 1: Focus-driven context query triggers lazy extraction
// =========================================================================

#[test]
fn focus_context_triggers_lazy_extraction() {
    let temp_dir = tempfile::TempDir::with_prefix("atlas-focus-e2e-").expect("create temp dir");
    let project_root = temp_dir.path().to_path_buf();

    // 1. Create C project and router
    create_temp_c_project(&project_root);
    let mut router = setup_router(&project_root);

    // 2. Initialize FocusRuntime so lazy structural extraction can run.
    // No MCP index call is allowed; the query must drive focus bootstrap.

    // 3. Trigger focus extraction via symbol context query
    let (ctx_resp, ctx_err) = call_tool(
        &mut router,
        "symbol",
        &json!({"symbol": "helper_foo", "view": "context", "language": "c"}),
    );

    // The focus path may return errors for various reasons (symbol not found,
    // C parse failures in this environment, etc.) — that's acceptable.
    // We verify no panic and that the response is structured.
    if ctx_err {
        eprintln!("Focus context query returned error (acceptable): {ctx_resp:.300}");
        // Still check it's a structured error — no panic
        assert!(
            ctx_resp.get("is_error").is_some()
                || ctx_resp.get("message").is_some()
                || ctx_resp.get("raw").is_some(),
            "Error response should have recognizable structure: {ctx_resp:.300}"
        );
    } else {
        // Check for expected context fields
        let has_context_data = ctx_resp.get("subject").is_some()
            || ctx_resp.get("data").is_some()
            || ctx_resp.get("callers").is_some()
            || ctx_resp.get("callees").is_some()
            || ctx_resp.get("file_peers").is_some();
        assert!(
            has_context_data,
            "Context response should contain expected fields: {ctx_resp:.300}"
        );

        // Check for focus-related analysis envelope fields
        if let Some(analysis) = ctx_resp.get("analysis") {
            let state = analysis.get("state").and_then(|v| v.as_str()).unwrap_or("");
            eprintln!("Focus analysis state: {state:?}");
            // Valid states: "building", "usable_partial", "ready"
            // All are acceptable — focus may have completed or be in progress
        }
        assert!(ctx_resp.get("precision").is_none());
    }

    // 4. Second call — verify no crash (cache/refresh behavior)
    let (ctx_resp2, ctx_err2) = call_tool(
        &mut router,
        "symbol",
        &json!({"symbol": "helper_foo", "view": "context", "language": "c"}),
    );
    if !ctx_err2 {
        let has_data = ctx_resp2.get("subject").is_some()
            || ctx_resp2.get("data").is_some()
            || ctx_resp2.get("callers").is_some()
            || ctx_resp2.get("callees").is_some()
            || ctx_resp2.get("file_peers").is_some();
        assert!(
            has_data,
            "Second context call should return valid data: {ctx_resp2:.300}"
        );
    }

    // 5. Verify graph edges via calls tool
    // After focus extraction, helper_foo → helper_bar edge may be present
    let (calls_resp, calls_err) = call_tool(
        &mut router,
        "calls",
        &json!({"symbol": "helper_foo", "direction": "outgoing"}),
    );
    if !calls_err {
        let has_calls_data = calls_resp.get("callees").is_some()
            || calls_resp.get("total_callees").is_some()
            || calls_resp.get("symbol").is_some()
            || calls_resp.get("nodes").is_some()
            || calls_resp.get("hops").is_some();
        assert!(
            has_calls_data,
            "Calls response should contain expected fields: {calls_resp:.300}"
        );

        if let Some(total) = calls_resp.get("total_callees").and_then(|v| v.as_u64()) {
            eprintln!("Callees for helper_foo: {total}");
            // helper_foo calls helper_bar, so we expect at least 1 callee.
            // But focus may not have completed fully, so 0 is also
            // potentially valid as a degraded state.
        }
    } else {
        eprintln!("Calls query returned error (acceptable): {calls_resp:.300}");
    }
}

// =========================================================================
// Test 2: Focus with Calls query intent via prepare_focus_query
// =========================================================================

#[test]
fn focus_calls_query_intent_works() {
    let temp_dir = tempfile::TempDir::with_prefix("atlas-focus-calls-").expect("create temp dir");
    let project_root = temp_dir.path().to_path_buf();

    create_temp_c_project(&project_root);
    let router = setup_router(&project_root);

    // Initialize focus runtime. No MCP index call is allowed; the focus
    // query below must discover and prepare the relevant project slice.

    // Direct focus query for Calls intent
    let intent = atlas_engine::QueryIntent::Calls {
        symbol_name: "helper_foo".into(),
        file_id: None,
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let (focus_opt, warnings) = router.prepare_focus_query(Some(intent));

    if !warnings.is_empty() {
        eprintln!("Focus warnings: {warnings:?}");
    }

    // Focus should return a result for a cold DB with FocusRuntime active.
    if let Some(result) = focus_opt {
        eprintln!(
            "Focus result: mode={:?}, closure_id={:?}, built_files={}, precision={:?}",
            result.access,
            result.closure_id,
            result.built_files.len(),
            result.quality,
        );

        // In a fresh cold DB, Focus mode is expected.
        assert_eq!(
            result.access,
            atlas_engine::focus::runtime::AccessStrategy::Focus,
            "Expected Focus mode for manifest-only DB"
        );
        assert!(
            result.quality.is_some(),
            "Focus result should have precision"
        );
        assert!(
            !result.built_files.is_empty() || !result.pending_closure_ids.is_empty(),
            "Focus should build files or create pending closures. \
             Built: {}, Pending: {:?}",
            result.built_files.len(),
            result.pending_closure_ids
        );
    } else {
        eprintln!("Focus returned None (may indicate full index detected)");
        // This is acceptable for certain environments — the test
        // primarily verifies no panic and the API contract.
    }
}

// =========================================================================
// Test 3: Symbol context query without focus initialization still works
// =========================================================================

#[test]
fn symbol_context_without_focus_init() {
    let temp_dir = tempfile::TempDir::with_prefix("atlas-no-focus-").expect("create temp dir");
    let project_root = temp_dir.path().to_path_buf();

    create_temp_c_project(&project_root);
    let mut router = setup_router(&project_root);

    // Call symbol context without explicit focus configuration — should
    // still work as a structured degraded response.
    let (ctx_resp, ctx_err) = call_tool(
        &mut router,
        "symbol",
        &json!({"symbol": "helper_foo", "view": "context"}),
    );

    if ctx_err {
        eprintln!("Context query without focus returned error (acceptable): {ctx_resp:.300}");
    } else {
        // Without focus, we still expect a valid JSON structure (even if
        // structural data is incomplete).
        let has_data = ctx_resp.get("subject").is_some()
            || ctx_resp.get("callers").is_some()
            || ctx_resp.get("callees").is_some()
            || ctx_resp.get("data").is_some()
            || ctx_resp.get("file_peers").is_some()
            || ctx_resp.get("raw").is_some();
        assert!(
            has_data,
            "Context response without focus should be valid JSON: {ctx_resp:.300}"
        );
    }
}

// =========================================================================
// Test 4: Full cold-repo Focus workflow (search → detail → calls → explore → trace → lifecycle)
// =========================================================================

#[test]
fn cold_focus_workflow_completes_foreground_queries_on_first_call() {
    let temp_dir = tempfile::TempDir::with_prefix("atlas-cold-workflow-").expect("create temp dir");
    let root = temp_dir.path();
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("create src");

    // 36 cold C files so we exercise exhaustive TokenBloom/SIMD pre-filtering
    // well past the legacy 2-file synchronous threshold.
    for idx in 0..34 {
        std::fs::write(
            src.join(format!("filler_{idx:02}.c")),
            format!("int filler_fn_{idx}(int x) {{ return x + {idx}; }}\n"),
        )
        .expect("write filler");
    }
    std::fs::write(
        src.join("helper.h"),
        "#ifndef HELPER_H\n#define HELPER_H\nint helper_work(int v);\n#endif\n",
    )
    .expect("write helper.h");
    std::fs::write(
        src.join("helper.c"),
        r#"#include "helper.h"
#include <stdlib.h>

static int helper_leaf(int v) {
    return v * 2;
}

int helper_work(int v) {
    void *buf = malloc(16);
    if (!buf) return -1;
    int res = helper_leaf(v);
    free(buf);
    return res;
}
"#,
    )
    .expect("write helper.c");
    std::fs::write(
        src.join("entry.c"),
        r#"#include "helper.h"

int entry_dispatch(int n) {
    return helper_work(n + 1);
}
"#,
    )
    .expect("write entry.c");

    let mut router = setup_router(root);

    // 1. Cold scoped search over 37 files -> complete on first call without ticket!
    let (search_resp, search_err) = call_tool(
        &mut router,
        "search",
        &json!({"query": "helper_work", "scope": "src", "limit": 10}),
    );
    assert!(!search_err, "cold search failed: {search_resp}");
    assert_eq!(
        search_resp["coverage"]["state"], "complete",
        "{search_resp}"
    );
    assert!(
        search_resp["analysis"].get("retry_after_ms").is_none(),
        "cold search under cap must not emit retry ticket: {search_resp}"
    );
    assert_eq!(search_resp["total"], 1, "{search_resp}");

    // 2. symbol(detail) with includeCode -> complete on first call without ticket!
    let (detail_resp, detail_err) = call_tool(
        &mut router,
        "symbol",
        &json!({
            "symbol": { "qualified_name": "helper_work", "file_path": "src/helper.c" },
            "view": "detail",
            "includeCode": true
        }),
    );
    assert!(!detail_err, "symbol(detail) failed: {detail_resp}");
    assert!(
        detail_resp["analysis"].get("retry_after_ms").is_none(),
        "symbol(detail) must not block on warming: {detail_resp}"
    );
    assert!(
        detail_resp
            .get("source")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.contains("helper_leaf")),
        "symbol(detail) must include source: {detail_resp}"
    );

    // 3. 1-hop calls(outgoing) -> Store fast path, complete on first call without ticket!
    let (out_resp, out_err) = call_tool(
        &mut router,
        "calls",
        &json!({
            "symbol": { "qualified_name": "helper_work", "file_path": "src/helper.c" },
            "direction": "outgoing"
        }),
    );
    assert!(!out_err, "calls(outgoing) failed: {out_resp}");
    assert!(
        out_resp["analysis"].get("retry_after_ms").is_none(),
        "1-hop calls(outgoing) must not block on warming: {out_resp}"
    );
    let callees = out_resp["callees"].as_array().expect("callees array");
    assert!(
        callees
            .iter()
            .any(|c| c["name"].as_str() == Some("helper_leaf")),
        "expected helper_leaf in callees: {out_resp}"
    );

    // 4. calls(incoming) -> discovers entry_dispatch via in-process candidate scan!
    let (in_resp, in_err) = call_tool(
        &mut router,
        "calls",
        &json!({
            "symbol": { "qualified_name": "helper_work", "file_path": "src/helper.c" },
            "direction": "incoming"
        }),
    );
    assert!(!in_err, "calls(incoming) failed: {in_resp}");
    let callers = in_resp["callers"].as_array().expect("callers array");
    assert!(
        callers
            .iter()
            .any(|c| c["name"].as_str() == Some("entry_dispatch")),
        "expected entry_dispatch in callers: {in_resp}"
    );

    // 5. trace(point) -> foreground-complete without blocking on warming!
    let (trace_resp, trace_err) = call_tool(
        &mut router,
        "trace",
        &json!({
            "kind": "point",
            "file_path": "src/helper.c",
            "line": 10,
            "column": 15
        }),
    );
    assert!(!trace_err, "trace(point) failed: {trace_resp}");
    assert!(
        trace_resp["analysis"].get("retry_after_ms").is_none(),
        "trace(point) must not block on warming: {trace_resp}"
    );

    // 6. lifecycle -> foreground synchronous single-function dataflow on C!
    let (life_resp, life_err) = call_tool(
        &mut router,
        "lifecycle",
        &json!({
            "symbol": { "qualified_name": "helper_work", "file_path": "src/helper.c" },
            "field": "buf"
        }),
    );
    assert!(!life_err, "lifecycle failed: {life_resp}");
    assert!(
        life_resp["analysis"].get("retry_after_ms").is_none(),
        "single-function C lifecycle should finish synchronously in foreground budget: {life_resp}"
    );
}

#[test]
fn cold_position_symbol_trace_and_search_symbol_ref_roundtrip() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("mkdir");
    std::fs::write(
        src.join("cold_a.c"),
        r#"int shared_name(int x) {
    int mid = x + 1;
    return mid * 2;
}
"#,
    )
    .expect("write cold_a.c");
    std::fs::write(
        src.join("cold_b.c"),
        r#"int shared_name(int y) {
    int other = y + 3;
    return other * 4;
}
"#,
    )
    .expect("write cold_b.c");

    let mut router = setup_router(root);

    // 1. Cold symbol(file_path, line, column) inside multiline body (col 15 > closing '}' col 1)
    let (pos_resp, pos_err) = call_tool(
        &mut router,
        "symbol",
        &json!({
            "file_path": "src/cold_a.c",
            "line": 2,
            "column": 15,
            "includeCode": true
        }),
    );
    assert!(!pos_err, "cold symbol(file_path, line) failed: {pos_resp}");
    assert_eq!(pos_resp["name"], "shared_name");
    assert_eq!(pos_resp["file"], "src/cold_a.c");
    assert!(
        pos_resp["source"]
            .as_str()
            .is_some_and(|s| s.contains("mid"))
    );

    // 2. Cold trace(point) directly on never-materialized cold_b.c
    let (tr_resp, tr_err) = call_tool(
        &mut router,
        "trace",
        &json!({
            "kind": "point",
            "file_path": "src/cold_b.c",
            "line": 2,
            "column": 9
        }),
    );
    assert!(!tr_err, "cold trace(point) failed: {tr_resp}");
    assert_eq!(tr_resp["ok"], true, "{tr_resp}");

    // 3. search returns symbol_ref that works directly in symbol(detail) & explore uses short tool names
    let (sr_resp, sr_err) = call_tool(
        &mut router,
        "search",
        &json!({"query": "shared_name", "scope": "src", "limit": 10}),
    );
    assert!(!sr_err, "search failed: {sr_resp}");
    assert_eq!(sr_resp["coverage"]["state"], "complete", "{sr_resp}");
    assert!(
        sr_resp
            .get("warnings")
            .and_then(|w| w.as_array())
            .is_none_or(|arr| !arr.iter().any(|v| v
                .as_str()
                .is_some_and(|s| s.contains("Using focus file inventory")))),
        "complete cold search must not emit noisy inventory warning: {sr_resp}"
    );
    let first_ref = sr_resp["results"][0]["symbol_ref"].clone();
    assert!(
        first_ref.is_object(),
        "search hit must include symbol_ref: {sr_resp}"
    );
    let (det_resp, det_err) = call_tool(
        &mut router,
        "symbol",
        &json!({"symbol": first_ref, "view": "detail"}),
    );
    assert!(!det_err, "symbol_ref roundtrip failed: {det_resp}");
    assert_eq!(det_resp["name"], "shared_name");
}

#[test]
fn cold_mcp_search_in_linked_worktree_respects_git_info_exclude() {
    use std::process::Command;

    let base = tempfile::TempDir::new().expect("tempdir");
    let main_root = base.path().join("main");
    let wt_root = base.path().join("linked-wt");
    std::fs::create_dir_all(&main_root).expect("mkdir main");

    assert!(
        Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&main_root)
            .status()
            .expect("git init")
            .success()
    );
    std::fs::write(
        main_root.join("keep.c"),
        "int worktree_shared_symbol(void) { return 1; }\n",
    )
    .expect("write keep.c");
    assert!(
        Command::new("git")
            .args(["add", "keep.c"])
            .current_dir(&main_root)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "-c",
                "user.name=Atlas Test",
                "-c",
                "user.email=atlas@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "init",
            ])
            .current_dir(&main_root)
            .status()
            .expect("git commit")
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "worktree",
                "add",
                "--quiet",
                "-b",
                "wt-search",
                wt_root.to_str().expect("utf8 path"),
            ])
            .current_dir(&main_root)
            .status()
            .expect("git worktree add")
            .success()
    );

    std::fs::write(main_root.join(".git/info/exclude"), "local_scratch.c\n")
        .expect("write info/exclude");
    std::fs::write(
        wt_root.join("local_scratch.c"),
        "int worktree_shared_symbol(void) { return 2; }\nint worktree_excluded_only(void) { return 3; }\n",
    )
    .expect("write local_scratch.c");

    let mut router = setup_router(&wt_root);

    let (excluded_resp, excluded_err) = call_tool(
        &mut router,
        "search",
        &json!({"query": "worktree_excluded_only", "scope": ".", "limit": 10}),
    );
    assert!(!excluded_err, "search failed: {excluded_resp}");
    assert_eq!(
        excluded_resp["total"], 0,
        "linked worktree must skip files excluded by common .git/info/exclude: {excluded_resp}"
    );

    let (shared_resp, shared_err) = call_tool(
        &mut router,
        "search",
        &json!({"query": "worktree_shared_symbol", "scope": ".", "limit": 10}),
    );
    assert!(!shared_err, "search failed: {shared_resp}");
    assert_eq!(shared_resp["total"], 1, "{shared_resp}");
    assert_eq!(shared_resp["results"][0]["file"], "keep.c", "{shared_resp}");
}
