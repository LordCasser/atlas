## Tasks

- [x] 1. 修复 `dossier` 推荐工具名/参数及 `tool_schemas.rs` 中 `explore` 描述与 `lifecycle`/`branch_diff` `oneOf` schema
- [x] 2. 为 `SearchHit` 补充 `symbol_ref`，为 `SymbolSelector.file_path` 增加 `file` 别名，统一 `calls` 候选行号一致性
- [x] 3. 修复 `symbol(file_path, line)`、`trace(point|variable)`、`file_dependencies` 冷文件解析与多行范围判定
- [x] 4. 为 `CandidateScanOutput` / `ScopedSearchService` 增加 `oversized_skipped` 精确说明并清理完全覆盖时的噪音告警
- [x] 5. 修复 `JobRuntime::prune_expired_snapshots` 下溢风险并为 `Investigation` 集合加上界
- [x] 6. 补充针对性单元/集成回归测试并验证 `dossier`、`atlas-engine`、`atlas-mcp` 全通过
