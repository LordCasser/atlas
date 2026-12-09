# mcp-multi-project-slots Specification

## Purpose
在单个 `atlas mcp` 进程中支持并发多项目 LRU 槽位管理、无死锁的请求级 `project_path` 隔离路由、强同步排空关闭以及可预测的 SQLite/图快照内存治理，解决多仓库多维护分支场景的进程爆炸与 OOM 问题，同时保持现有单项目客户端与 TUI 完全兼容。

## Requirements

### Requirement: 单进程多项目注册表与事务化容量控制

系统 SHALL 在单个 `atlas mcp` 进程内通过 `ProjectRegistry` 管理多个打开的 `ActiveProject` 槽位，并以 canonicalized 路径作为唯一键。进程 MUST 通过 `--max-open-projects`（默认 `4`，范围 `1..=64`）与 `--max-concurrent-calls`（默认 `4`，范围 `1..=64`）控制槽位容量与并发工具调用数。`ProjectRegistry` 互斥锁内 MUST NOT 执行任何 SQLite I/O 或获取槽位子模块锁。同一路径重复 `open` MUST 复用已有 `Active` 槽位；当新项目打开失败时，系统 MUST NOT 误淘汰已有的正常空闲槽位。

#### Scenario: 同一路径重复打开复用槽位

- **WHEN** 客户端对已打开的项目路径再次调用 `project(action="open", project_path=P, activate=false)`
- **THEN** 系统复用现有槽位并返回 `ok: true`、`reused: true`，不创建新的 `Store` 或后台线程

#### Scenario: 槽位满载时 LRU 淘汰空闲项目且失败可回滚

- **WHEN** 已打开槽位数达到 `max_open_projects` 且存在空闲槽位，客户端打开新项目
- **THEN** 若新项目打开成功，系统同步淘汰最久未使用的空闲槽位；若新项目因路径/坏库等原因打开失败，候选旧槽位 MUST 恢复 `Active` 不被驱逐

#### Scenario: 全槽位繁忙时快速失败

- **WHEN** 已打开槽位数加正在打开槽位数达到 `max_open_projects`，且无任何 `Active` 空闲槽位可淘汰，客户端打开新项目
- **THEN** 系统 MUST NOT 无限阻塞，而应返回 `isError: true`，`content[0].text` 为 JSON：`code: "project_slots_busy"`、`retryable: true`，并报告 `open_slots`、`opening_slots` 与 `max_slots`

### Requirement: 严格单向并发门控与请求级 `project_path` 隔离路由

系统 SHALL 在全部 15 个 MCP 工具的 `inputSchema.properties` 中声明可选字符串参数 `project_path`。服务端 MUST 严格遵守 `semaphore permit → spawn_blocking → ProjectLease` 获取序（严禁在等待并发信号量前持有 `ProjectLease` 或强 `Arc<ActiveProject>`），并为控制面 `project(open|close|list)` 分配独立 `control_gate` 避免被业务慢查询饿死或死锁。项目作用域工具传入 `project_path` 时 MUST 仅在该精确槽位执行且不移动默认槽位；省略 `project_path` 时 MUST 回退默认激活项目；目标未打开时 MUST NOT 隐式自动打开。

#### Scenario: 业务门控满载不阻塞无关项目关闭

- **WHEN** 项目 A 的慢查询占满 `blocking_gate`，客户端同时对项目 B 发送查询与 `project(action="close", project_path=B)`
- **THEN** 排队中的项目 B 查询在拿到 `blocking_gate` 前不持有 `ProjectLease`，`close(B)` 经独立 `control_gate` 立即完成排空并释放项目 B，不发生死锁

#### Scenario: 未打开项目快速失败

- **WHEN** 客户端调用项目作用域工具并传入未打开（或已被 LRU 淘汰）的 `project_path`
- **THEN** 系统返回 `isError: true`，`content[0].text` 为 JSON：`ok: false`、`code: "project_not_open"`、`retryable: false`

#### Scenario: `open` 支持不切换默认项目

- **WHEN** 当前默认激活项目为 A，客户端调用 `project(action="open", project_path=B, activate=false)`
- **THEN** 项目 B 成功打开并进入注册表，默认激活项目仍保持为 A

#### Scenario: `project(action="status")` 查询未打开路径

- **WHEN** 客户端调用 `project(action="status", project_path=P)` 且 P 未打开
- **THEN** 系统返回 `isError: false`，载荷包含 `state: "not_open"`、`code: "project_not_open"`、`open_required: true` 与 `project_path`

### Requirement: `project(action="close")` 同步排空、强句柄释放与软链容错

系统 SHALL 为 `project` 工具提供 `action="close"`（可选 `project_path` 与 `drain_timeout_ms`，默认 `5000` ms，上限 `60000` ms）及 `action="list"`。执行 `close` 时，系统 MUST 先解析目标槽位（支持已删除目录的 `raw_aliases` 及最长存在祖先 canonicalize 容错），若正在 `open` 则返回 `project_busy`，否则原子置为 `Closing` 拒绝新请求，在 `drain_timeout_ms` 内等待前台在途租约归零，随后同步 drop 最后一个 `ActiveProject` 强引用（确保 `FocusRuntime`、`BootstrapManager` 与 `GraphState` 后台线程全部取消并 join、`Weak<Store>` 归零、全部 SQLite 连接关闭，并在 Linux glibc 下触发 `malloc_trim(0)`），**只有在释放完成后才返回 `ok: true`**。

#### Scenario: 空闲项目关闭后句柄与后台线程彻底归零

- **WHEN** 客户端对无在途请求的项目调用 `project(action="close", project_path=P)`
- **THEN** 返回 `ok: true` 时，`Weak<Store>::upgrade()` 为 `None`，该项目关联的 SQLite 连接与全部后台线程均已关闭/join，外部立即删除对应 worktree 目录不会遇到残留句柄占用

#### Scenario: 软链路径目录先删除后仍可正常关闭

- **WHEN** 客户端通过含符号链接的路径（如 macOS `/var/.../wt`）打开项目，目录被外部删除后再用同一原始路径调用 `project(action="close", project_path=...)`
- **THEN** 系统通过别名与祖先 canonicalize 命中对应槽位并完成关闭释放，不发生槽位永久泄漏

#### Scenario: 排空超时不提前返回成功且不产生僵尸槽位

- **WHEN** 项目存在在途查询且在 `drain_timeout_ms` 内未结束
- **THEN** `close` MUST 恢复该槽位为 `Active` 状态并返回 `isError: true`、`code: "project_busy"`、`retryable: true`，绝不提前返回 `ok: true`

### Requirement: `resume_query`、`tasks(query_id)`、MCP Tasks 与 MRTR 严格项目绑定且不阻塞关闭

系统 MUST 在创建 query snapshot 时登记 `query_id` 归属项目。`resume_query` 与携带 `query_id` 的 `tasks` 调用在传入不匹配 `project_path` 时 MUST 拒绝并返回 `code: "project_mismatch"`、`retryable: false`；省略 `project_path` 时 MUST 路由至创建该 snapshot 的原项目。MCP Query Tasks 与 MRTR 删除确认 MUST 仅保存 `(project_root, Weak<ActiveProject>)` 并在每次实际执行时门内按需获取瞬时租约，不得在等待期间长期持有强引用阻塞 `close`。

#### Scenario: `resume_query` 或 `tasks(query_id)` 路径不匹配被拒绝

- **WHEN** `query_id` 属于项目 A，客户端调用 `resume_query(query_id=..., project_path=B)` 或 `tasks(query_id=..., project_path=B)`
- **THEN** 系统返回 `isError: true`，`content[0].text` 为 JSON：`code: "project_mismatch"`、`retryable: false`

#### Scenario: 未决 MCP Task 或 MRTR 确认不阻止显式关闭

- **WHEN** 项目 A 存在轮询等待中的 MCP Task 或挂起的 MRTR 删除确认，客户端调用 `project(action="close", project_path=A)`
- **THEN** `close` 在当前单步执行结束后立即排空并释放项目 A，后续 Task 轮询或确认兑现检测到原实例已关闭并优雅失败

### Requirement: 可配置 SQLite 内存预算与 epoch 隔离的空闲快照软回收

系统 SHALL 为 `db::Store` 提供 `StoreOpenOptions`，并由 `atlas mcp` 经 `--sqlite-cache-mb`（默认 `16`，范围 `4..=512`）、`--sqlite-mmap-mb`（默认 `64`，范围 `0..=1024`，`0` 禁用 mmap）和 `--idle-snapshot-evict-secs`（默认 `300`，`0` 禁用）透传至新建 `Store` 与空闲回收机制。CLI `atlas index`/`sync` MUST 保持原有默认 SQLite 缓存与 mmap 预算不受影响。`GraphState` 软回收 MUST 递增 `epoch` 并同步复位 `LazyRefreshQueue`，防止陈旧后台图重建回写覆盖或永久锁死 `rebuild_in_progress`。

#### Scenario: `--sqlite-mmap-mb 0` 禁用写连接和读池 mmap

- **WHEN** 以 `--sqlite-cache-mb 16 --sqlite-mmap-mb 0` 打开 SQLite Store
- **THEN** 写连接与读连接池均应用 `16 MiB` 预算与 `mmap_size = 0`，且 `project(action="status")` 汇报真实预算

#### Scenario: 空闲槽位自动软回收且不破坏后续图重建

- **WHEN** 打开槽位空闲时长超过 `idle_snapshot_evict_secs` 且无在途请求
- **THEN** 系统递增 `GraphState` epoch、清空内存 `GraphSnapshot` 与 `InventoryScanCache`、复位 `LazyRefreshQueue` 并执行 `PRAGMA shrink_memory`；后续查询与增量写入仍可正常重建图快照且不被陈旧后台重建覆盖
