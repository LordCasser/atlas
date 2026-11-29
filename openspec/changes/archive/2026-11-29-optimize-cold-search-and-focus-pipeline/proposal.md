## Why

在冷仓库上执行目录级 `search` 或多文件 Focus 闭包物化时，当前流水线存在四个主要吞吐瓶颈：
1. `ScopedSearchService` 对超过 2 个冷文件的目录即截断为 `partial` 并触发 `SameDirectory` 100 文件扩散，即使实际命中候选只有 1~3 个文件，导致冷目录搜索频繁退化为多轮后台任务与长时间等待。
2. Focus 闭包物化在单线程循环中逐文件 tree-sitter 提取并逐文件开启独立事务写入 SQLite，且对从未索引过的冷文件仍执行 4 条跨表失效子查询；同时 `has_structural_layer` 每次检查都会 `canonicalize` 项目根并对单行类型声明重读磁盘。
3. 多轮闭包扩展时，`ClosureEngine` 每轮都把整个 `closure.files` 从零重新解析，并为每个文件重复构建 `ResolutionContext`。
4. `FocusGraphBuilder::build_for_closure` 对每条解析边分别执行 3 次独立 SQLite 查询（$3N$ 往返），`expand_callgraph` 与 `expand_types` 也存在重复逐条查询。

## What Changes

- **冷 `ScopedSearch` 完备快路径**：
  - `seed_file_inventory_from_scope` 切换为子树定向元数据发现 + 单事务批量 `insert_file_inventory_batch`。
  - 对非 `@Decorator` 且非空 `term` 的冷查询，利用完备 `file_inventory` + 进程内 `TokenBloom`/SIMD 零漏报预筛得到精确候选集 $M$；当目录发现完整且 $|M| \le 32$ 时，使用 Rayon 并行提取 $M$ 的符号定义层并单事务落盘，直接返回 `SearchCoverage::Full`（`complete`）。
  - 仅当 $|M| > 32$、`@Decorator` 或空词大范围冷目录时才回退为受控延迟批次提取，并在 `enqueue_file_focus_warm` 中移除无界 `SameDirectory` 100 文件扩散。
- **Focus 多核并行批量物化与冷文件免失效写入**：
  - `LazyStructuralService` 与 `ClosureEngine` 对同轮 `new_files` / `dependencies` 使用 Rayon 并行提取，并统一通过 `Store::replace_file_facts_batch_with_invalidation` 与新增 `upsert_resolution_symbols_batch` 单事务落盘。
  - `Store::replace_file_facts_tx` 检测冷文件首次写入时跳过 4 条跨表失效子查询。
  - 缓存 `canonical_project_root`，并在 Schema V6 Fresh 行上避免因单行合法类型声明而重读磁盘源文件。
- **Semi-Naive 增量闭包解析与集合化建边**：
  - `resolve_for_closure_kinds` 支持跨迭代复用 per-file `ResolutionContext` 并跳过已由高置信策略（S1–S5）稳定解析的存量引用。
  - `FocusGraphBuilder::build_for_closure` 改为单条 SQL JOIN 批量读取闭包解析边输入；合并 `expand_callgraph` / `expand_types` 的冗余查询。

## Capabilities

### New Capabilities

- `focus-batch-materialization-and-resolution`: 定义 Focus 闭包多核并行批量物化、冷文件免失效落盘、Semi-Naive 增量解析与集合化建边的性能与等价契约。

### Modified Capabilities

- `mcp-focus-search-convergence`: 允许冷非 `@Decorator` scoped search 在完备 `file_inventory` + 进程内零漏报预筛 + 同步符号层提取满足预算时直接证明 `coverage.state: "complete"`，同时在超预算或 `@Decorator` 延迟路径完整保留单次竞态重读收敛与既有控制面契约。

## Impact

- 影响 `crates/atlas-engine/src/scoped_search.rs`、`crates/atlas-engine/src/focus/{runtime,engine,focus_graph_builder,materialize/structural}.rs`、`crates/atlas-engine/crates/resolution/src/lib.rs`、`crates/atlas-engine/crates/db/src/store/{mod,reference_resolutions}.rs`、`crates/atlas-mcp/src/tools/search.rs` 及 `crates/atlas-mcp/tests/handler_regression.rs`。
- 保持 MCP 15 工具目录、请求/响应 schema、Focus 与 Full Index 符号/解析边语义等价以及 `handler_purity` 不变。
