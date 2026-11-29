# focus-batch-materialization-and-resolution Specification

## Purpose
通过 Rayon 并行抽取、单事务批量写库、冷文件首写跳过跨表失效、Semi-Naive 增量闭包解析、单 SQL JOIN 图边构造以及冷库小候选集全覆盖 `search` 快路径，大幅降低 Focus 闭包与冷仓搜索的端到端延迟。

## Requirements

### Requirement: Focus 闭包批量物化必须并行提取并单事务提交

系统 MUST 对同一批待物化的 `new_files` 与依赖文件并行执行磁盘读取与 tree-sitter 解析，并将解析事实通过单事务批量写入 SQLite Store；对于 Store 中尚无历史符号与引用记录的冷文件，写入事务 SHALL 跳过跨表失效子查询。

#### Scenario: 多文件闭包批量物化与单事务落盘

- **WHEN** `ClosureEngine` 或 `ScopedSearchService` 在单轮需要物化多个冷文件
- **THEN** 文件读取与语法提取 MUST 并行执行，且结果通过批量单事务提交至 SQLite，与逐文件串行写入产出完全等价的持久化事实

#### Scenario: 冷文件首次写入跳过无效失效扫描

- **WHEN** 一个从未写入过 `symbols` 与 `references_tbl` 的冷文件首次执行 `replace_file_facts`
- **THEN** 事务 SHALL 直接写入新事实并跳过旧跨文件引用失效查询；后续修改同一文件并再次写入时仍 MUST 正常执行跨文件引用失效

### Requirement: 多轮闭包解析必须支持增量求值且与全量重算语义等价

系统 MUST 在同一次多轮 `ClosureEngine::build_closure` 中复用已加载文件的 `ResolutionContext`，仅对新增文件与未稳定引用增量重算，并 MUST 保证最终落盘的 `reference_resolutions` 集合与全量重算一致。

#### Scenario: 两轮扩展闭包增量解析等价

- **WHEN** 对包含跨文件调用与导入的多跳代码图执行 2 轮闭包扩展
- **THEN** 增量解析结果（目标符号、策略、置信度）MUST 与每轮全量重算完全一致，且不会为已加载未变更文件重复构建 `ResolutionContext`

### Requirement: Focus 构图与扩展必须使用集合化批量 SQL 读取

系统 MUST 在 `FocusGraphBuilder::build_for_closure`、`expand_callgraph` 与 `expand_types` 中通过批量 SQL JOIN 或批量 IN 查询获取引用、目标符号与边信息，不得对每条解析边执行 $3N$ 次逐条查询。

#### Scenario: 批量构建闭包调用边与类型边

- **WHEN** 闭包内存在多条已解析调用与类型引用并执行 `build_for_closure`
- **THEN** 系统 SHALL 通过单次批量 JOIN 读取边构建所需字段并写入等价的图边与符号元数据
