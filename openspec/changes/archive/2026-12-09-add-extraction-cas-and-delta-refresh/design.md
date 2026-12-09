## Context

Stage 1（`add-mcp-multi-project-slots`）解决了单进程多项目槽位、无死锁并发门控、强同步关闭与内存预算治理。在进入 Stage 2 前，独立架构对抗审查指出了 5 个必须在设计层定死的硬约束：

1. `TokenBloom` 仅 256 字节、原地纯字节扫描达 GB/s 级，若逐文件写磁盘 CAS 会造成 syscall + 4KB 块空间双重负优化，因此 CAS 应仅聚焦高开销的 tree-sitter `FileFacts` 抽取；
2. `FileFacts` CAS 键必须包含完整的抽取版本维度（含 `DATAFLOW_ANALYZER_VERSION` 与编译期语言 feature 指纹），校验 `facts.file.path`，并明确排除依赖跨文件宏状态的自定义 C++ 注解 frontend；
3. `project(action="refresh")` 若不撤销 `project_metadata` 中的 `indexed_pipeline_grade` 与 `last_index_time`，`has_finalized_repo_cache_for` 会继续返回 `FullCache`，导致修改/新增文件对全部 MCP 查询永久不可见；
4. Schema V6 的 `function_pointer_annotations` 存在无 `ON DELETE CASCADE` 的外键指向 `symbols`，且 `reference_resolutions` / `symbol_edge_candidates` / `closure_coverage` / `closure_generations` / `symbol_edges.target` / `references.resolved_symbol_id` / `file_inventory` 均不受 `DELETE FROM files` 级联覆盖，必须按严格外键顺序在单事务内清理；
5. `refresh` 必须先在 `QueryRuntime` 内停止并 join `BootstrapManager`、排空 `FocusScheduler`、递增 `GraphState` epoch 并 join 后台图重建线程，同时清空全部 5 处 Focus 进程内缓存，防止冷启动后台线程把旧文件复活或陈旧图快照覆盖新数据。

## Goals / Non-Goals

**Goals:**
- 将 `LinuxAugmenter` 解耦为显式 `PostExtractPolicy` 并闭合 `atlas-engine` 无 DB 抽取公共 API 签名。
- 实现零新依赖、并发安全、损坏自愈（fail-open）、有单条目上限和冷却水位控制的 `FileFacts` 分片原子文件 CAS，覆盖 `LazyStructuralService` 与 `rebuild_structural_for_file`。
- 实现防符号链接逃逸、并发排他、FK 安全、后台静默且诚实降级 `FullCache` 的 `project(action="refresh", changed_paths=[...])`。

**Non-Goals:**
- 不做逐文件磁盘 `TokenBloom` CAS。
- 不改变 SQLite Schema V6 表结构。
- 不缓存跨文件 resolution 结果（`symbol_edges`、`reference_resolutions`、`function_summaries`）、`LazyDataflow` 动态窗口或自定义 `cpp_annotations` 解析结果。
- 不在 `atlas-engine` 顶层导出任何 `facade_does_not_reexport_pipeline_mechanisms` 黑名单符号（增量清理封装为 `db::Store::apply_delta_refresh`）。

## Decisions

### 1. `PostExtractPolicy` 显式策略与无 DB Facade 闭合

- `extraction::post_extract::PostExtractPolicy` 枚举：`None` | `LinuxKernel`，提供稳定 `tag(&self) -> &'static str`。
- `extract_file_with_policy(..., policy: PostExtractPolicy, token: &dyn CancelCheck)` 成为底层真实现，仅在 `PostExtractPolicy::LinuxKernel` 时调用 `LinuxAugmenter`。
- 既有 `extract_file_with_mode(...)` 委托至 `extract_file_with_policy(..., PostExtractPolicy::LinuxKernel, token)`，零破坏既有调用点。
- `atlas-engine/src/lib.rs` 导出 `CancelCheck`、`PostExtractPolicy`、`extract_file_with_policy`、`CasCache`、`CasCacheConfig`。

### 2. 分片原子文件 `FileFacts` CAS（`atlas_engine::cas_cache`，不含 `TokenBloom` 磁盘 CAS）

- **配置 `CasCacheConfig`**：
  - `dir: PathBuf`（自动 `create_dir_all`）
  - `max_bytes: u64`（由 `--cas-max-mb` 换算，默认 `1024 MiB`，`0` 不限）
  - `max_entry_bytes: u64`（默认 `8 MiB`，超大生成文件直接跳过写入防止 OOM 与挤爆预算）
- **目录布局与键设计**：
  - `<cas_dir>/facts/<k[0..2]>/<composite_key_hex>.v1.json`
  - `extractor_version` 组合：`env!("CARGO_PKG_VERSION")` + `CURRENT_SCHEMA_VERSION` + `types::lazy::DATAFLOW_ANALYZER_VERSION` + 编译期已启用语言 feature 指纹 + `"cas1"`。
  - `composite_key = blake3("atlas-cas-facts-v1\0" || file_id.as_bytes() || "\0" || content_hash || "\0" || language.as_str() || "\0" || mode_tag || "\0" || policy.tag() || "\0" || extractor_version)`。
  - **C++ 注解隔离契约**：`CasCache::get_facts` / `put_facts` 仅允许用于默认无注解 `create_frontend(language)` 的 `Structural` / `ResolutionSymbols` / `Full` 抽取，严禁对 `cpp_annotations::frontend(...)` 或 `LazyDataflow` 读写 CAS。
- **读取校验与 fail-open**：
  - 校验 `format_version == 1`、`key_hex`、`extractor_version`、`file_id`、`content_hash`、`language` 以及 `facts.file.path == expected_rel_path`；任何不匹配、截断、损坏或并发 `ENOENT` 均视为 miss（脏文件尽力删除），绝不向上抛错。
- **原子写入与低频高低水位清扫**：
  - 写同目录临时文件 `.tmp-<pid>-<seq>` → `fs::rename` 原子替换（Windows 若遇目标已存在则清理临时文件并视内容寻址写入幂等成功）。
  - 维护原子近似写入计数与上次清扫时间戳（冷却期 `60s`）：当 `max_bytes > 0` 且累计触发阈值或超过 `1.1 * max_bytes` 且距上次清扫 `>= 60s` 时，扫描 `facts/`，若总字节 `> max_bytes` 则按 `mtime` 升序删至 `0.8 * max_bytes`（忽略跨进程并发 `ENOENT`，顺带清理超龄 `.tmp-*`）。
- **接入点**：
  - `FocusMaterialize::open_with_cas(store, project_root, cas_cache)`（保留 `FocusMaterialize::open` 兼容签名传 `None`），同时将 `Option<Arc<CasCache>>` 透传至 `LazyStructuralService` 与 `rebuild_structural_for_file`。

### 3. `project(action="refresh", project_path?, changed_paths=[...])` 全链路并发安全设计

1. **严格入参 & 防符号链接逃逸校验（零 DB 改动前置）**：
   - `changed_paths` 必填非空或空数组，去重后上限 `1000` 条（超限返回 `isError: true` 提示分批或走 `close` + `atlas sync`）。
   - 每条路径规范化为 repo 相对 POSIX 路径，拒绝空串、绝对路径、盘符前缀、NUL 字节和 `..` 组件。
   - 若 `<project_root>/<rel_path>` 在磁盘上存在：检查 `symlink_metadata()` 拒绝符号链接，且校验 `canonicalize().starts_with(&canonical_project_root)`，任何越界/软链均在修改 DB 前整批拒绝返回 `isError: true`。
2. **槽位排他门控（复用 `ProjectRegistry` + `control_gate`）**：
   - `refresh` 经 `control_gate` 进入 `spawn_blocking`，将目标槽位从 `Active` 置为 `SlotState::Refreshing`（期间新到达的该槽位查询立即返回 `code: "project_busy", retryable: true`），等待 `in_flight == 0`（受 `drain_timeout_ms` 默认 `5000` ms 约束；超时恢复 `Active` 并返回 `project_busy`）。
   - RAII `RefreshGuard` 确保无论成功、失败或 panic 均恢复 `Active` 并 `drain_cvar.notify_all()`。
3. **后台线程静默与全部 5 处内存态复位（经 `QueryRuntime::quiesce_and_reset_for_refresh()`，满足 `handler_purity` 红线）**：
   - 停止并 join `BootstrapManager`（`cancel()` + `join()`）；
   - 通过 `ProjectWriteCoordinator::enter_exclusive()` 抢占并停止/清空 `FocusScheduler` 待执行队列与 `JobTracker`；
   - 调用 `GraphState::quiesce_rebuild_for_refresh(&lazy_refresh_queue)`（递增 `epoch`、join 当前 `rebuild_handle`、清空图快照并复位 `LazyRefreshQueue`）；
   - 清空 `FocusRuntime` 的 `hot_regions`、`file_focus_jobs`、`warmed_investigation_files`、重建或清空 `ClosureEngine` 内 `ImportResolver` 缓存、清空 `verified_type_ranges`、`JobRuntime.query_snapshots`、注册表中该槽的 `query_owners` 及 `QueryRuntime.cache.cached_repo_cache`。
4. **单事务外键安全落库（`db::Store::apply_delta_refresh`）**：
   - 预计算每条路径磁盘状态（`added` / `modified` / `deleted` / `unchanged` / `skipped`；当待更新文件 `<= 100` 时同步算 256B `TokenBloom`，超过 `100` 时置 `token_bloom = NULL` 交由 Tier 1 异步补算避免长同步阻塞）。
   - 单 SQLite 事务内按严格顺序执行：
     1. 清空 Focus 瞬态 4 表（`symbol_edge_candidates` → `reference_resolutions` → `closure_coverage` → `closure_generations`）；
     2. 删除涉及 `modified + deleted` 文件符号的 `function_pointer_annotations`（记录 `invalidated_annotations`）；
     3. 对 `modified + deleted` 文件清理跨文件入边 `symbol_edges`、置空悬挂 `"references".resolved_symbol_id` 并清空受影响导入方文件的 `extraction_state.resolution_fingerprint`；
     4. `DELETE FROM files WHERE file_id = ?1`（级联清理 `symbols` + `symbols_fts` 触发器、`scopes`、`references`、`imports`、`callsites`、`bindings`、`binding_uses`、`data_nodes`、`dataflow_edges`、`cfg_nodes`、`cfg_edges`、`function_summaries`、`summary_*`、`cpp_type_facts`、`file_diagnostics`、`extraction_state`、`extraction_jobs`）；
     5. 对 `deleted` 删除 `file_inventory` 行；对 `added + modified` upsert `file_inventory`（含最新 `mtime`/`size`/`token_bloom`），并调用 `invalidate_inventory_scan_cache()`；
     6. 若 `added + modified + deleted > 0`，删除 `project_metadata` 中 `indexed_pipeline_grade` 与 `last_index_time`（诚实撤销全仓索引权威）。
   - 事务提交后更新 `QueryRuntime.cache.cached_signature`，调用 `graph_runtime.detect_and_set_mode()` 将 `EdgeProvenance` 降级回 `FocusClosure`，并按需重启 `BootstrapManager`（仅当存在待补全 `token_bloom` 或未完成 Tier 0 时）。
   - 同步为 `Store::update_file_token_blooms_batch` 补齐 `WHERE file_id = ?4 AND mtime = ?2 AND size = ?3` 乐观锁，且 `BootstrapManager` Tier 1 在读盘后比对实时 `metadata`，防止任何陈旧 bloom 写回。

## Risks / Trade-offs

- [`refresh` 撤销 `indexed_pipeline_grade`/`last_index_time` 会使原先全量索引仓库降级为 Focus 模式] → 这是避免“全仓权威撒谎、修改/新增文件永久不可见”的必要正确性保证；未修改文件在 SQLite 中的 `structural`/`full` 事实依然完整保留并可被 Focus 立即命中，无需全仓重建。
- [删除受修改/删除文件影响的 `function_pointer_annotations` 会移除失效注解] → 在 `refresh` 响应中显式返回 `invalidated_annotations` 计数，做到行为透明且避免 SQLite 外键崩溃。
- [仅缓存默认无注解 `FileFacts` 意味着带自定义 `cpp_annotations` 的全量索引路径暂不命中 CAS] → MCP Focus 路径均使用默认 `create_frontend`，刚好覆盖 Sentinel 的核心多分支场景，同时彻底杜绝跨文件宏污染。

## Migration Plan

1. 落地 `PostExtractPolicy`、`extract_file_with_policy` 及 `atlas-engine` 顶层导出，跑通 extraction 回归。
2. 落地 `atlas_engine::cas_cache`（仅 `FileFacts`、完整版本指纹、8 MiB 单条上限、60s 冷却高低水位清扫）并接入 `FocusMaterialize`（含 `LazyStructuralService` 与 `rebuild_structural_for_file`）。
3. 落地 `Store::apply_delta_refresh`、`update_file_token_blooms_batch` 乐观锁、`FocusRuntime`/`QueryRuntime` 静默复位接口、`SlotState::Refreshing`、`project(action="refresh")` 及 CLI `--cas-dir`/`--cas-max-mb`。
4. 更新文档与 OpenSpec 校验，执行全仓 `fmt`/`check`/`clippy -- -D warnings`/`test --workspace --all-features` 与 release 二进制构建。
