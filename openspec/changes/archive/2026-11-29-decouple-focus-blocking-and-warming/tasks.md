## 1. 阻塞与预热作业解耦

- [x] 1.1 在 `FocusResult` 区分阻塞型 `pending_closure_ids` 与非阻塞 `warming_closure_ids`，按 `QueryIntent` 路由 `SymbolDetail`、`TracePoint`、`Calls(outgoing, 1-hop)` 后台扩展进入 `warming`
- [x] 1.2 为 `SemanticFunction`（`lifecycle`/`branch_diff`）实现前台同步单函数 dataflow/CFG 物化，超预算时回退 `blocking`
- [x] 1.3 升级 `FocusRuntime::locate_calls_seed` 使用 Top-$K$ 轻量 `Manifest` 探针确认定义文件，避免单候选坍缩至消费方文件

## 2. 消除双重 `prepare` 与双重解析

- [x] 2.1 修复 `ClosureEngine::build_closure` 在 `max_iterations == 0` 或无新增文件时重复执行两次 `resolve_for_closure_kinds` 的问题
- [x] 2.2 重构 `ToolRouter::resolve_graph_symbol_with_focus_retry` 及 `calls`/`explore`/`impact`/`path`/`symbol(detail)` handler，复用首次 `prepare_focus_query_with_roots` 结果避免连续两次 Focus 准备

## 3. 事件驱动唤醒与前景抢占

- [x] 3.1 为 `FocusScheduler` 与 `JobTracker` 引入 `Condvar` 事件唤醒，替换 `background_worker_loop`（500ms）、`settle_focus_response`（50ms）与 `wait_for_dataflow`（50ms）的固定睡眠轮询
- [x] 3.2 将 `ProjectWriteCoordinator` 抢占信号接入后台 `LazyBudget` 与 `BootstrapManager` 让路检查点

## 4. 验证

- [x] 4.1 为 `blocking`/`warming` 路由、Manifest 探针种子定位、0 轮单次解析及 `Condvar` 唤醒编写单元测试
- [x] 4.2 运行 `atlas-engine` 与 `atlas-mcp` 回归测试（含 `handler_purity`、`focus_e2e_tests`、`handler_regression`）确认通过
