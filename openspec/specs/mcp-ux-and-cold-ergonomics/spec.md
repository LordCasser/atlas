# mcp-ux-and-cold-ergonomics Specification

## Purpose
保障 MCP 工具的推荐查询、Schema 契约、`SymbolSelector` 容错、冷仓库文件路径解析、多行位置定位与超大文件跳过说明端到端自洽，消除 LLM Agent 在未索引冷仓库上的常见交互陷阱。

## Requirements

### Requirement: MCP 工具 Schema、推荐查询与选择器必须端到端自洽且支持冷文件

系统 MUST 保证 MCP 工具输出中的推荐工具名、符号选择器与输入 Schema 严格一致，并 MUST 允许基于文件路径的只读/分析工具在冷仓库中直接解析尚未进入 `files` 表的项目内源码文件。

#### Scenario: `explore` 推荐的后续查询均为真实 V1 工具名与合法参数

- **WHEN** 客户端调用 `explore` 获取符号 dossier 或歧义候选
- **THEN** `recommended_next_queries` 中的 `tool` 字段 MUST 使用已注册的短名（`calls`、`symbol`、`explore`），不得出现已废弃的 `atlas_*` 前缀，且 1-hop `incoming`/`outgoing` 推荐 MUST 不附带会被忽略的 `depth` 参数

#### Scenario: `lifecycle` 与 `branch_diff` 接受 `SymbolSelector` 对象

- **WHEN** 严格校验 JSON Schema 的 MCP 客户端向 `lifecycle` 或 `branch_diff` 传入结构化 `SymbolSelector`（`qualified_name` + `file_path`）
- **THEN** 工具 Schema 的 `symbol` 字段 MUST 通过 `oneOf` 声明接受字符串或 `SymbolSelector` 对象，与 Handler 的 `parse_symbol_input` 行为一致

#### Scenario: `search` 结果可直接拷贝 `symbol_ref` 供后续工具精准定位

- **WHEN** 客户端调用 `search` 获得结果，并将任一结果项的 `symbol_ref`（或带 `"file"` 别名的对象）传入 `symbol`/`calls`/`explore`/`lifecycle`
- **THEN** `search` 每条命中 MUST 包含 1-based `symbol_ref` 对象，且 `SymbolSelector` 反序列化 MUST 同时接受 `file_path` 与别名 `file`

#### Scenario: 冷仓库中按文件路径定位符号、追踪点与文件依赖无需预索引

- **WHEN** 在尚未物化目标文件的冷仓库中调用 `symbol(file_path, line)`、`trace(kind="point"|"variable", file_path=...)` 或 `file_dependencies(file_path=...)`
- **THEN** 系统 MUST 从 `file_inventory` 或经安全校验的项目内磁盘路径解析并登记 `FileId`，触发对应 Focus 物化并返回结果；`symbol(file_path, line)` MUST 使用正确的多行 `(line, column)` 区间包含判定且透传 `SymbolSelector` 避免多余歧义

#### Scenario: 超大文件跳过导致 `search` 为 `partial` 时必须说明真实原因

- **WHEN** `CandidateScanner` 在作用域内扫描完成但因单文件超过 4 MiB 上限跳过若干超大文件
- **THEN** `ScopedSearchResponse` 与 MCP `search` 响应 MUST 在 `coverage.reason` 与 `gaps[].detail` 中明确报告跳过的超大文件数量，且在 `coverage.state == "complete"` 时不再附带冗余的 inventory 提示告警
