## MODIFIED Requirements

### Requirement: cold search 终态必须与后台物化的当前事实收敛

系统 MUST 在以下两种情形之一方可对 cold scoped `search` 发布 `coverage.state: "complete"`：
1. 当前 scope 全部文件已在 Store 中具备新鲜结构事实；或
2. 非 `@Decorator` 且非空 `term` 查询在完备 `file_inventory` 上经进程内零假阴性 `TokenBloom`/SIMD 预筛确认精确候选集 $M$，且 $|M|$ 在同步预算上限内并全部完成符号层物化（被排除冷文件已由完整扫描证明不含查询标识符子段）。

对于超预算或 `@Decorator` 等导致首次返回 partial 且携带 deferred file IDs 的请求，若后台 Focus 协调时已无 pending work，系统 MUST 使用同一请求至多重读一次当前 Store，并仅在重读证明完整性时发布 `coverage.state: "complete"`；不得用命中数量猜测完整性。

#### Scenario: 后台在搜索计数后完成

- **WHEN** 重放先读取到 scope 仍有 inventory-only 文件，而后台 Focus 在本轮结果发布前完成这些文件，且协调时已无 pending work
- **THEN** 系统重读同一 search 一次，并基于当前 Store 返回结果与 coverage

#### Scenario: 冷仓库常规符号搜索经零漏报预筛直接证明完整

- **WHEN** 在尚未索引的冷目录执行非 `@Decorator` 非空 `term` 的 scoped `search`，目录 `file_inventory` 发现完整，且进程内零漏报扫描匹配的候选文件数不超过同步上限并全部完成符号提取
- **THEN** 系统 SHALL 直接返回 `coverage.state: "complete"` 与全部命中，无需排入后台任务或返回 `analysis.retry_after_ms`

#### Scenario: 候选超同步上限时维持延迟收敛与单次重读协调

- **WHEN** 冷 scoped `search` 的零漏报候选文件数超过同步上限（或为 `@Decorator` / 空词大目录）而首次返回 partial 并携带 deferred file IDs，而后台 Focus 在本轮结果发布前完成这些文件且协调时已无 pending work
- **THEN** 系统 MUST 重读同一 search 一次，并基于当前 Store 返回结果与 coverage；若后台仅按精确候选文件列表批处理，不得扩散至无关同目录文件

#### Scenario: 全部命中已可见但旧标记仍为 partial

- **WHEN** 第一次执行的结果已包含 scope 中全部匹配项，但它沿用了后台提交前计算的 bounded/inventory 标记
- **THEN** 系统不得仅因旧标记发布 terminal partial；单次重读证明完整时必须返回 complete

#### Scenario: 不按结果数量推断完整性

- **WHEN** 当前结果数量等于 inventory 文件数，但仍有文件缺少 fresh complete structural facts 且未经完备零漏报预筛排除
- **THEN** 系统 MUST 保持 partial，并按现有 pending 或 terminal gap 规则表达不完整性

#### Scenario: 入队失败不是完成证据

- **WHEN** deferred Focus 入队返回错误
- **THEN** 系统 MUST 进入现有 search 错误路径，不得把该错误解释为 zero-pending 或 complete
