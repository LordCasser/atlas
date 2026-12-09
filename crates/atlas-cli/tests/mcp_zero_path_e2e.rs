//! End-to-end Zero-`PATH` MCP stdio test.
//!
//! Spawns the real `atlas mcp` binary with `PATH=""` so any attempt to launch
//! external CLI binaries (`rg`, `git`, `kill`) would fail immediately, and
//! executes a full cold-repository MCP JSON-RPC workflow:
//! `initialize` → `project(open)` → `search` → `symbol(detail)` →
//! `calls(outgoing)` → `calls(incoming)` → `explore` → `trace(point)` → `lifecycle`.

#![cfg(feature = "mcp")]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct McpStdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpStdioClient {
    fn spawn_zero_path() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_atlas"))
            .arg("mcp")
            .env("PATH", "")
            .env("ATLAS_STORE_REGISTRY", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn atlas mcp with PATH=''");

        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send_notification(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{msg}").expect("write notification");
        self.stdin.flush().expect("flush notification");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{msg}").expect("write request");
        self.stdin.flush().expect("flush request");

        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).expect("read response");
            assert!(n > 0, "atlas mcp closed stdout before answering id={id}");
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed: Value = serde_json::from_str(trimmed)
                .unwrap_or_else(|e| panic!("invalid JSON-RPC line `{trimmed}`: {e}"));
            if parsed.get("id").and_then(|v| v.as_u64()) == Some(id) {
                return parsed;
            }
        }
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> (Value, bool) {
        let resp = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        );
        assert!(
            resp.get("error").is_none(),
            "JSON-RPC error calling {name}: {resp}"
        );
        let result = &resp["result"];
        let is_error = result
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text = result["content"][0]["text"].as_str().unwrap_or("");
        let body: Value = serde_json::from_str(text).unwrap_or_else(|_| json!({ "raw": text }));
        (body, is_error)
    }
}

impl Drop for McpStdioClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_cold_repo_workflow_runs_with_empty_path() {
    let temp = tempfile::tempdir().expect("create temp repo");
    let root = temp.path();
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("create src");

    // Seed a cold repository with .gitignore + 35 C files (no .atlas directory).
    std::fs::write(root.join(".gitignore"), "ignored_dir/\n").expect("write .gitignore");
    std::fs::create_dir_all(root.join("ignored_dir")).expect("create ignored_dir");
    std::fs::write(
        root.join("ignored_dir/secret.c"),
        "int zero_path_target(int v) { return v; }\n",
    )
    .expect("write ignored file");

    for idx in 0..33 {
        std::fs::write(
            src.join(format!("pad_{idx:02}.c")),
            format!("int pad_fn_{idx}(int a) {{ return a + {idx}; }}\n"),
        )
        .expect("write pad file");
    }
    std::fs::write(
        src.join("core.h"),
        "#ifndef CORE_H\n#define CORE_H\nint zero_path_target(int v);\n#endif\n",
    )
    .expect("write core.h");
    std::fs::write(
        src.join("core.c"),
        r#"#include "core.h"
#include <stdlib.h>

static int inner_step(int x) {
    return x + 10;
}

int zero_path_target(int v) {
    void *ptr = malloc(32);
    if (!ptr) return -1;
    int out = inner_step(v);
    free(ptr);
    return out;
}
"#,
    )
    .expect("write core.c");
    std::fs::write(
        src.join("driver.c"),
        r#"#include "core.h"

int run_driver(int v) {
    return zero_path_target(v);
}
"#,
    )
    .expect("write driver.c");

    let mut client = McpStdioClient::spawn_zero_path();

    // 1. Handshake
    let init = client.request(
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "zero-path-e2e", "version": "1.0" }
        }),
    );
    assert!(init.get("result").is_some(), "initialize failed: {init}");
    client.send_notification("notifications/initialized", json!({}));

    // 2. project(open) on cold repo (no pre-built .atlas DB)
    let (open_body, open_err) = client.call_tool(
        "project",
        json!({
            "action": "open",
            "project_path": root.to_string_lossy()
        }),
    );
    assert!(!open_err, "project(open) failed under PATH='': {open_body}");

    // 3. Cold search respects .gitignore and completes on first call via TokenBloom/SIMD
    let (search_body, search_err) = client.call_tool(
        "search",
        json!({ "query": "zero_path_target", "scope": ".", "limit": 10 }),
    );
    assert!(!search_err, "search failed under PATH='': {search_body}");
    assert_eq!(
        search_body["coverage"]["state"], "complete",
        "{search_body}"
    );
    assert_eq!(
        search_body["total"], 1,
        "gitignored secret.c must be excluded and core.c found: {search_body}"
    );
    assert!(search_body["analysis"].get("retry_after_ms").is_none());

    // 4. symbol(detail) returns source without ticket
    let (detail_body, detail_err) = client.call_tool(
        "symbol",
        json!({
            "symbol": { "qualified_name": "zero_path_target", "file_path": "src/core.c" },
            "view": "detail",
            "includeCode": true
        }),
    );
    assert!(!detail_err, "symbol(detail) failed: {detail_body}");
    assert!(detail_body["analysis"].get("retry_after_ms").is_none());
    assert!(
        detail_body["source"]
            .as_str()
            .is_some_and(|s| s.contains("inner_step")),
        "missing source in detail: {detail_body}"
    );

    // 5. calls(outgoing) returns inner_step on first call
    let (out_body, out_err) = client.call_tool(
        "calls",
        json!({
            "symbol": { "qualified_name": "zero_path_target", "file_path": "src/core.c" },
            "direction": "outgoing"
        }),
    );
    assert!(!out_err, "calls(outgoing) failed: {out_body}");
    assert!(out_body["analysis"].get("retry_after_ms").is_none());
    assert!(
        out_body["callees"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|c| c["name"] == "inner_step")),
        "missing inner_step callee: {out_body}"
    );

    // 6. calls(incoming) discovers run_driver in src/driver.c with zero `rg`!
    let (in_body, in_err) = client.call_tool(
        "calls",
        json!({
            "symbol": { "qualified_name": "zero_path_target", "file_path": "src/core.c" },
            "direction": "incoming"
        }),
    );
    assert!(!in_err, "calls(incoming) failed: {in_body}");
    assert!(
        in_body["callers"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|c| c["name"] == "run_driver")),
        "missing run_driver caller: {in_body}"
    );

    // 7. explore returns dossier
    let (exp_body, exp_err) = client.call_tool(
        "explore",
        json!({
            "symbol": { "qualified_name": "zero_path_target", "file_path": "src/core.c" }
        }),
    );
    assert!(!exp_err, "explore failed: {exp_body}");
    assert!(exp_body.get("subject").is_some(), "{exp_body}");

    // 8. trace(point) succeeds without ticket
    let (trace_body, trace_err) = client.call_tool(
        "trace",
        json!({
            "kind": "point",
            "file_path": "src/core.c",
            "line": 10,
            "column": 15
        }),
    );
    assert!(!trace_err, "trace(point) failed: {trace_body}");
    assert!(trace_body["analysis"].get("retry_after_ms").is_none());

    // 9. lifecycle runs single-function foreground dataflow synchronously
    let (life_body, life_err) = client.call_tool(
        "lifecycle",
        json!({
            "symbol": { "qualified_name": "zero_path_target", "file_path": "src/core.c" },
            "field": "ptr"
        }),
    );
    assert!(!life_err, "lifecycle failed: {life_body}");
    assert!(life_body["analysis"].get("retry_after_ms").is_none());
}
