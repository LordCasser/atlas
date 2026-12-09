## Why

在多维护分支并发分析场景中，同一仓库不同 linked worktree 之间有 80%–95% 的源码文件内容与相对路径完全相同，但每个冷 worktree 在 Focus 按需物化热点文件时仍会重复执行高开销的 tree-sitter 解析与 SCM 抽取；同时，对于希望复用单分支 worktree 并按 `git diff --name-only` 局部快进刷新的调用方，当前 MCP 缺少并发隔离、外键安全且全量缓存权威诚实降级的增量刷新接口。

另一方面，Atlas 主线的 `extraction::extract_file_with_mode` 目前无条件运行 `LinuxAugmenter`（[roadmap.md](../../docs/roadmap.md) §10.5 明确列为 Corpus 启动前必须解除的风险），且 `atlas-engine` 顶层未导出 `CancelCheck`，导致未来独立的 Corpus 产品线无法闭合无 DB 抽取签名。

## What Changes

- **解耦项目语义后处理并闭合无 DB 抽取 API**：
  - 在 `extraction` 引入显式 `PostExtractPolicy`（`None` | `LinuxKernel`）与 `extract_file_with_policy`；既有 `extract_file_with_mode` 保留默认 `PostExtractPolicy::LinuxKernel` 以保持 100% 行为兼容。
  - 在 `atlas-engine` 顶层导出 `CancelCheck`、`PostExtractPolicy`、`extract_file_with_policy`、`CasCache` 与 `CasCacheConfig`，保持 `facade_does_not_reexport_pipeline_mechanisms` 守卫绿色。
- **跨 Worktree 并发安全的原子分片 `FileFacts` CAS 缓存（`--cas-dir` / `--cas-max-mb`）**：
  - 聚焦高收益的 tree-sitter 单文件抽取结果 `FileFacts`（`Structural` / `ResolutionSymbols` / `Full`，**明确不做逐文件磁盘 `TokenBloom` CAS**，避免对 GB/s 内存扫描造成 syscall 与 inode 负优化）。
  - 严格限定仅缓存默认无注解 `create_frontend(language)` 的抽取结果（排除 C++ 跨文件 `cpp_annotations` 覆写），复合键纳入 `file_id`、`content_hash`、`language`、`mode_tag`、`policy_tag` 与完整 `extractor_version`（含包版本、`CURRENT_SCHEMA_VERSION`、`DATAFLOW_ANALYZER_VERSION` 与编译期语言 feature 指纹），读取校验 `facts.file.path` 并严格 fail-open。
  - 写入采用分片目录 + 临时文件原子 `rename`、单条目上限（默认 8 MiB）、带冷却期的高低水位（`1.1x → 0.8x`）按 `mtime` 回收。
  - 接入 `FocusMaterialize`（同时覆盖 `LazyStructuralService` 与 `rebuild_structural_for_file`）。
- **并发隔离、FK 安全且诚实降级的 `project(action="refresh", project_path?, changed_paths=[...])`**：
  - 接受 repo 相对 POSIX 路径列表（单次上限 `1000`），除词法越界检查外对磁盘存在文件校验 `symlink_metadata()` / `canonicalize().starts_with(project_root)` 防符号链接逃逸；
  - 通过 `SlotState::Refreshing` 排空前台租约，经 `QueryRuntime::quiesce_and_reset_for_refresh()`（遵守 `handler_purity` 红线）停止并 join `BootstrapManager`、排空 `FocusScheduler`、递增 `GraphState` epoch 并 join 后台图重建线程、清理全部 5 处 Focus 进程内缓存；
  - 在 `db::Store::apply_delta_refresh` 单事务内按 Schema V6 外键安全顺序清理 Focus 瞬态 4 表、受影响 `function_pointer_annotations`（汇报清理数）、跨文件悬挂引用/入边/导入方 `resolution_fingerprint`、`files`、`file_inventory`，并在有实际变更时显式删除 `project_metadata` 的 `indexed_pipeline_grade` 与 `last_index_time`，同时为 `update_file_token_blooms_batch` 增加 `mtime`/`size` 乐观锁。

## Non-goals

- 不做逐文件磁盘 `TokenBloom` CAS（原地纯字节扫描快于磁盘 syscall + blake3）。
- 不引入新的外部压缩或序列化 Cargo 依赖，保持 6 平台交叉编译零风险。
- 不对重命名文件做复杂 12 类 BLAKE3 ID 重映射；不缓存 `LazyDataflow` 动态窗口与跨文件 C++ 宏注解解析结果。
- 不在 `project(action="refresh")` 中调用 `git` 命令；变更路径由调用方显式传入。

## Capabilities

### New Capabilities

- `extraction-cas-and-delta-refresh`: 定义 `PostExtractPolicy` 显式策略解耦、无 DB 抽取公共 API 闭合、跨 worktree 原子分片 `FileFacts` CAS 缓存及 `project(action="refresh")` 并发安全增量刷新契约。

### Modified Capabilities

- `mcp-multi-project-slots`: 扩展 `ProjectRegistry` 槽位状态支持 `Refreshing` 排他门控，并为 `project` 工具增加 `action="refresh"` 与 `changed_paths` 参数。

## Impact

- `crates/atlas-engine/crates/extraction`: `PostExtractPolicy`、`extract_file_with_policy`、`apply_post_extract_hooks_with_policy`。
- `crates/atlas-engine/crates/db`: `Store::apply_delta_refresh`（含 `file_inventory` 删除与全仓元数据撤销）、`update_file_token_blooms_batch` 乐观锁。
- `crates/atlas-engine`: 新增 `cas_cache` 模块，接入 `FocusMaterialize`/`LazyStructuralService`/`rebuild_structural_for_file`，补齐 `FocusRuntime` 刷新静默复位接口，顶层导出 `CancelCheck`、`PostExtractPolicy`、`extract_file_with_policy`、`CasCache`、`CasCacheConfig`。
- `crates/atlas-mcp`: `McpRuntimeConfig` 接入 `cas_cache`、`SlotState::Refreshing`、`QueryRuntime::quiesce_and_reset_for_refresh`、`project(action="refresh")`、schema 与全套测试。
- `crates/atlas-cli`: `atlas mcp` 增加 `--cas-dir` 与 `--cas-max-mb`。
