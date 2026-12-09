## Context

Atlas 1.7.2 的 `AtlasMcpService` 已通过 `tokio::task::spawn_blocking` + `blocking_gate` 支持多线程分发，且 `ActiveProject` 已完整封装单项目全部运行时状态。经独立架构对抗审查，多项目演进除需替换单槽位 `ProjectSlot` 与收缩 SQLite/图快照内存外，还必须从设计层根除 4 类高危并发与资源问题：

1. `blocking_gate` 排队与 `ProjectLease`/`drain_cvar` 若获取顺序倒置会直接 AB-BA 死锁；
2. 任何绕过 `ProjectLease` 的强 `Arc<ActiveProject>`（如 `open` 返回裸 Arc、`ProjectLease::detached` 静默回退、MCP Task 跨 `sleep`/MRTR 长期持租）都会导致 `close` 返回 `ok: true` 后 SQLite 句柄与后台线程仍未释放；
3. 在全局 `ProjectRegistry` 互斥锁内执行 SQLite I/O 或获取槽位子锁会引发跨项目级联阻塞与锁序反转；
4. `GraphState` 后台重建线程缺少 `JoinHandle` 和 `epoch` 隔离，软回收不复位 `LazyRefreshQueue::rebuild_in_progress` 会永久锁死后续图重建。

## Goals / Non-Goals

**Goals:**
- 单 `atlas mcp` 进程在硬上限内并发承载多个独立项目/worktree，按请求级 `project_path` 零串台路由且无锁序死锁。
- 严格保证 `project(action="close")` 同步排空并释放最后一个 `Arc<ActiveProject>` / `Arc<Store>`（全部后台线程 join、全部 SQLite 连接关闭、Linux `malloc_trim(0)`）后才返回 `ok: true`。
- 提供可预测的 RSS 上限：可配置单库 SQLite cache/mmap 预算、事务化 LRU 淘汰（打开失败回滚不误逐正常槽位）、带 `epoch` 的空闲图快照/扫描缓存软回收。
- 100% 保持单项目客户端、TUI 与现有 15 工具名向后兼容。

**Non-Goals:**
- 不在查询工具命中未打开项目时隐式自动 `open`，由调用方捕获 `project_not_open` 显式重开。
- 不修改 CLI `atlas index` / `atlas sync` 的默认 SQLite 缓存预算（保持 64 MiB + 256 MiB mmap）。
- 不引入新的外部 Cargo 依赖（Linux glibc `malloc_trim(0)` 通过外部符号调用）。

## Decisions

### 1. 严格单向并发门控与控制面隔离（根除 P0-1）

- **单向获取序不变式**：`semaphore permit → spawn_blocking → ProjectLease`。**严禁**在 `acquire_owned().await` 之前获取任何 `ProjectLease` 或持有强 `Arc<ActiveProject>`。
- **双信号量隔离**：
  - `blocking_gate`（容量 `--max-concurrent-calls`，默认 `4`）：服务所有业务查询与分析工具；
  - `control_gate`（容量 `max(2, max_concurrent_calls.min(4))`，与业务门控隔离）：服务 `project(open|close|list)`（及 Stage 2 `refresh`），确保业务慢查询占满 `blocking_gate` 时控制面 `close`/`list`/`open` 永不死锁，同时限制控制面 `spawn_blocking` 并发有界。
- **MRTR 删除确认与 MCP Query Task 无门前占租、无长期强引用（根除 P0-2）**：
  - `PendingOverlayDeleteConfirmation` 仅保存 `(project_root: PathBuf, project_weak: Weak<ActiveProject>)`；确认兑现时先放行至 `spawn_blocking`，进入门后再按 `project_root` 申请 `ProjectLease` 并验证 `Weak::ptr_eq`，项目已关闭或更换实例则干净拒绝；
  - `QueryTaskRun` 仅保存 `(query_id, project_root, Weak<ActiveProject>, Arc<ProjectRegistry>)`，在 `tokio::time::sleep` 与 MRTR `request_input` 期间**不持有** `ProjectLease` 或强 `Arc<ActiveProject>`；每轮 poll 进入 `spawn_blocking` 后瞬时申请 `acquire_lease_for_resume` 并校验 `Weak::ptr_eq`，若项目已关闭则立即优雅结束 Task，绝不卡死 `close` 300 秒；
  - 彻底删除生产路径中 `ProjectLease::detached` 的静默回退逻辑；槽位处于 `Closing` 时禁止派生新 Query Task。

### 2. `ProjectRegistry` 零锁内 I/O 与原子化 LRU/关闭状态机（根除 P0-2 / P0-3 / P1-1 / P1-3）

- **纯内存锁不变式**：持有 `ProjectRegistry.state` 互斥锁期间**严禁**执行任何 SQLite I/O 或获取 `JobRuntime`/`FocusRuntime`/`GraphState` 等子锁，只做 O(1) 内存状态迁移。
  - 在 `ActiveProject` / `FocusRuntime` 维护无锁 `Arc<AtomicUsize>` `active_background_jobs` 供 `pick_lru_victim` 与 `list_slots` 直接读取；
  - `query_owners` 在 `ToolRouter::store_snapshot` 释放 `query_snapshots` 锁后登记（彻底移除锁内扫描 `query_snapshots` 与响应 JSON 二次反序列化）。
- **槽位状态机 `SlotState`**：`Active` | `Evicting` | `Closing`（Stage 2 扩展 `Refreshing`）。
- **无误驱逐的并发 `open`**：
  1. 若目标路径已在 `slots`：
     - `Active` → 复用（`reused: true`），按 `activate`（默认 `true`）决定是否更新 `default_active`；
     - `Closing` / `Evicting` → 快速失败返回 `code: "project_busy", retryable: true`。
  2. 若目标路径已在 `opening_paths`：在 `drain_cvar` 上有限等待首个 `open` 结束（超时返回 `project_busy`），结束后复查复用。
  3. 若 `slots.len() + opening_paths.len() >= max_open_projects`：
     - 选出候选空闲 LRU 槽位（`state == Active && in_flight == 0`，优先 `active_background_jobs == 0`），**先标记为 `SlotState::Evicting`（暂不移出也不 drop）**；若无可选槽位，立刻返回 `code: "project_slots_busy", retryable: true`（载荷同时报告 `open_slots`、`opening_slots`、`max_slots`）。
  4. 加入 `opening_paths`，释放注册表锁，在锁外打开 `Store`、初始化 schema、构造 `ActiveProject` 并**在对外发布前调用 `ensure_focus_started()`**（防止 `open` 返回裸 `Arc` 后被并发 `close` 穿透）。
  5. 重新加锁提交：
     - 若打开成功：将新槽位插入 `slots`，移出 `Evicting` 受害者并清理其 `raw_aliases`/`query_owners`/`default_active`，移除 `opening_paths`，`notify_all()`，**在锁外同步 drop 受害者 `ActiveProject` 并 `trim_process_heap()`**；返回纯元数据（不暴露裸 `Arc`）。
     - 若打开失败：将 `Evicting` 受害者**回滚恢复为 `Active`**，移除 `opening_paths`，`notify_all()`，健康老槽位零受损。
- **同步排空 `close(project_path?, drain_timeout_ms=5000)`**：
  1. 通过 `resolve_open_key` 解析目标路径（先 `canonicalize()`，失败则查 `raw_aliases`，再失败则对**最长已存在祖先目录 canonicalize + 拼接剩余段**，彻底解决 macOS `/var` → `/private/var` 目录先删后关的槽位泄漏）。
  2. 若命中 `opening_paths` → 返回 `project_busy`（`retryable: true`）；若不在 `slots` → 返回 `project_not_open`（`retryable: false`）；若已是 `Closing`/`Evicting` → 返回 `project_busy`（`retryable: true`）。
  3. 置 `state = Closing`，在 `drain_cvar` 等待 `in_flight == 0`（上限 `drain_timeout_ms.clamp(0, 60_000)`，默认 `5000` ms）；超时则恢复 `Active` 并返回 `project_busy`（`retryable: true`）。
  4. `in_flight == 0` 时从 `slots` 移除并清理 `raw_aliases` / `query_owners` / `default_active`（不隐式跳转默认槽位），释放注册表锁，取 `weak_store = Arc::downgrade(&project.store)` 后**同步 `drop(project)`**，校验 `weak_store.upgrade().is_none()`（若非空记 `tracing::error!`），执行 `trim_process_heap()`，最后才返回 `ok: true`。
- **`replace_default` 容量守卫**：单测/内部迁移路径遵循同样的 `max_open_projects` 上限检查，不绕过容量约束。

### 3. `StoreOpenOptions`、`GraphState` Epoch 与后台取消闭合（根除 P0-4 / P1-4）

- **`db::StoreOpenOptions`**：`write_cache_kib`（默认 `65536`）、`read_cache_total_kib`（默认 `65536`）、`mmap_bytes`（默认 `268_435_456`）；`LazyReadPool` 与 `BulkWriteGuard::drop` 均忠实复用该实例配置；`Store` 提供 `open_options()`、`evict_inventory_scan_cache()`、`shrink_memory()`。MCP 默认 `sqlite_cache_mb = 16`、`sqlite_mmap_mb = 64`。
- **`GraphState` Epoch + `LazyRefreshQueue::reset()`**：
  - `GraphState` 新增 `epoch: AtomicU64`、`shutdown: Arc<AtomicBool>`、`rebuild_handle: Mutex<Option<JoinHandle<()>>>`；`pending_graph_rebuild` 存 `Option<(u64, Arc<GraphEngine>)>`。
  - 重建线程捕获 `spawn_epoch`，完成前校验 `spawn_epoch == epoch && !shutdown`，不匹配则丢弃结果并调用 `queue.mark_rebuild_finished()`；`try_apply_or_spawn_rebuild` 应用前同样校验 `epoch`。
  - `evict_in_memory_snapshot(&self, queue: &LazyRefreshQueue)` 递增 `epoch`、清空 `search`/`context`/`pending_graph_rebuild`/`last_graph_signature`、置 `graph_initialized = false` 并调用 `queue.reset()`（重置 `pending_file_ids` / `rebuild_needed` / `rebuild_in_progress`）。
  - `Drop for GraphState` 置 `shutdown = true`、递增 `epoch` 并 `join()` `rebuild_handle`。
- **后台线程并行快速停止**：
  - `FocusRuntime::drop` 入口同时触发 `self.bootstrap.cancel()` 和 `self.stop_background()`，再 `join()` `bg_handle`；
  - `FocusScheduler::process_detached_job` 向 `build_dataflow_for_sync` 透传基于 `shutdown_flag` 的 `CancelCheck`，减少大型文件关闭等待时间。
- **空闲快照软回收策略**：
  - 每次 `open`/`list` 时机会式检查并在 `AtlasMcpService` 启动轻量 30s `tokio::spawn` 周期任务（零额外 OS 线程），对 `state == Active && in_flight == 0 && !snapshot_evicted && last_used >= idle_snapshot_evict_secs` 的槽位执行 `evict_in_memory_snapshot` + `evict_inventory_scan_cache` + `shrink_memory` + `trim_process_heap`。

### 4. MCP 工具契约、`tasks(query_id)` 路由与错误码

- 全部 15 工具在 `inputSchema.properties` 声明可选 `project_path`；`project` 工具新增 `action` 枚举 `close`/`list` 与可选参数 `activate`/`drain_timeout_ms`。
- `resume_query` 以及带非空 `query_id` 的 `tasks` 调用统一走 `acquire_lease_for_resume(query_id, explicit_project_path)`；`ToolRouter::for_resume` 透传 `registry` 确保重放期新快照仍登记归属。
- 4 个机器可读错误码固定置于 `content[0].text` 单文档 JSON（`isError: true`）：`project_not_open`（`retryable: false`）、`project_slots_busy`（`retryable: true`）、`project_busy`（`retryable: true`）、`project_mismatch`（`retryable: false`）。
- `project(action="status", project_path=...)` 命中未开槽位保持 `isError: false`，返回 `state: "not_open"` + `code: "project_not_open"` + `open_required: true`，并在已开状态下从 `Store::open_options()` 展示真实缓存与 mmap 预算。

## Risks / Trade-offs

- [`drain_timeout_ms` 仅约束前台在途请求排空，后台线程取消 join 仍取决于单步取消点粒度] → 已通过并行取消 `bootstrap` + `scheduler` + 透传 `CancelCheck` 至 `build_dataflow_for_sync` 将绝大多数场景收敛至毫秒级，并在规格中显式界定该边界。
- [MCP Task 不长期持有 `ProjectLease` 意味着运行中遇到显式 `close` 会提前终结] → 这正是客户端显式 `close` 释放 worktree 所需的确定性语义，Task 返回清晰 `project_not_open` 终态错误而非泄漏句柄 5 分钟。
- [单项目客户端升级后默认 SQLite 缓存由 64 MiB 降至 16 MiB] → CLI `index`/`sync` 仍为 64 MiB + 256 MiB；需要更高 MCP 缓存可通过 `--sqlite-cache-mb 64 --sqlite-mmap-mb 256` 一键恢复。

## Migration Plan

1. 修复并补全 `db` crate `StoreOpenOptions`、`LazyReadPool` mmap、`BulkWriteGuard` 恢复、`evict_inventory_scan_cache`、`shrink_memory`。
2. 补齐 `FocusRuntime::drop` 并行取消、`FocusScheduler` 取消点与无锁 `active_background_jobs` 计数。
3. 修复 `GraphState` `epoch` + `LazyRefreshQueue::reset()`，重构 `ProjectRegistry`（零锁内 I/O、事务化 `Evicting`、`raw_aliases` + 祖先 canonicalize、消除裸 Arc/`detached`、增加 `Weak<Store>` 归零校验）。
4. 修复 `AtlasMcpService` 双信号量与严格门后取租、`QueryTaskRun`/MRTR 弱引用按需重获取、`tasks(query_id)` 路由与空闲回收任务。
5. 对齐 `tool_schemas`、`tool_contract`、`schema_validation`、`atlas-cli` 参数，跑通全量并发/排空/软链删目录/泄漏校验测试。
