## Why

多仓库、多维护分支场景（如 Sentinel 持续安全审计）当前被迫为每个仓库甚至每个分支常驻一个独立的 `atlas mcp` 子进程。在 8 个仓库规模下，每个进程各自持有默认 `64 MiB + 64 MiB` SQLite 页缓存、`256 MiB` mmap 预算、独立 `EXTRACTION_POOL` 与永不回收的常驻 `GraphSnapshot`，合计 RSS 已达 `1.04 GiB`（单仓最高 `532 MiB`）。一旦扩展到 `15 仓库 × 4 分支 = 60` 个目标，必然触发宿主机 OOM；同时单个 `atlas mcp` 进程仅支持单一 `ProjectSlot`，多协程并发切换 `project(action="open")` 会导致请求间互相串台。

此外，`GraphState` 的后台图重建线程当前以 detached 方式创建，在项目关闭时无法被同步 join，可能导致客户端在关闭项目后立即清理临时 git worktree 时撞上未释放的 SQLite 文件句柄与 WAL 文件。

## What Changes

- **可配置 SQLite 内存预算与主动释放**：为 `db::Store` 增加 `StoreOpenOptions`（可配置写连接页缓存、读池总缓存和 `mmap_size`，默认保留原有 CLI 性能配置，并修复 `BulkWriteGuard::drop` 恢复真实配置），提供 `evict_inventory_scan_cache()`、`shrink_memory()` 与真实缓存参数读取。
- **可控后台线程生命周期与 epoch 隔离软回收**：为 `GraphState` 保存后台图重建线程 `JoinHandle`、取消标记与单调 `epoch`（防陈旧重建回写覆盖新图），在 `Drop` 时同步 join；`evict_in_memory_snapshot()` 同步复位 `LazyRefreshQueue`，彻底消除 `rebuild_in_progress` 卡死与假释放；`FocusRuntime::drop` 并行通知 `BootstrapManager` 与 `FocusScheduler` 停止，且向 `build_dataflow_for_sync` 透传取消标记。
- **单进程多项目 LRU 注册表（`ProjectRegistry`）**：将单槽位 `ProjectSlot` 升级为带容量上限、`Active / Evicting / Closing` 状态机、引用计数租约（`ProjectLease`）、`raw_aliases` + 最长存在祖先 canonicalize 软链容错、零锁内 I/O（用原子计数替代锁内 SQLite 查表）及强同步排空关闭（含 `Weak<Store>` 归零校验与 Linux `malloc_trim(0)`）的 `ProjectRegistry`。
- **严格单向并发门控与零强引用泄漏**：
  - 确立 `gate permit → spawn_blocking → ProjectLease` 严格单向获取序，控制面动作（`open`/`close`/`list`）使用独立 `control_gate` 与业务 `blocking_gate` 隔离，彻底消除 AB-BA 死锁；
  - 禁止生产路径 `ProjectLease::detached` 静默降级；`QueryTaskRun` 与 MRTR 删除确认仅存 `(project_root, Weak<ActiveProject>)`，按需在门内取短租约，绝不阻碍显式 `close`。
- **向后兼容的多项目 MCP 契约与 CLI 启动参数**：
  - `project` 新增 `close`（`drain_timeout_ms` 默认 `5000` ms）、`list`、`open(..., activate=false)`；`status`/`files` 及全部 15 个工具在 `inputSchema.properties` 声明可选 `project_path`；`resume_query` 与 `tasks(query_id=...)` 均按 `query_owners` 绑定并校验 `project_mismatch`；
  - 锁定 4 个 `content[0].text` JSON 错误码（`project_not_open`、`project_slots_busy`、`project_busy`、`project_mismatch`）及 `retryable: bool`；
  - 为 `atlas mcp` 增加 `--max-open-projects`、`--max-concurrent-calls`、`--sqlite-cache-mb`、`--sqlite-mmap-mb`、`--idle-snapshot-evict-secs`。

## Non-goals

- 不引入多版本 Git blob 语料库索引（Corpus 独立演进，不并入 Atlas 主线）。
- 不支持已打开工作区原地改盘后的热增量同步（留待 Stage 2 `project(action="refresh")` 变更）。
- 不实现跨进程共享内存图快照或远程 HTTP 无状态传输。
- 不改变 15 个 MCP 工具名称与原有必填参数集合；不破坏单项目客户端省略 `project_path` 时的既有行为。

## Capabilities

### New Capabilities

- `mcp-multi-project-slots`: 定义单 `atlas mcp` 进程内多项目 LRU 槽位管理、无死锁并发隔离路由、强同步排空关闭、内存预算治理、空闲快照软回收及结构化错误契约。

### Modified Capabilities

- `mcp-tool-schema-fidelity`: 扩展 15 工具 schema 契约校验，涵盖可选 `project_path` 与 `project` 新 action/参数。

## Impact

- `crates/atlas-engine/crates/db`: `StoreOpenOptions`、`Store::open_db_with_options`、`LazyReadPool` mmap 透传、`evict_inventory_scan_cache`、`shrink_memory`、`BulkWriteGuard` 配置恢复。
- `crates/atlas-engine`: 导出 `StoreOpenOptions`，优化 `FocusRuntime::drop` 并行取消与 `FocusScheduler` 取消检查点。
- `crates/atlas-mcp`: `McpRuntimeConfig`、`ProjectRegistry`、`ProjectLease`、`GraphState` epoch/线程回收/软淘汰、`LazyRefreshQueue::reset`、`open_project` / `status` / `resume` / `atlas_jobs` / `tool_schemas` / `tool_contract` / `lib.rs` 双门控与无泄漏任务重放。
- `crates/atlas-cli`: `atlas mcp` CLI 参数透传与单元测试。
