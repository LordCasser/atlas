## 1. 冷 `ScopedSearch` 完备快路径与有界入队

- [x] 1.1 更新 `ScopedSearchService::seed_file_inventory_from_scope` 使用子树元数据发现与单事务批量 `insert_file_inventory_batch`
- [x] 1.2 为非 `@Decorator` 且非空 `term` 的冷查询接入进程内 `TokenBloom`/SIMD 零漏报候选预筛与 Rayon 批量符号层提取（候选数 ≤ 32 且目录完整时直接返回 `SearchCoverage::Full`）
- [x] 1.3 更新 `FocusRuntime::enqueue_file_focus_warm` 移除 `SameDirectory` 100 文件扩散，改为仅对超上限待物化文件执行有界批次提取

## 2. 多核并行批量物化与冷文件免失效落盘

- [x] 2.1 在 `db::store::mod` 实现冷文件首次写入跳过 4 条跨表失效子查询的快路径，并新增单事务 `upsert_resolution_symbols_batch`
- [x] 2.2 在 `LazyStructuralService` 与 `ClosureEngine` 将同轮 `new_files` 与 `dependencies` 切换为 Rayon 并行提取 + 单事务批量写库
- [x] 2.3 在 `LazyStructuralService` 缓存 `canonical_project_root` 并优化 `has_structural_layer` / `has_complete_type_ranges` 消除不必要的单行类型磁盘重读

## 3. Semi-Naive 增量解析与集合化建边

- [x] 3.1 在 `resolution` 与 `ClosureEngine` 实现跨迭代 per-file `ResolutionContext` 复用与增量引用重算，并验证与全量重算结果完全等价
- [x] 3.2 在 `db::store::reference_resolutions` 与 `FocusGraphBuilder` 新增单条 SQL JOIN 批量读取解析边，消除 `build_for_closure` $3N$ 查询并合并 `expand_callgraph` / `expand_types` 重复查询

## 4. 验证

- [x] 4.1 编写 Semi-Naive 增量解析等价性、冷文件免失效写入、集合化建边及冷 `ScopedSearch` 完备快路径/超上限收敛的单元测试与回归测试
- [x] 4.2 更新受有意快路径影响的 `handler_regression.rs` 与 `search.rs` 测试并完整通过 `db`、`resolution`、`atlas-engine` 与 `atlas-mcp` 套件
