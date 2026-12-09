# Atlas Trace Contract — v1

> **Status**: Current working-tree contract for MCP trace tool responses and
> Rust trace response serialization; not a CodeServer HTTP value-flow API.
> The current CLI does not expose a stdout `--json` trace command; `--log-format
> json` only controls diagnostic logs on stderr. Internal implementation may
> change; intentional contract changes update current producers and consumers together.
>
> Important: this contract describes provenance tracing and caller-path querying.
> It is not a vulnerability scanner contract and does not define vulnerability
> rules, findings, or automatic project-wide security propagation.

## Architecture

```
User Query
     │
     └─ MCP:  tools/call { "name": "trace", "arguments": { "kind": "point", ... } }
              │
              ▼
         TraceEngine
              │
              ├─ trace_point()    → TracePoint
              ├─ trace_variable() → VariableTracePath (= TracePath)
              └─ trace_callers()  → CallerPath (= CallerChain)
              │
              ▼
         TraceQueryResponse<T>
              │
              ▼
         JSON → AI Agent / Rust API consumer
```

All entry points return **the same envelope** — `TraceQueryResponse<T>` —
so consumers parse one shape regardless of which query was made.

---

## 1. TraceQueryResponse<T> — outer envelope

```json
{
  "ok": true,
  "kind": "trace_variable",
  "capability": { "language": "TypeScript", "capability_level": "dataflow_interproc", ... },
  "partial_result": false,
  "diagnostics": [],
  "result": { ... }
}
```

| Field | Type | Always present? | Semantics |
|-------|------|:---:|-----------|
| `ok` | `bool` | ✅ | Transport-level success. `false` only on system errors (I/O, DB corruption). |
| `kind` | `string` | ✅ | One of `"trace"` (unified; sub-kind in result). |
| `capability` | `LanguageCapabilityProfile\|null` | ✅ | The resolved language's capability profile. `null` when `ok=false`. |
| `partial_result` | `bool` | ✅ | `true` when result is incomplete. Inspect `diagnostics`. |
| `diagnostics` | `TraceDiagnostic[]` | ✅ | May be empty. Each entry has `level`, `message`, optional `code`. |
| `result` | `T\|null` | ✅ | The query result. `null` only when `ok=false`. May be `Some(T)` even when `partial_result=true` (result is present but was truncated). |

### Contract invariants

1. **All 6 fields are always present** in JSON — never omitted via `skip_serializing_if`.
2. `ok=true` + `partial_result=true` → **not an error**; query was processed but result may be incomplete due to truncation or capability limits.
   Inspect `diagnostics` for structured reason codes.
3. `ok=false` → **system error**; only possible result is `diagnostics[0].level = "error"`.
4. `capability` is present even in partial/error cases (may be `null` for errors).

MCP wrappers add the shared public analysis fields `query_id`, `analysis`,
`coverage_counts`, and `gaps` only for terminal trace responses. If a trace
request still has recoverable Focus work after the 18-second interactive
window, MCP withholds the entire six-field trace body and returns only the
shared in-progress ticket. Internal precision and capability-mask state must
not leak through a second wrapper contract.

---

## 2. TracePoint — trace_point result

```json
{
  "reference": { "id": "...", "text": "helper", "kind": "call", "range": {...}, "resolved": {...} },
  "resolved_symbol": { "id": "...", "name": "helper", "kind": "Function", ... },
  "data_node": { "id": "...", "name": "result", "kind": "local", ... },
  "incoming": [{ "node_id": "...", "name": "base", "kind": "local", ... }],
  "outgoing": [],
  "binding": { "id": "...", "name": "result", "kind": "let", ... },
  "binding_use": null,
  "scope": { "id": "...", "name": "compute", "kind": "Function", ... },
  "callsite": { "id": "...", "callee_range": {...}, "range": {...}, ... },
  "call_context": [],
  "file_id": "...",
  "line": 4, "column": 18,
  "capability": {...},
  "partial_result": false,
  "diagnostics": []
}
```

| Field | Source | Semantics |
|-------|--------|-----------|
| `reference` | extract step 9 | The reference (import/call/use) containing the query position. |
| `resolved_symbol` | ReferenceResolver | The definition the reference resolves to. |
| `data_node` | DataFlowBuilder | The data node whose range contains the position. |
| `incoming` | dataflow edges | Data nodes that flow INTO this point (predecessors). |
| `outgoing` | dataflow edges | Data nodes that flow OUT of this point (successors). |
| `binding` | extract bindings | The lexical binding definition at this position. |
| `binding_use` | extract binding_uses | A reference to a binding at this position. |
| `scope` | extract scopes | The enclosing scope (function, class, block). |
| `callsite` | extract callsites | If at a call expression, full callsite with callee range. |
| `call_context` | query/trace | Recorded callsite IDs, outermost to innermost; an empty list starts without a caller restriction. |
| `file_id`, `line`, `column` | query params | Echo of the user's query position. |

---

## 3. VariableTracePath (= TracePath) — trace_variable result

```json
{
  "source": { <TracePoint> },
  "steps": [ <TracePathStep>, ... ],
  "sink": { <TracePoint> },
  "confidence": 0.85,
  "nodes_visited": 12,
  "capability": {...},
  "partial_result": false,
  "diagnostics": []
}
```

- `source` — the farthest recorded endpoint the displayed path reached; not proof of the only or actual value origin.
- `sink` — the user-chosen query position.
- `steps[]` — ordered from origin → query point.

### TracePathStep

```json
{
  "index": 0,
  "from_node_id": "...",
  "to_node_id": "...",
  "edge_kind": "assign",
  "call_context": [],
  "description": "x assigned to y",
  "file_id": "...",
  "range": { "start_line": 4, ... }
}
```

`TracePathStep.call_context` applies at `from_node_id`; the following step (or
`sink`) carries the context at its target. Backward `ReturnToCall` enters a
recorded callsite, and `ArgToParam` returns through that same callsite. Other
callers are reported as excluded; missing boundary metadata remains a located
limit. This does not establish runtime dispatch, path feasibility, or aliasing.

The Rust `trace_data_node(node_id, max_depth, call_context)` operation continues
from an exact stored node. Pass the context from the previous endpoint or
diagnostic position; resetting it to `[]` starts an unrestricted query. Deferred
branch, cycle and depth diagnostics retain node IDs and contexts (at most 128
edge details per diagnostic, with a total and truncation flag). A position with
`call_context: null` has no established trace transition; it remains available
for source inspection and must not be treated as an empty context. Invalid
supplied contexts return a partial trace at the selected node, without silently
resetting the restriction. No new MCP input or CodeServer route is implied.

The trace displays one path. Alternative dependencies, extraction limitations,
unknown endpoints and budgets remain in both its diagnostics and the outer
response. The legacy depth-derived `confidence` is not a semantic accuracy score.

For recorded ordinary invocations, a `CallReturn` is the result consumed by an
initializer, return expression or another call argument. `ReturnToCall` targets
that result node; an argument's syntactic containment in a call does not prove
that it influences the returned value. `trace_call_result_unavailable` locates a
result without a recorded callee return source. The arguments remain separately
queryable with the entered call context. Constructor/unrecorded-call boundaries,
alias effects and control-dependent values are not complete.

Lazy extraction consumes existing structural callsites and shares the Full
result-boundary implementation. Full and lazy reuse require matching source and
dataflow producer versions, complete state, and no exceeded budget. Residual
nodes do not establish completeness; valid empty functions remain cacheable.
Lazy diagnostics are stored with the unit and merged with current file
diagnostics at visited source ranges, including on warm queries. A completed
computation can still have semantic limits.

Raw Rust trace calls do not materialize or refresh dependencies themselves;
their caller must ensure dataflow for the required functions first. This does
not add a CodeServer value-flow operation or authorize writes to Ready Artifacts.
Schema V6 requires rebuilding indexes created with previous releases.

---

## 4. CallerChain — trace_caller_path result

```json
{
  "root": { "id": "...", "name": "main", "kind": "Function", ... },
  "steps": [ <CallerChainStep>, ... ],
  "target": { "id": "...", "name": "helper", "kind": "Function", ... },
  "nodes_visited": 42,
  "max_depth_reached": 3
}
```

- `root` — the farthest caller found.
- `target` — the function the user queried.
- `steps[]` — ordered root → target.

### CallerChainStep

```json
{
  "index": 0,
  "caller": "<SymbolId hex>",
  "callee": "<SymbolId hex>",
  "edge_kind": "calls",
  "callsite": { "id": "...", "range": { ... }, "callee_range": { ... } },
  "file_id": "...",
  "range": { "start_line": 6, "start_column": 5, "end_line": 6, "end_column": 13 },
  "description": "main → helper"
}
```

### Single-chain semantics (locked)

The explorer returns the **single farthest** caller chain via BFS. It does NOT enumerate all possible paths.

---

## 4b. ForwardCallChain — trace_forward result

Shares the same shape as `CallerChain` but the BFS walks **forward** (caller → callee) rather than backward.

```json
{
  "root": { "id": "...", "name": "main", "kind": "Function", ... },
  "steps": [ <CallerChainStep>, ... ],
  "target": { "id": "...", "name": "processRequest", "kind": "Function", ... },
  "nodes_visited": 84,
  "max_depth_reached": 5
}
```

- `root` — the source function the user queried.
- `target` — the destination function reached.
- `steps[]` — ordered root → target (same `CallerChainStep` type as caller_path).
- `kind` in envelope: `"trace_forward"`.

---

## 5. Evidence

```json
{
  "file_path": "src/app.ts",
  "snippet": "    const msg = greet(\"World\");",
  "symbol_name": "greet"
}
```

---

## 6. TraceDiagnostic

```json
{
  "level": "warning",
  "message": "Dataflow not supported for this language",
  "code": "unsupported_language"
}
```

| `level` | `code` examples | Semantics |
|---------|----------------|-----------|
| `"info"` | — | Pure informational note. |
| `"warning"` | `no_data_node`, `no_trace_path`, `no_callers` | Query processed but no result. |
| `"warning"` | `unsupported_language` | Capability gate: language lacks dataflow or call_graph. |
| `"error"` | (any) | System failure; `ok=false`. Only here on genuine errors. |

---

## 7. Capability Model

Each language has a `LanguageCapabilityProfile` with `FeatureMatrix` for fine-grained per-feature capability checks. All 14 languages are at `DataflowInterproc` level.

### Capability gating

- `trace(kind="variable")`: gated on `local_dataflow.is_supported()`.
- `trace(kind="callers")`: gated on `call_graph.is_supported()`.
- `trace(kind="forward")`: gated on `call_graph.is_supported()`.
- `trace(kind="point")`: **always available**, regardless of capability.

Capability gating is not a substitute for refinement state. Pending lazy work
uses the MCP ticket and publishes no trace body. After tracked work terminates,
budget/capability limits may still produce a terminal trace `partial_result`
with diagnostics or a top-level terminal gap.

---

## 8. MCP Tool Contracts

A single unified `trace` tool replaces the four pre-v1.3.1 tools
(`trace_point`, `trace_variable`, `trace_caller_path`, `trace_forward`).
The `kind` parameter selects the trace mode.

| Kind | Purpose |
|------|---------|
| `"point"` | Resolve a code position to full context |
| `"variable"` | Walk backward through dataflow edges to find value origins |
| `"callers"` | Walk backward through call edges to find caller chain |
| `"forward"` | Walk forward through call edges (how does A reach B?) |

### tools/list returns:

```json
{
  "name": "trace",
  "description": "Source-level trace queries...",
  "inputSchema": {
    "type": "object",
    "properties": {
      "kind": {
        "type": "string",
        "oneOf": [
          { "const": "point" },
          { "const": "variable" },
          { "const": "forward" },
          { "const": "callers" }
        ],
        "description": "Trace kind. Defaults to 'point' when omitted."
      },
      "file_path": { "type": "string", "description": "File path relative to project root (e.g. 'src/foo.ts')." },
      "file_id": { "type": "string", "description": "File ID in hex (alternative to file_path)." },
      "line": { "type": "integer", "description": "1-based line number." },
      "column": { "type": "integer", "description": "1-based column number." },
      "symbol": { "description": "Qualified symbol name or SymbolSelector object (required for kind='callers'). See Symbol Selector in tool documentation for the structured format." },
      "from": { "description": "Source qualified symbol name or SymbolSelector object (required for kind='forward')." },
      "to": { "description": "Target qualified symbol name or SymbolSelector object (required for kind='forward')." },
      "max_depth": { "type": "integer", "description": "Maximum traversal depth (default varies by kind)." },
      "include_roots": { "type": "array", "items": { "type": "string" }, "description": "Optional request-scoped C/C++ include search roots." },
      "project_path": { "type": "string", "description": "Optional open project path for multi-project routing without changing the default active project." }
    },
    "required": []
  }
}
```

Runtime validation remains kind-specific: `point` and `variable` require a
file (`file_path` or `file_id`) plus `line` and `column`; `callers` requires
`symbol`; `forward` requires `from` and `to`. When `project_path` targets a
project that is not currently open in the MCP registry, the server returns a
structured JSON error (`code: "project_not_open"`, `isError: true`) without
implicitly opening it.

### The `trace` tool returns `CallToolResult`:

```json
{
  "content": [{
    "type": "text",
    "text": "<serialized TraceQueryResponse<T>>"
  }],
  "isError": false
}
```

- `isError` is derived from `TraceQueryResponse.ok`: `isError = !ok`.

---

## 9. What Is NOT in This Contract

- ❌ **Taint analysis** — Atlas does not include taint analysis.
- ❌ **Multi-path caller chain** — single farthest chain only.
- ❌ **Full compiler-grade type checking**.
- ❌ **CFG-based feasibility** — dataflow slicing is use-def chain based.
- ❌ **Indexing semantics** — incremental indexing/sync is not part of the trace JSON contract.

---

## 10. Usage Examples

> **Note:** Trace functionality is only available via MCP tools. There is no `atlas trace` CLI command.

### MCP (from AI agent)

```json
// Request
{ "method": "tools/call", "params": {
    "name": "trace",
    "arguments": { "kind": "variable", "file_path": "src/app.ts", "line": 4, "column": 18, "max_depth": 20 }
}}

// Response — always parse the envelope first, then check result
{ "content": [{"type": "text", "text": "{\"ok\":true,\"kind\":\"trace\",...}"}],
  "isError": false }
```

### Parsing pattern

```
1. Parse JSON
2. If analysis.retry_after_ms: consume only query_id/pending; resume later
3. If !ok: read diagnostics, handle error
4. If partial_result: read terminal diagnostics, treat result as best-effort
5. Otherwise: result is complete
```
