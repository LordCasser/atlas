# Change: 加固存储连接池、Bloom 内存缓存与 MCP 运行时并发架构

## Why

在 64,405 文件的 Linux 7.1.0 内核压测与全工作区测试中，发现 5 项深层架构瓶颈：

1. **`StoreReader` 急切打开 8 条只读连接导致 FD 暴涨与高内存占用**：`Store::open_db` 构造即打开 `1 + 8 = 9` 条 SQLite 连接（每条 16 MiB cache 实际高达 128 MiB），导致 `focus_materialize_e2e` 在 macOS 默认 `ulimit -n = 256` 下大面积失败，且拖慢冷启动建库。
2. **64k 文件全仓 `TokenBloom` 每次扫描重复跨 SQLite 反序列化 16.5 MiB**：Linux 7.1.0 全内核未命中搜索耗时 ~110ms，95%+ 消耗在每次查询重复执行 `SELECT ... FROM file_inventory` 读取 64,405 条 256B BLOB 并分配 `Vec<u8>`/`String`。
3. **`QueryRuntime` 单一 `FocusRuntime` 互斥锁阻塞并发只读探测与热区预热**：`is_tier0_complete()`、`detect_access_strategy()` 与 `warm_investigation_files()` 均与耗时数秒的 `FocusRuntime::prepare()` 争抢同一把锁。
4. **`Explore` 热区覆盖判定错位 + N+1 `node_json` 签名查询**：`strategies_for(Explore)` 不含 `TypeGraph`，但 `required_region_coverage(Explore)` 却要求 `RegionCoverage::TYPE`，导致重复 `explore` 永远无法命中 `HotRegionTracker`（Linux 实测耗时 1,152ms）；同时 `calls`/`path`/`impact` 的 `node_json` 对每个返回节点执行独立 `find_symbol_by_id`（最多 500 次 SQL 查询）。
5. **长会话 `ClosureEngine` 内 `ImportResolver` 缓存无界增长**：长驻 MCP 会话中不断累积解析缓存，缺少周期性内存边界控制。

## What Changes

- `db/src/store/mod.rs` & `lifecycle.rs`：`StoreReader` 读连接池改为按需懒打开（优先复用已打开空闲槽位，仅在真实并发读争用时按需打开新槽位，上限 `read_pool_size()`），修正单连接 `cache_kib` 预算计算使总预算不超 64 MiB。
- `db/src/store/mod.rs` & `file_inventory.rs` & `atlas-engine/src/focus/candidate_scanner.rs`：在 `StoreReader` 上引入基于 `inventory_generation: AtomicU64` 失效的紧凑内存 `TokenBloom` 快照缓存（内联 `[u8; 256]`，零每行堆分配），全内核 Bloom 过滤在纯内存中完成。
- `atlas-engine/src/focus/runtime.rs` & `atlas-mcp/src/tools/runtime/query_runtime.rs`：暴露无锁 `tier0_complete: Arc<AtomicBool>`；`QueryRuntime::prepare` 合并为单次加锁；`warm_investigation_files` 改用 `try_lock` 避免阻塞前台查询。
- `atlas-engine/src/focus/runtime.rs` & `atlas-mcp/src/tools/graph/explore.rs` & `mod.rs` & `calls.rs` & `impact.rs`：对齐 `Explore` 的 `required_region_coverage`（`OUTGOING | INCOMING`），`explore` 透传 `symbol_id` 与真实 `catalog_tier`；新增 `batch_node_json` 通过 `find_symbols_by_ids` 消除 N+1 签名查询。
- `atlas-engine/src/focus/engine.rs`：为 `ClosureEngine` 增加闭包计数驱动的周期性 `ImportResolver::clear_caches()` 内存上限保护。

## Impact

- 保持所有公共 MCP 契约、SQLite Schema V6 DDL 与 Focus/Full Index 等价性不变量不变。
- `focus_materialize_e2e` 在 macOS 默认 `ulimit -n = 256` 下预期可稳定通过，Linux 64k 文件全内核 Bloom 过滤延迟预计降至个位数毫秒。
