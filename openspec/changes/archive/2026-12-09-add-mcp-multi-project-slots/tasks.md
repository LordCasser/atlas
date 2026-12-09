## 1. DB 内存预算与可控释放

- [x] 1.1 在 `db` 落地 `StoreOpenOptions`、`Store::open_db_with_options`、`Store::open_options()`，将 `cache_kib` 与 `mmap_bytes` 透传到写连接、`LazyReadPool` 与 `BulkWriteGuard::drop`；保持 `Store::open_db` 默认行为不变并在 `atlas-engine` 导出 `StoreOpenOptions`
- [x] 1.2 为 `db::Store` 落地 `evict_inventory_scan_cache()` 与 `shrink_memory()`，补充单测验证 `cache_size`/`mmap_size=0`/缓存清空行为

## 2. 后台线程并行取消、Epoch 隔离与内存软回收

- [x] 2.1 在 `FocusRuntime` / `FocusScheduler` 暴露无锁 `active_background_jobs: Arc<AtomicUsize>`，`FocusRuntime::drop` 并行取消 `BootstrapManager` 与 `FocusScheduler`，并向 `build_dataflow_for_sync` 透传 `CancelCheck`
- [x] 2.2 在 `GraphState` 落地 `epoch: AtomicU64`、`shutdown`、`rebuild_handle` `Drop` join 与 `evict_in_memory_snapshot(&self, queue)`；在 `LazyRefreshQueue` 新增 `reset()`，补齐陈旧重建丢弃与软回收后再建单测
- [x] 2.3 落地跨平台 `trim_process_heap()`（Linux glibc 调用 `malloc_trim(0)`，其余平台 no-op）

## 3. 无死锁、零锁内 I/O 的 `ProjectRegistry` 与双门控集成

- [x] 3.1 重构 `ProjectRegistry` + `ProjectLease`：移除锁内全部 SQLite I/O 与子锁、实现 `Evicting` 失败回滚、`opening_paths` 冲突防护、`raw_aliases` + 最长存在祖先 canonicalize、`open` 内部完成 `ensure_focus_started()` 不暴露裸 Arc、删除 `ProjectLease::detached` 静默回退、在 `synchronous_release_project` 校验 `Weak<Store>` 归零
- [x] 3.2 重构 `ToolRouter`、`open_project.rs`、`status.rs`、`resume.rs`、`atlas_jobs.rs`、`tool_contract.rs`：支持 `project(open/close/list/status/files)`、请求级 `project_path` 路由、4 个结构化错误码、`store_snapshot` 注册 `query_owners`、`resume_query` 与 `tasks(query_id)` 统一归属校验与 `for_resume` 透传 `registry`
- [x] 3.3 重构 `AtlasMcpService`（`crates/atlas-mcp/src/lib.rs`）：严格 `gate permit → spawn_blocking → ProjectLease` 顺序、业务 `blocking_gate` 与控制面 `control_gate` 分离、`QueryTaskRun` 与 MRTR 改为 `(project_root, Weak<ActiveProject>)` 按需取租，接入 30s 周期空闲快照软回收任务

## 4. Schema、CLI 参数与全面回归验证

- [x] 4.1 更新 `tool_schemas.rs`（15 工具声明可选 `project_path`，`project` 支持 `close`/`list`/`activate`/`drain_timeout_ms`）及 `schema_validation.rs`
- [x] 4.2 在 `atlas-cli` 为 `atlas mcp` 落地 `--max-open-projects`、`--max-concurrent-calls`、`--sqlite-cache-mb`、`--sqlite-mmap-mb`、`--idle-snapshot-evict-secs` 并透传至 `McpServer`
- [x] 4.3 补齐并发多项目、门控满载不阻塞 `close`、打开失败不误逐 LRU、`project_slots_busy`（含 `opening_slots`）、软链目录先删后关、`close` 后 `Weak<Store>` 归零、未决 Task/MRTR 不阻塞 `close`、`resume_query`/`tasks(query_id)` `project_mismatch`、空闲软回收与 `handler_purity` 测试
