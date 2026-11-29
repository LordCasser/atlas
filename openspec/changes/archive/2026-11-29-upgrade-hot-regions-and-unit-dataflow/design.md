## Context

前三个变更解决了零外部命令、`TokenBloom` 检索、`blocking`/`warming` 控制面解耦与批量并行物化。本变更聚焦于 Atlas Focus 的核心抽象深化：让 `HotRegion` 真正表达工作集的“核心区 + 边界区 + 方向覆盖”，让 `LazyDataflow` 真正做到函数级粒度而非文件级假按需，并消除图快照增量更新的 $O(|V|+|E|)$ 深拷贝开销。

## Goals / Non-Goals

**Goals:**
- `HotRegionTracker` 精确记录 `core_files`、`boundary_files` 与 `CoverageMask`（`Outgoing`/`Incoming`/`Type`/`Dataflow`），并吸收后台任务完成成果及 `Investigation` 关联文件。
- 万行大文件单函数 `LazyDataflow` 跳过无关函数体的 CFG 与数据流构建，同时在 14 种语言 parity 测试上与 Full Index 保持 100% 一致。
- `GraphState::refresh_graph_for_files` 消除 `list_files()` 全表扫描与无并发读者时的 `GraphSnapshot` 深拷贝。

**Non-Goals:**
- 不引入新的 SQLite 表或修改 Schema V6。
- 不改变 MCP 对外暴露的图查询排序、分数或 JSON 结构。

## Decisions

### 1. 真·`HotRegionTracker` 数据结构与回流机制
- **Decision**:
  - `HotRegion` 维护 `core_files: HashSet<FileId>`、`boundary_files: HashSet<FileId>`、`coverage_mask: RegionCoverage`（bitflags: `OUTGOING | INCOMING | TYPE | DATAFLOW`）与 `depth: usize`。
  - `boundary_files` 仅包含已进入 `ResolutionSymbols` 层或未展开导入邻居、但尚未升格为 `core_files` 的外围文件；当某文件完成 `Structural` 后自动从 `boundary_files` 迁移至 `core_files`。
  - `FocusRuntime::drain_completed_work`（由 `prepare` 和 `drain_materialized_files` 触发）将后台任务完成回报的 `(seed_file_id, built_files, boundary_files, coverage_mask)` 合并入对应 `HotRegion`，避免热区感知停留在前台种子阶段。
  - `InvestigationState` 在记录新聚焦文件时通过非阻塞低优 `Recent` 队列提交受预算限制的后台预热（受前景写抢占控制，不阻断任何前台请求）。

### 2. `ExtractionMode::LazyDataflow` 函数级字节区间裁剪
- **Decision**:
  - 在 `extraction/src/extract.rs` 的 `LazyDataflow` 路径中，先从已有的 `window.units` 计算需要分析的函数体字节区间集合（`Vec<(usize, usize)>`）。
  - 对于 **CFG 构建**（`CfgBuilder`）：直接仅遍历与 `window.units` 字节区间重叠的函数 AST 节点（跳过无关函数的完整 CFG 构建与克隆）。
  - 对于 **Lexical / Dataflow 构建**：
    - 保持模块级声明/导入绑定（以便捕获模块级变量与闭包外层绑定），但对其他无关函数体内部子树直接跳过词法/数据流遍历与 `QueryCursor` 扫描（通过区间过滤器 + `QueryCursor::set_byte_range` 对目标函数区间精准执行），确保目标函数内的每个变量引用、赋值、数据流边与 CFG 边与 Full Index 逐字节等价。

### 3. `GraphState` 零拷贝刷新与 1 跳 Store 快路径
- **Decision**:
  - 在 `Store` 新增 `find_files_by_ids(&[FileId]) -> Result<HashMap<FileId, FileRecord>>`，替代 `GraphState::refresh_graph_for_files` 中的 `store.list_files()`。
  - 在 `GraphState::refresh_graph_for_files` 中，先将 `self.engine = None` 以释放 `GraphState` 内部对 `Arc<GraphSnapshot>` 的第二份强引用，再对 `self.snapshot` 执行 `Arc::make_mut` 原地调用 `replace_files_in_place`（若有并发查询持有读快照，`Arc::make_mut` 自动写时复制保证并发安全；无并发读者时零深拷贝），最后重建轻量 `GraphEngine::new(Arc::clone(snap))`。
  - 对 1 跳 `calls(outgoing|incoming)`，当处于 Focus 模式且 `GraphState` 尚未初始化全图快照时，直接通过 Store 持久化边/符号查询构造等价响应，避免仅为一次 1 跳冷查询装载整库图边。

## Risks / Trade-offs

- **Risk 1**: 某些语言（如 Python/JS/TS/Rust 嵌套闭包、类方法访问外层作用域或模块常量）中，若过度裁剪词法作用域可能丢失自由变量的 binding。
  - **Mitigation**: 保留文件顶层/外层祖先作用域骨架（包含目标 `unit` 字节区间的祖先节点及模块顶层声明），仅裁剪与目标 `unit` 完全不相交的**兄弟函数体**内部节点，并通过全套 14 语言 `pipeline_equivalence` 和 `focus_materialize` parity 测试验证 0 差异。
- **Risk 2**: 1 跳 `calls` Store 快路径若与 `GraphEngine` 返回的边集合、去重、排序或路径字段存在细微差异，可能破坏一致性。
  - **Mitigation**: 仅在严格 1 跳且无高级图过滤时启用，且复用统一的响应构造/排序逻辑并编写与 `GraphEngine` 输出逐字段比对的回归测试。
