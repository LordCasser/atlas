## 1. `PostExtractPolicy` 解耦与无 DB Facade 闭合

- [x] 1.1 在 `extraction::post_extract` 落地 `PostExtractPolicy`（`None` / `LinuxKernel`）与 `extract_file_with_policy`，保留 `extract_file_with_mode` 默认 `LinuxKernel` 语义并补齐单测
- [x] 1.2 在 `atlas-engine/src/lib.rs` 导出 `CancelCheck`、`PostExtractPolicy`、`extract_file_with_policy`、`CasCache` 与 `CasCacheConfig`，确保 `facade_does_not_reexport_pipeline_mechanisms` 测试绿色

## 2. 跨 Worktree 并发安全的原子分片 `FileFacts` CAS 缓存

- [x] 2.1 在 `atlas-engine` 落地 `cas_cache` 模块（仅 `FileFacts`，完整 `extractor_version` 含 `DATAFLOW_ANALYZER_VERSION` + feature 指纹、`facts.file.path` 校验、8 MiB 单条上限、临时文件原子 `rename`、损坏 fail-open、60s 冷却 `1.1x → 0.8x` 按 `mtime` 回收）及并发/损坏/淘汰单元测试
- [x] 2.2 将可选 `Arc<CasCache>` 接入 `FocusMaterialize`（同时覆盖 `LazyStructuralService` 与 `rebuild_structural_for_file`，明确排除自定义 `cpp_annotations` frontend），补齐双 worktree CAS 命中与结果一致性测试

## 3. 外键安全、后台静默的 `project(action="refresh")` 与 CLI 参数接入

- [x] 3.1 在 `db` 落地单事务外键安全的 `Store::apply_delta_refresh`（清理 Focus 4 表、受影响 `function_pointer_annotations`、跨文件悬挂引用/入边/导入方 `resolution_fingerprint`、`files`、`file_inventory`、撤销 `indexed_pipeline_grade`/`last_index_time`）及 `update_file_token_blooms_batch` `mtime`/`size` 乐观锁
- [x] 3.2 在 `FocusRuntime` / `QueryRuntime` / `GraphState` 封装 `quiesce_and_reset_for_refresh()`（停止 join `BootstrapManager`、排空 `FocusScheduler`、递增 `GraphState` epoch 并 join 重建线程、清空全部 5 处 Focus 内存缓存并保持 `handler_purity` `ALLOWLIST.len() <= 1`）
- [x] 3.3 在 `ProjectRegistry` 扩展 `SlotState::Refreshing`（经 `control_gate` 排他门控 + RAII 恢复），实现 `project(action="refresh", project_path?, changed_paths, drain_timeout_ms?)`（上限 1000、防 symlink 逃逸），更新 `tool_schemas.rs`、`tool_contract.rs`、`schema_validation.rs` 与 `atlas-cli` `--cas-dir`/`--cas-max-mb`
- [x] 3.4 补齐增量刷新新增/修改/删除、带 FP 注解的全量索引降级、symlink 逃逸拒绝、冷启动并发后台不复活旧文件与并发隔离测试

## 4. 全仓验收与文档同步

- [x] 4.1 同步更新 `docs/roadmap.md`、`docs/architecture.md`、`docs/trace-contract.md` 并运行全仓 `fmt` / `check` / `clippy -- -D warnings` / `test --workspace --all-features` / release 二进制构建与 `openspec validate --strict`
