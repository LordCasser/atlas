## Context

`docs/architecture.md` §10.4 明确规定：分析类工具响应只有在后台工作会改变**本次查询**的结果质量或可用性时才应标记非终态（`retry_after_ms`）。但当前 `FocusRuntime::prepare()` 将所有后台热区扩展（包括 `SymbolDetail` / `TracePoint` 的同目录 100 文件预热、`Calls(outgoing)` 的下一跳预热）统一塞入 `pending_closure_ids`，致使 `settle_focus_response` 扣留前台已完备结果。同时，`SemanticFunction` 明明是函数内 depth-0 分析，却绕道后台 `FocusScheduler` 线程并承受 500ms 唤醒延迟。

## Goals / Non-Goals

**Goals:**

- 严格区分查询阻塞型作业（`blocking_closure_ids`）与热区预热型作业（`warming_closure_ids`）。
- 单文件/单跳可完备查询（`SymbolDetail`、`TracePoint`、`Calls(outgoing, 1-hop)`、`SemanticFunction`）在前台即可直接返回终态结果，不再进入 18 秒扣留循环。
- 消除冷符号首次查询中的双重 `prepare`、0 轮双重解析、单候选坍缩以及固定 `sleep(500ms/50ms)` 轮询。
- 打通前台抢占信号到后台 `LazyBudget` 与 Bootstrap，保证前台不与后台互相饿死。

**Non-Goals:**

- 不改变 `Calls(incoming | both)`、`Explore`、`Context`、`Path`、`Impact`、`TraceVariable` 等跨文件/多跳查询的严格终态保证（它们在冷仓库下仍通过 `blocking_closure_ids` 收敛后才发布结果）。
- 不修改 MCP 工具 JSON Schema 或引入新的公开响应字段。

## Decisions

### 1. `FocusResult` 双轨字段设计

- 保留 `pending_closure_ids` 仅用于真正阻塞当前响应的作业（语义等价于 `blocking_closure_ids`），新增 `warming_closure_ids: Vec<String>` 存放推测性热区预热作业 ID。
- `FocusResult::pending_work_count_and_eta_ms()` 仅检查 `pending_closure_ids`（阻塞集）与 `pending_extraction_job_ids`，不把 `warming_closure_ids` 计入 `retry_after_ms`。
- `FocusResult::materialized_files()` 与 `JobTracker::take_refresh_files()` 仍覆盖 `warming_closure_ids` 的完成产出，保证后续查询的图快照可见预热成果。
- 后台 `warming` 作业失败记录日志并标记 tracker，但不把已完备的前台响应降级为 `status=failed`。

### 2. 前台可完备查询路由

- `SymbolDetail` / `TracePoint` / `Calls { direction: Some("outgoing"), depth: None }`：前台 0 轮已完成种子 `Structural` + 直接 import（含 depth 2 穿透 barrel 重导出）的 `ResolutionSymbols` + scoped resolution + 边构建；后续扩展任务全部归入 `warming_closure_ids`。
- `SemanticFunction`（`lifecycle` / `branch_diff`）：在 `prepare()` 前台拿到 seed 文件与目标 callable 后，直接同步执行 `engine.build_dataflow_for_closure(..., max_depth=0, ...)`（受剩余前台交互预算保护）；成功则 `pending_closure_ids` 为空直接返回终态，仅预算不足或并发 `AlreadyBuilding` 时转入 `blocking`。

### 3. Manifest 探针多候选种子定位

- `FocusRuntime::locate_calls_seed` 当无显式 `symbol_id`/`file_id` 时，从进程内扫描器获取按定义得分排序的 Top-$K$（$K=5$）候选文件，并行或快速执行 `ExtractionMode::Manifest` 探测（仅写入或检查顶层符号），定位真正定义该符号的文件作为精确种子，彻底避免锁死在消费方文件。

### 4. 事件驱动唤醒与抢占取消

- `FocusScheduler` 使用 `Arc<(Mutex<SchedulerQueueState>, Condvar)>` 替代 500ms 轮询；入队与停机即时唤醒工作线程。
- `JobTracker` 内置 `Condvar`，提供 `wait_for_jobs(&[String], Instant)`，在 `mark_done` / `mark_failed` 时 `notify_all()`，让 `settle_focus_response` 与 `wait_for_dataflow` 在完成的同一毫秒唤醒重放。
- `LazyBudget` 支持绑定共享 `Arc<AtomicBool>` 外部抢占标志；前台 `prepare()` 期间激活抢占 guard，自动通知正在执行的低优先级后台任务在下一个检查点协作退让（退出前保留已提交文件，未完任务可重新排队或自然终止）。

## Risks / Trade-offs

- [`calls(direction="outgoing")` 遇到嵌套 barrel 重导出] → 将 `Calls(outgoing)` 前台 `ImportNeighborhood` 深度从 1 提升至 2（均只抽轻量 `ResolutionSymbols`），确保跨 barrel 的 1 跳被调符号在前台即可解析成边。
- [前台 `SemanticFunction` 遇到万行超大 C 文件] → 共享同一 18s 交互预算检查点，超时则平滑转入后台 `blocking_closure_ids` 走现有 Ticket + `resume_query` 流程。
