## 1. 真·`HotRegionTracker` 与 `Investigation` 预热接通

- [x] 1.1 重构 `HotRegionTracker` 分离 `core_files` 与 `boundary_files` 并引入方向覆盖位掩码（`Outgoing`/`Incoming`/`Type`/`Dataflow`）
- [x] 1.2 将后台 `JobTracker` 完成的 `built_files` 与边界信息回流合并至 `HotRegionTracker`，优化热区命中判定
- [x] 1.3 将 MCP `InvestigationState` 关联文件接入低优可抢占 `Recent` 后台预热通道

## 2. 函数级 `LazyDataflow` AST/CFG 裁剪

- [x] 2.1 在 `extraction` 模块的 `ExtractionMode::LazyDataflow` 中实现按 `window.units` 字节区间裁剪无关兄弟函数体的 CFG 与词法/数据流构建
- [x] 2.2 补充大文件单函数 `LazyDataflow` 与 `Full Index` 语义等价测试及性能验证，覆盖 14 种支持语言夹具

## 3. `GraphState` 零拷贝刷新与 1 跳直读快路径

- [x] 3.1 在 `db::store::files` 新增 `find_files_by_ids` 并在 `GraphState::refresh_graph_for_files` 替代 `list_files()` 全表扫描
- [x] 3.2 在 `GraphState::refresh_graph_for_files` 实现 `Arc::make_mut` 写时复制原地刷新（无并发读者时零深拷贝）
- [x] 3.3 为 Focus 模式下未装载全图时的 1 跳 `calls` 查询提供 Store 直读快路径并与 `GraphEngine` 结果保持完全一致

## 4. 验证

- [x] 4.1 编写 `HotRegionTracker` 边界/方向/回流测试、`LazyDataflow` 大文件等价测试、`GraphState` 零拷贝与 1 跳直读一致性测试
- [x] 4.2 运行 `db`、`extraction`、`focus_materialize`、`atlas-engine` 与 `atlas-mcp` 完整测试套件确认通过
