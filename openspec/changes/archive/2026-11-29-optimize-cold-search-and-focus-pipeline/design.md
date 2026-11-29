## Context

在完成纯进程内文件发现 + `TokenBloom` / SIMD 扫描器与 `blocking`/`warming` 控制面解耦之后，冷目录 `search` 与多文件 Focus 闭包本身的计算与存储 I/O 成为主要延迟来源。当前 `COLD_SEARCH_MAX_SYNC_LAZY_FILES = 2` 强制绝大多数冷目录搜索走后台延迟 + 重试；而 Focus 内部的串行单文件事务、重复全量闭包解析与 $3N$ SQL 建边进一步放大了多文件闭包的耗时。

## Goals / Non-Goals

**Goals:**
- 冷仓库常规符号 `search` 在命中候选 $\le 32$ 且目录发现完整时单次同步返回 `complete`，无需触发后台任务与重试票据。
- 同轮闭包物化通过 Rayon 并行提取 + 单事务批量写库显著降低 SQLite `fsync`/事务开销与冷文件无效失效扫描。
- 多轮闭包扩展通过 Semi-Naive 增量解析保持与全量重算完全一致的 `reference_resolutions` 结果，同时避免重复构建 `ResolutionContext` 和重复解析 S1–S5 已定引用。
- 消除 `FocusGraphBuilder::build_for_closure` 的 $3N$ SQL 查询和 `expand_callgraph`/`expand_types` 的冗余查询。

**Non-Goals:**
- 不改变 `ScopedSearchService` 公共输入/输出类型与 MCP `search` JSON Schema。
- 不改变 `HotRegionTracker` 或 `LazyDataflow` 内部 AST 裁剪（由下一个独立变更 `upgrade-hot-regions-and-unit-dataflow` 承担）。

## Decisions

### 1. 冷 `ScopedSearch` 完备性证明条件
- **Decision**: 仅在同时满足以下全部条件时，允许冷非 `@Decorator` scoped search 返回 `SearchCoverage::Full`（`complete`）：
  1. `term` 非空且不是 `@Decorator` 查询；
  2. 当前 `scope` 的 `file_inventory` 发现完整（`!inventory_truncated`，未触及 discovery limit）；
  3. 进程内 `candidate_scanner` 对 scope 内全部缺失符号层的冷文件执行零假阴性预筛（路径组件匹配 + 有效 `token_bloom` 过滤 + 原始字节/解码子串复核），得到精确候选集合 $M$；
  4. $|M| \le \text{COLD\_SEARCH\_SYNC\_CANDIDATE\_CAP}$（默认 `32`），且所有 $M$ 中文件的符号定义层（`ResolutionSymbols`）均在同步预算内成功提取并落盘（失败或跳过则视为不完整，降级为 partial）。
- **Rationale**: 若某冷文件既不在路径组件上也不在解码后源码字节流中出现查询词的各个标识符子段，则 tree-sitter 不可能从中提取出匹配该查询词的符号（`@Decorator` 除外，因为装饰器语法/属性语义不能仅靠裸字面量简单判定）。因此排除未命中文件在数学上无漏报，无需把全目录 500 个无关文件全部 tree-sitter 化即可证明 `complete`。
- **Fallback**: 当 $|M| > 32$、`term.is_empty()`、`@Decorator`、目录发现被截断或同步提取预算耗尽时，仅将**实际未物化的相关冷文件**入队后台纯文件批次提取（移除 `enqueue_file_focus_warm` 中的 `SameDirectory` 100 文件扩散），并完整保留 `mcp-focus-search-convergence` 的单次重读协调机制。

### 2. Rayon 并行提取 + 单事务批量落盘 + 冷文件快路径
- **Decision**:
  - `LazyStructuralService::materialize_structural_batch` / `materialize_resolution_symbols_batch` 将磁盘读取与 tree-sitter 提取放入 Rayon 并行阶段（尊重 `LazyBudget` 取消检查），将 SQLite 写入收敛为单次 `Store::replace_file_facts_batch_with_invalidation` 或 `Store::upsert_resolution_symbols_batch` 事务。
  - `Store::replace_file_facts_tx` 在执行 4 条跨表失效子查询前先用单条轻量存在性检查（`SELECT EXISTS(SELECT 1 FROM symbols WHERE file_id = ?1) OR EXISTS(SELECT 1 FROM references_tbl WHERE file_id = ?1)`）判定是否为首次写入的冷文件；若无旧符号且无旧引用则直接跳过失效子查询。
  - `LazyStructuralService` 在构造时缓存 `canonical_project_root: PathBuf`；在 Schema V6 中 Fresh 的完整结构层不再因单行 `struct Foo;` / `trait Marker {}` 而重读磁盘源码。

### 3. Semi-Naive 增量闭包解析与集合化建边
- **Decision**:
  - 在 `ClosureEngine::build_closure` 生命周期内维护 `ClosureResolutionCache`：保存已构建的 per-file `ResolutionContext` 以及上一轮已以 S1–S5 稳定解析的 `reference_id` 集合。
  - 后续迭代仅对新增文件构建 `ResolutionContext`，并只重算（a）新增文件内的全部引用，以及（b）存量文件中尚未解析或仅由低置信启发式（S6）解析的引用。
  - 在 `db::store::reference_resolutions` 新增单条 SQL JOIN 方法，一次返回闭包边所需 `(reference_id, source_file_id, source_symbol_id, target_symbol_id, target_file_id, reference_kind, strategy, confidence)`，消除 `FocusGraphBuilder::build_for_closure` 的 $3N$ 查询；同时合并 `expand_callgraph` / `expand_types` 中对 `symbols` 的重复查询。

## Risks / Trade-offs

- **Risk 1**: 现有 `handler_regression.rs` 与 `search.rs` 中部分回归测试假设 3~36 个冷文件因旧阈值 `2` 而触发 partial/deferred 路径。
  - **Mitigation**: 更新受新快路径有意改变的 35/36 文件断言以验证新的 `complete` 完备性，同时保留并补充超过同步候选上限（或注入更小同步预算）的回归测试，确保 `mcp-focus-search-convergence` 竞态重读和 `closure_boundary` 语义持续受测试保护。
- **Risk 2**: Semi-Naive 增量解析如果漏掉因新文件加入而改变 S1–S5 优先级的边，可能产生与全量解析不一致的结果。
  - **Mitigation**: 仅固定“高置信且不依赖未加载文件竞争”的已定解析（同文件/已加载显式导入精准匹配），任何跨文件同名歧义、未解析引用、通配导入或 S6 启发式引用均在下一轮重新求值；并编写多轮增量 vs 全量重算的等价性单测严格比对。
