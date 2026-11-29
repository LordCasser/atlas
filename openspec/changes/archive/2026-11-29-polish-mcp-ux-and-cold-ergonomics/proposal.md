# Change: 修复 MCP 用户体验缺陷与冷仓库文件交互一致性

## Why

在 64,405 文件的 Linux 7.1.0 内核实测与 `atlas-mcp` 全量代码审计中，发现 7 项直接影响 LLM Agent 与 MCP 客户端体验的真实缺陷：

1. **`explore` 推荐已废弃的 `atlas_*` 工具名与无效参数**：`dossier::builder` 与 `tool_schemas.rs` 仍输出 `atlas_calls`、`atlas_symbol`、`atlas_explore`（调用必报 `Unknown tool`），且对固定 1-hop 的 `incoming`/`outgoing` 推荐 `depth: 2`（触发警告）。
2. **`lifecycle` / `branch_diff` Schema 与 Handler 脱节**：两工具 Handler 均使用 `parse_symbol_input` 支持 `SymbolSelector` 对象，但 JSON Schema 仅声明 `type: "string"`，导致严格校验的 MCP 客户端在遇到同名符号歧义时陷入无法传入 `SymbolSelector` 的死循环。
3. **`search` 缺失 `symbol_ref` 且字段名不兼容**：歧义错误提示客户端使用搜索结果的 `symbol_ref`，但 `SearchHit` 从未输出该字段；`search`/`calls` 输出 `"file"` 而 `SymbolSelector` 仅认 `"file_path"`。
4. **`symbol(file_path, line)` 在冷仓库与多行函数内不可用**：冷文件因未写入 `files` 表直接报错；传入 `prepare_focus_query_with_roots(None, ...)` 为空操作；行列范围判定采用矩形判断导致多行函数体内任意 `column > end_column` 漏检；委派子 Handler 时丢失 `file_path`/`line` 引发多余歧义。
5. **`trace(point|variable)` 与 `file_dependencies` 无法直接访问冷仓库文件**：依赖 `Store::resolve_file_id` 仅查 `files` 表，冷文件在 Focus 物化前即报错 `"File not found"`。
6. **冷仓 `search` 跳过超大文件时的覆盖原因误导**：如 Linux 内核 39 个 4–24 MiB 自动生成 AMD 头文件被 4 MiB 扫描上限跳过时，响应仍误报“仅部分具备 structural facts”，且完全覆盖时仍附带噪音 warning。
7. **`JobRuntime::prune_expired_snapshots` 潜在时间减法 panic 与 `Investigation` 无界增长**：系统刚启动（uptime < 300s）时 `Instant::now() - Duration::from_secs(300)` 可能触发下溢 panic。

## What Changes

- `dossier/src/builder.rs` 与 `atlas-mcp/src/tools/tool_schemas.rs`：将推荐工具名和描述统一为 V1 冻结短名（`calls`/`symbol`/`explore`），去除 1-hop 推荐中的无效 `depth: 2`；为 `lifecycle.symbol` 和 `branch_diff.symbol` 启用 `symbol_param_schema` (`oneOf`)。
- `atlas-engine/src/symbol_selector.rs`、`atlas-mcp/src/tools/search.rs`、`atlas-mcp/src/tools/graph/calls.rs`：`SearchHit` 新增 1-based `symbol_ref`；`SymbolSelector.file_path` 支持 `#[serde(alias = "file")]`；统一 `calls` 候选边行号语义。
- `atlas-mcp/src/tools/search.rs`、`trace.rs`、`file_deps.rs`、`mod.rs`：统一冷文件解析路径（`files` → `file_inventory` → 校验后的项目内磁盘文件登记），修复 `symbol(file_path, line)` 的 Focus 触发、多行 `(line, column)` 包含判定和 `SymbolSelector` 委派，并容错接受 `"file"` 回退字段。
- `atlas-engine/src/focus/candidate_scanner.rs`、`scoped_search.rs`、`atlas-mcp/src/tools/search.rs`：统计 `oversized_skipped` 数量并输出准确的 `coverage.reason` / `gaps[].detail`；`SearchCoverage::Full` 时移除噪音 inventory warning。
- `atlas-mcp/src/tools/runtime/job_runtime.rs`、`query_snapshot.rs`：使用 `elapsed()` 替代 `Instant::now() - Duration`，为 `Investigation` 关联符号/文件集合增加有界上限（64）。

## Impact

- 保持 15 个 V1 冻结 MCP 工具名与顶层参数属性集 100% 不变（`schema_validation` 全通）。
- 不引入任何外部二进制依赖；不改变 `handler_purity` 守卫约束。
