## 1. 移除外部进程依赖与引入纯 Rust 发现器

- [x] 1.1 在 `crates/atlas-engine/crates/db/Cargo.toml` 声明平台系统调用依赖并将 `store_fts::is_process_alive` 替换为进程内 `libc::kill` / Windows API，移除 `Command::new("kill")`
- [x] 1.2 在 `crates/atlas-engine/crates/filesync/Cargo.toml` 引入 `ignore = "0.4"`，重构 `discovery.rs` 移除 `Command::new("git")`，实现支持 `.gitignore`/`.atlasignore`、子树定向与携带元数据的 `discover_files` / `discover_files_bounded` / `discover_files_with_metadata`

## 2. Schema V6 与移除 `symbol_hints`

- [x] 2.1 更新 `crates/atlas-engine/crates/db/src/schema.rs` 将 `CURRENT_SCHEMA_VERSION` 升至 `6`，在 `file_inventory` 新增 `token_bloom`、`bloom_mtime`、`bloom_size`，删除 `symbol_hints` 表与索引
- [x] 2.2 在 `crates/atlas-engine/crates/db/src/store/file_inventory.rs` 实现单事务批量写入 `insert_file_inventory_batch`、批量位图更新 `update_file_token_blooms_batch` 与带位图字段的 scope 读取方法
- [x] 2.3 删除 `symbol_hints.rs` / `symbol_hints_tests.rs` 并清理 `db`、`types`（`KnownGap::SymbolHintsIncomplete`）与 `atlas-mcp` 中的残留引用

## 3. 纯进程内三级候选扫描器与 Bootstrap 瘦身

- [x] 3.1 新增 `crates/atlas-engine/src/focus/candidate_scanner.rs` 实现 256B `TokenBloom`、L0 路径词干打分、L1 `Rayon`+`memchr`/`aho-corasick` 并行字节扫描与同行声明打分（含非 UTF-8 遗留编码兜底）
- [x] 3.2 重构 `crates/atlas-engine/src/focus/materialize/structural.rs` 移除 `Command::new("rg")`（`run_rg_candidate_paths`），将 `DefaultCandidateProvider` 与 `candidates_for_symbol_in_scope` 切至进程内扫描器
- [x] 3.3 瘦身 `crates/atlas-engine/src/focus/bootstrap.rs` 为批量 Tier 0 清单 + 低优可让路 `token_bloom` 构建，并在 `open_project` / `ActiveProject` 激活冷项目时异步启动轻量预热

## 4. 验证

- [x] 4.1 补充 `TokenBloom` 零假阴性（含大小写、短名、限定名分段、GBK 解码、过期失效）与无外部 `PATH` 发现/候选扫描单元测试
- [x] 4.2 运行 `db`、`filesync`、`atlas-engine` 与 `atlas-mcp` 受影响测试确认通过
