## Context

冷仓库首查需要两项基础能力：快速列出受 `.gitignore` / `.atlasignore` 约束的源码文件清单，以及在尚未建立全仓符号表前快速筛出可能定义或引用某符号的候选文件。此前 Atlas 通过派生 `git` 与 `rg` 外部二进制完成这两项工作，导致跨平台管道挂起、无 `rg` 静默失效和高达数秒的进程/轮询开销。与此同时，SQLite 中的 `symbol_hints` 表由 Bootstrap Tier 1 耗费全量 tree-sitter 解析填充，却在生产路径中零消费。

## Goals / Non-Goals

**Goals:**

- 彻底消除生产代码中对 `rg`、`git`、`kill` 等外部二进制的 `Command::new` 调用。
- 使用纯 Rust `ignore` crate 实现子树定向并行文件发现，并以单事务批量写入 `file_inventory`。
- 升级至 Schema V6，以 256 字节双模 `TokenBloom`（精确标识符 + 3-gram）替代 `symbol_hints`，在零假阴性前提下覆盖精确符号定位、子串搜索与逆向调用者候选发现。
- 在 `project(action="open")` 时即异步启动非阻塞轻量 Tier 0 发现，缩短首查冷等待。

**Non-Goals:**

- 本变更暂不修改 `FocusRuntime::prepare` 的 `blocking` / `warming` 拆分逻辑与 `ScopedSearchService` 完备判定（归属后续独立变更）。
- 不引入应用层双 Store，不编写 Schema V5 → V6 的运行时迁移补丁。

## Decisions

### 1. 纯 Rust `ignore::WalkBuilder` 替换 `Command::new("git")`

- 使用 `ignore::WalkBuilder::new(walk_root)` 开启 `git_ignore(true)`、`git_exclude(true)`、`git_global(false)`、`require_git(false)`，并显式加载 `.atlasignore` 与内置 `ALWAYS_EXCLUDE_DIRS` 剪枝。
- 当调用方提供单一明确的子目录 `scope`（如 `src/foo`）且无反向排除规则冲突时，直接以 `root.join(scope)` 作为遍历起点，避免扫描全仓目录树。
- 在 `WalkBuilder` 遍历回调中直接消费操作系统目录项 `DirEntry::metadata()` 组装 `DiscoveredFile`，减少额外 `stat()` 调用。

### 2. 256B 双模 `TokenBloom` 编码与零假阴性规则

- 固定 `256` 字节（`2048` 比特，小端 `[u64; 32]`），写入 `file_inventory.token_bloom`，并同步记录 `(bloom_mtime, bloom_size)`。
- 词法切分直接扫描原始 UTF-8 字节流中的标识符段（ASCII 字母数字/`_`/`$` 及非 ASCII 字节），做 ASCII 小写折叠；非合法 UTF-8 遗留编码文件经 `workspace::decode_source` 解码后再切分。
- 每个唯一小写 token 写入 `TOK` 指纹（$k=4$ 位），长度 $\ge 3$ 的 token 同时写入所有连续 3 字节 `TRI` 指纹（$k=4$ 位）。
- 查询端仅当 `token_bloom` 存在且 `(bloom_mtime, bloom_size) == (mtime, size)` 时才启用位图裁剪；缺失或陈旧的条目必须放行进入实时字节复核，保证绝对零假阴性。

### 3. 三级进程内候选扫描器（L0 → L1 → L2）

- **L0 路径词干快筛**：按 camelCase / snake_case 归一化路径与文件名 stem，对同名模块/类文件加权。
- **L1 Rayon + `memchr::memmem` / `aho-corasick` 并行字节复核**：对未排除的文件并行扫描（接入 `CancelCheck` 与预算上限），校验词边界并在命中行上下文中即时打分区分声明行、导入行与普通引用行，彻底解决原 `\bName\s*\(` 对类型/结构体/枚举/常量漏检的问题。
- **L2 持久化 `TokenBloom`**：在后台低优线程批量填充，并在 L1 实时扫描文件时顺带回写缺失位图。

### 4. 删除 `symbol_hints` 与瘦身 `BootstrapManager`

- Schema V6 直接移除 `symbol_hints` 表与相关存储/类型代码。
- `BootstrapManager` 精简为：Tier 0（批量单事务 `file_inventory`）→ Tier 1（低优批量 `token_bloom`，前台活跃时通过原子标志主动让路）。

## Risks / Trade-offs

- [Schema V6 要求重建 `.atlas/atlas.db`] → 遵循仓库既定策略（`docs/architecture.md` §6.1），`init_schema` 与 `atlas doctor` 给出明确重建引导。
- [极少数无 `.git` 仓库中未忽略的构建产物目录] → 保留 `ALWAYS_EXCLUDE_DIRS`（如 `target`、`node_modules`、`.atlas`、`dist`、`build`）过滤目录。
- [极短 1–2 字符子串搜索无法使用 3-gram 位图] → 规则限定长度 `< 3` 的子串搜索跳过 trigram 过滤直接进 L1 SIMD 复核，精确匹配仍使用 `TOK` 位。
