## Why

在控制面与批量物化瓶颈解除后，Atlas 的核心热区演进、万行大文件单函数分析以及图快照刷新仍存在三项结构性短板：
1. `HotRegionTracker` 当前将 `boundary_files` 填入与 `files` 完全相同的集合，未区分核心已物化区与外围边界区，且只记录单一标量 `depth` 而忽略方向（`Outgoing`/`Incoming`/`Type`/`Dataflow`）；后台任务完成的 `built_files` 从未回流进热区，导致多轮探索重复触发不必要的工作；同时 `InvestigationState` 虽被 8 个工具记录却从未反馈至热区预热。
2. `ExtractionMode::LazyDataflow` 虽接收精确的函数级 `window.units` 窗口，却仍对整个文件执行全量符号/词法扫描并为文件内所有函数构建 CFG，仅在最后几行过滤出目标单元，导致万行大文件单函数 `trace` / `lifecycle` / `branch_diff` 耗时与全文件等价。
3. `GraphState::refresh_graph_for_files` 在仅更新 1 个文件时仍调用 `store.list_files()` 全表扫描并深度克隆整个 `GraphSnapshot`；同时冷启动下的 1 跳 `calls` 查询即使无需全仓图算法也会触发图快照装载与拷贝。

## What Changes

- **升级 `HotRegionTracker` 与打通 `Investigation` 预热**：
  - 将 `HotRegion` 拆分为 `core_files`（已完整物化核心区）与 `boundary_files`（导入邻居/待展开边界区），并记录方向覆盖位掩码（`Outgoing` / `Incoming` / `Type` / `Dataflow`）。
  - 在 Focus 调度与排空阶段将 `JobTracker` 已完成的后台 `built_files` 自动回流并合并到对应 `HotRegion`。
  - 将 `InvestigationState` 中的关联文件接入低优 `Recent` 后台预热通道，形成真实的局部工作集。
- **函数级 `LazyDataflow` AST/CFG 裁剪**：
  - 在 `ExtractionMode::LazyDataflow` 下，仅对 `window.units` 覆盖的函数体构建 CFG，并通过 `QueryCursor::set_byte_range`（或受控子树遍历）裁剪无关函数体的数据流与词法分析，同时保持 14 种语言的符号/数据流/CFG 与 Full Index 100% 语义等价。
- **`GraphState` 零拷贝原地刷新与单跳直读**：
  - 在 `db::store::files` 新增 `find_files_by_ids` 批量读取路径，替代 `refresh_graph_for_files` 中的全表 `list_files()`。
  - 在 `GraphState::refresh_graph_for_files` 中临时释放内部持有引用并通过 `Arc::make_mut` 执行原地增量替换，无并发读者时实现零深拷贝。
  - 在 Focus 模式下针对尚未建立图快照的 1 跳 `calls(outgoing/incoming)` 提供基于持久化 Store 索引的轻量读取快路径。

## Capabilities

### New Capabilities

- `focus-hot-regions-and-scoped-dataflow`: 定义真热区核心/边界与方向覆盖追踪、后台成果回流、函数级 `LazyDataflow` 裁剪及 `GraphState` 零拷贝增量刷新契约。

### Modified Capabilities

<!-- 无。 -->

## Impact

- 影响 `crates/atlas-engine/src/focus/runtime.rs`、`crates/atlas-engine/crates/extraction/src/{extract,cfg_builder,lexical,dataflow_builder}.rs`、`crates/atlas-engine/crates/db/src/store/files.rs`、`crates/atlas-mcp/src/tools/runtime/{graph_state,query_runtime}.rs` 及 `crates/atlas-mcp/src/tools/graph/calls.rs`。
- 保持 14 种语言 Full Index vs LazyDataflow 语义 100% 等价与 MCP 外部工具契约不变。
