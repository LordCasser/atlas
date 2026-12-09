# extraction-cas-and-delta-refresh Specification

## Purpose
解耦项目语义后处理钩子并闭合 `atlas-engine` 无 DB 抽取公共边界，为跨 linked worktree 提供并发安全的分片文件 `FileFacts` CAS 缓存，并为已打开 MCP 项目提供并发排他、外键安全且全仓缓存权威诚实降级的增量路径刷新能力。

## Requirements

### Requirement: 项目语义后处理必须显式策略化并闭合无 DB 抽取 API

系统 SHALL 在 `extraction` 提供 `PostExtractPolicy`（`None` | `LinuxKernel`）与 `extract_file_with_policy`，并在 `atlas-engine` 顶层导出 `CancelCheck`、`PostExtractPolicy`、`extract_file_with_policy`、`CasCache` 与 `CasCacheConfig`，同时保持 `facade_does_not_reexport_pipeline_mechanisms` 边界不被破坏。当调用方传入 `PostExtractPolicy::None` 时，系统 MUST NOT 运行 `LinuxAugmenter` 规则；既有 `extract_file_with_mode` MUST 保持默认 `PostExtractPolicy::LinuxKernel` 以兼容主线行为。

#### Scenario: `PostExtractPolicy::None` 不注入 Linux 内核规则

- **WHEN** 调用 `extract_file_with_policy` 解析包含 `EXPORT_SYMBOL(foo)` 与 `module_init(bar)` 的 C 源码且传入 `PostExtractPolicy::None`
- **THEN** 返回的 `FileFacts` 中 `foo.exported` 保持 `false`，不生成 `RegistersCallback` 启发式边

#### Scenario: `extract_file_with_mode` 保持既有主线语义

- **WHEN** 通过既有 `extract_file_with_mode` 解析同一 C 源码
- **THEN** `LinuxAugmenter` 仍按原规则标记导出符号并生成 initcall 边

### Requirement: 跨 Worktree 并发安全的原子分片 `FileFacts` CAS 缓存

系统 SHALL 为 `atlas mcp` 提供可选 `--cas-dir <PATH>` 与 `--cas-max-mb <M>`（默认 `1024`，`0` 表示不限）。启用 `--cas-dir` 时系统 MUST 自动创建目录，并以临时文件原子 `rename` 仅缓存默认无注解 frontend 产出的单文件 `FileFacts`（`Structural` / `ResolutionSymbols` / `Full`，排除 `LazyDataflow` 与自定义 `cpp_annotations` frontend；不创建逐文件磁盘 `TokenBloom` CAS）。缓存键 MUST 包含 `file_id`、`content_hash`、`language`、`mode_tag`、`policy_tag` 与完整 `extractor_version`（含包版本、`CURRENT_SCHEMA_VERSION`、`DATAFLOW_ANALYZER_VERSION` 与编译期语言 feature 指纹）。单条体积超过 `max_entry_bytes`（默认 `8 MiB`）时 MUST 跳过写入。

缓存读取 MUST 校验 `facts.file.path` 与全部键字段且严格 fail-open：遇到损坏、截断、版本不匹配或并发删除条目时，系统 MUST 静默回退正常 tree-sitter 抽取。

#### Scenario: 两个 Linked Worktree 共享同路径同内容文件命中 `FileFacts` CAS

- **WHEN** 启用同一 `--cas-dir`，Worktree A 完成某文件的 `Structural` 抽取后，Worktree B 对同相对路径、同内容哈希的文件执行抽取（包括 `rebuild_structural_for_file` 路径）
- **THEN** Worktree B 直接命中 CAS 的 `FileFacts`，落库后的符号与引用事实与冷抽取完全一致

#### Scenario: 损坏或路径不匹配缓存条目自动降级不破坏正确性

- **WHEN** `--cas-dir` 中某缓存文件被截断、写入非法字节或包含不匹配的 `file.path`
- **THEN** 读取自动视为 miss 并回退正常 tree-sitter 抽取，查询返回完整正确结果

#### Scenario: 超过 `--cas-max-mb` 容量上限按冷却水位清理旧条目

- **WHEN** CAS 目录总大小超过高水位且冷却期已过
- **THEN** 清理机制按 `mtime` 从旧到新回收旧条目至低水位，且容忍跨进程并发 `ENOENT`

### Requirement: `project(action="refresh")` 并发隔离、防逃逸与外键安全增量刷新

系统 SHALL 在 `project` 工具支持 `action="refresh"`（可选 `project_path`、必填 `changed_paths: string[]`，上限 `1000`、可选 `drain_timeout_ms` 默认 `5000`）。执行前系统 MUST 校验所有 `changed_paths` 为 repo 相对 POSIX 路径，并对磁盘存在路径校验 `symlink_metadata()` 与 `canonicalize().starts_with(project_root)` 以防符号链接逃逸。

执行期间系统 MUST 经 `control_gate` 将目标槽位置为 `Refreshing` 并排空在途查询（拒绝新请求返回 `code: "project_busy"`、`retryable: true`；超时恢复 `Active` 并返回 `project_busy`），随后停止并 join `BootstrapManager`、排空 `FocusScheduler`、递增 `GraphState` epoch 并 join 后台图重建线程、清空全部进程内 Focus 缓存（`hot_regions`、`file_focus_jobs`、`warmed_investigation_files`、`ImportResolver` 缓存、`verified_type_ranges`、`query_snapshots`/`query_owners`、`LazyRefreshQueue`），再在单 SQLite 事务内按外键安全顺序更新 Schema V6 相关表（含清理受影响 `function_pointer_annotations`、Focus 瞬态 4 表、跨文件悬挂引用与入边、`files`、`file_inventory`），并在有实际变更时显式撤销 `indexed_pipeline_grade` 与 `last_index_time` 元数据，结束后原子恢复 `Active`。同时 `update_file_token_blooms_batch` MUST 带 `mtime`/`size` 乐观锁防陈旧写回。

#### Scenario: 拒绝越界或符号链接逃逸的 `changed_paths`

- **WHEN** `changed_paths` 包含绝对路径、`../escape.rs`、空字符串或指向仓库外部的符号链接
- **THEN** 系统在修改任何数据库状态前返回 `isError: true` 且槽位保持 `Active`

#### Scenario: 增量刷新准确处理新增、修改、删除及带 FP 注解的全量索引项目

- **WHEN** 一个已全量索引且包含 `function_pointer_annotations` 的项目新增 `new.rs`、修改 `mod.rs`、删除 `old.rs` 后调用 `project(action="refresh", changed_paths=["new.rs", "mod.rs", "old.rs"])`
- **THEN** 事务不触发外键约束失败，`new.rs` 进入 `file_inventory` 可被 `search` 发现，`mod.rs` 过期事实与全部内存缓存失效并按新内容重抽，`old.rs` 从 `files` 与 `file_inventory` 彻底清除，全仓缓存权威降级使新/改文件对后续查询立即可见，且响应统计 `added=1, modified=1, deleted=1` 与 `invalidated_annotations`

#### Scenario: 刷新期间并发查询被排他隔离且后台线程不复活旧文件

- **WHEN** 冷项目刚 `open` 正在后台执行 `BootstrapManager` 或 `FocusScheduler` 时调用 `project(action="refresh")`，同时并发查询命中同一 `project_path`
- **THEN** 并发查询立即收到 `isError: true`、`code: "project_busy"`、`retryable: true`，后台线程在写库前已静默停止，不会复活被删文件或用旧 bloom/旧图覆写新状态
