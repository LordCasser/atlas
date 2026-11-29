## Why

Atlas 当前冷启动路径在生产代码中依赖 3 处外部二进制调用：`Command::new("rg")`（候选文件发现）、`Command::new("git")`（文件清单发现）与 `Command::new("kill")`（文件锁进程存活检测）。这不仅引入子进程派生、管道阻塞和跨平台兼容风险，且宿主环境未安装 `rg` 时冷仓库符号定位与逆向调用者发现会静默退化为空结果。同时，`BootstrapManager` 在首个查询到达时才启动，先阻塞前台最长 5 秒执行逐行无事务 `file_inventory` 写入，再全仓三遍读盘、两遍重复 `Manifest` tree-sitter 解析写入无人消费的 `symbol_hints` 表，严重争抢 SQLite 写锁。

## What Changes

- 移除全部 3 处生产外部命令调用：
  - `db::store_fts::is_process_alive` 改用进程内系统调用（Unix `libc::kill(pid, 0)`，Windows `OpenProcess`）。
  - `filesync::discovery` 引入纯 Rust `ignore` crate，实现 `.gitignore` / `.git/info/exclude` / `.atlasignore` 感知的多核并行与子树定向发现，并直接携带目录项元数据。
  - 新增纯进程内三级候选扫描器（L0 路径词干打分 + L1 `Rayon` + `memchr`/`aho-corasick` SIMD 原生字节扫描与同行声明打分 + L2 每文件 256B `TokenBloom` 位图），替换 `run_rg_candidate_paths`。
- 升级 SQLite Schema 从 V5 至 **V6**：
  - 在 `file_inventory` 新增 `token_bloom BLOB`、`bloom_mtime INTEGER`、`bloom_size INTEGER`，支持单事务批量插入清单与批量回写位图。
  - 移除无人消费的 `symbol_hints` 表、`SymbolHint` API、`KnownGap::SymbolHintsIncomplete` 以及旧 Bootstrap Tier 0.5 / Tier 1 / Tier 2 重复读盘解析。
- MCP `project(action="open")` 激活冷项目后立即异步抢跑轻量批量 Tier 0 清单发现及低优可抢占 `token_bloom` 填充。

## Capabilities

### New Capabilities

- `focus-inprocess-discovery-and-bloom`: 定义零外部二进制依赖的纯进程内文件发现、Schema V6 `file_inventory.token_bloom` 持久化位图以及三级 SIMD 候选扫描契约。

### Modified Capabilities

<!-- 无。 -->

## Impact

- 影响 `crates/atlas-engine/crates/db`（Schema V6、`file_inventory` 批量 API、移除 `symbol_hints`、进程内锁探针）、`crates/atlas-engine/crates/filesync`（引入 `ignore` 替换 `git` 子进程）、`crates/atlas-engine/crates/types`（清理 `SymbolHintsIncomplete`）、`crates/atlas-engine/src/focus`（新增 `candidate_scanner.rs`、重构 `bootstrap.rs` 与 `materialize/structural.rs`）及 `crates/atlas-mcp/src/tools/open_project.rs` / `mod.rs`。
- Schema V6 为主 DDL 演进，遵循 `docs/architecture.md` §6.1，不保留旧版本运行时迁移路径。
