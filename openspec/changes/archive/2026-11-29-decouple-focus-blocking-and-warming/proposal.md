## Why

当前冷仓库查询存在四重控制面阻塞与冗余工作：
1. `FocusRuntime::prepare()` 将所有后台热区扩展作业一律放入 `FocusResult.pending_closure_ids`，导致 MCP 入口的 18 秒交互窗口扣留前台已经完备的单文件/单跳查询结果（如 `symbol(detail)`、`trace(point)`、`calls(outgoing)`、`lifecycle`、`branch_diff`），一旦后台同目录 100 文件扩展超时甚至丢弃有效结果只返回票据。
2. `FocusRuntime::locate_calls_seed` 盲目取 `candidates.first()` 将种子锁死到单个未排序命中文件（常为消费方而非定义方），且 `calls`/`explore`/`symbol` 在冷符号首次查找时连续触发两次 `prepare_focus_query_with_roots`，同时 `ClosureEngine` 在前台 `max_iterations=0` 时对同一批 `seed_files` 重复执行两次完全相同的 `resolve_for_closure_kinds`。
3. `FocusScheduler` 空闲线程每 `500ms` 睡眠轮询，MCP `settle_focus_response` 与 `wait_for_dataflow` 每 `50ms` 睡眠轮询，且 `ProjectWriteCoordinator` 的取消信号未接入后台 `LazyBudget`。

## What Changes

- 将 `FocusResult` 后台任务拆分为 **`blocking_closure_ids`**（决定本次查询终态与 `retry_after_ms`）与 **`warming_closure_ids`**（纯热区预热，仅更新后台缓存与图刷新队列，不阻塞当前响应）。
- `SemanticFunction`（`lifecycle`、`branch_diff`）在前台最小闭包内直接同步完成单函数 dataflow/CFG 物化；`symbol(detail)`、`trace(point)`、`calls(direction="outgoing")`（1 跳）前台闭包完备后立即返回终态。
- `locate_calls_seed` 对 Top-$K$ 候选执行轻量 `Manifest` 探针确认真定义文件后再锁定种子。
- 消除 MCP Handler 的双重 `prepare_focus_query_with_roots` 调用与 `ClosureEngine` 0 轮重复解析。
- 以 `Condvar` 替换 `FocusScheduler`、`JobTracker`、`settle_focus_response` 与 `wait_for_dataflow` 中的固定睡眠轮询，并将前台写抢占信号接入后台 `LazyBudget` 与 Bootstrap 让路检查点。

## Capabilities

### New Capabilities

- `focus-blocking-vs-warming`: 定义 Focus 查询阻塞工作与热区预热工作的分离契约、事件驱动唤醒、多候选探针定位与前景写抢占语义。

### Modified Capabilities

<!-- 无。 -->

## Impact

- 影响 `crates/atlas-engine/src/focus/{runtime,engine,scheduler,job_tracker,writer_coordinator,bootstrap}.rs`、`crates/atlas-engine/src/lazy_budget.rs`、`crates/atlas-mcp/src/tools/{mod,graph,search,graph/calls,graph/explore,graph/impact,graph/path}.rs`。
- 保持 MCP 15 工具名称、schema、三态终局规则（非终态不泄出临时结果）及 `handler_purity` allowlist ≤ 1 约束不变。
