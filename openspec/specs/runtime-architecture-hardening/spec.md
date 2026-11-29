# runtime-architecture-hardening Specification

## Purpose
规范 Atlas 运行时底层资源与并发架构加固要求：通过按需懒打开 SQLite 只读连接池与总缓存预算控制消除文件描述符耗尽与内存膨胀，引入写入代际失效保护的内存 `TokenBloom` 快照缓存消除重复全表 BLOB 反序列化，并收敛 MCP/Focus 锁争用、热区覆盖掩码、N+1 批查询与长会话解析器缓存上限。

## Requirements

### Requirement: SQLite 读连接池必须按需懒打开且遵守总缓存预算

系统 MUST 将 `StoreReader` 的只读 SQLite 连接池实现为按需懒打开模式：单线程或低并发场景仅打开实际所需的只读连接，并发读争用时再按需扩展至 `read_pool_size()`，并 MUST 保证总只读页缓存预算不随核数超额倍增。

#### Scenario: 打开数据库时不急切打开全部只读连接

- **WHEN** 调用 `Store::open_db` 打开文件数据库并仅执行单线程查询
- **THEN** 读连接池 MUST 仅打开 1 条只读连接而非急切创建全部 `read_pool_size()` 条连接，从而显著降低文件描述符占用

#### Scenario: 并行读时自动扩展至多槽位并发执行

- **WHEN** 多个线程并发调用 `StoreReader` 查询接口
- **THEN** 读连接池 MUST 按需打开并分配空闲槽位连接，保持 WAL 模式下的并行读取吞吐

### Requirement: 进程内 `TokenBloom` 扫描必须复用代际失效的内存快照缓存

系统 MUST 在 `StoreReader` 上维护由 `file_inventory` 写入代际号（`AtomicU64`）保护的内存 `TokenBloom` 扫描缓存；任一 `file_inventory` 增删改或 Bloom 回填操作 MUST 原子递增代际号以保证零脏读。

#### Scenario: 连续扫描命中内存快照且修改清单后自动失效

- **WHEN** 在未修改 `file_inventory` 的情况下连续多次执行 `scan_candidates`，随后写入新的清单行或更新 Bloom
- **THEN** 连续扫描 MUST 复用内存快照而无需重复从 SQLite 反序列化全部 BLOB，写入后下次扫描 MUST 自动重建并观察到最新行

### Requirement: 运行时控制面不得因探测或预热阻塞并发查询且需保持热区与批量查询高效性

系统 MUST 保证 `is_tier0_complete` 探测无锁、推测性 `Investigation` 预热不阻塞并发前台请求、`Explore` 热区覆盖掩码与其策略一致以支持热区复用，并 MUST 对图节点渲染的符号签名采用批量查询而非 N+1 单条查询。

#### Scenario: 重复 `explore` 同一已预热符号命中 `HotRegionTracker`

- **WHEN** 某符号已完成 `Explore` 对应的 `OUTGOING | INCOMING` 闭包覆盖后再次收到 `explore` 请求
- **THEN** `HotRegionTracker` MUST 识别方向覆盖已满足并复用热区，不再重复排入冗余后台扩展闭包

#### Scenario: 图工具节点渲染通过单次批量查询获取签名

- **WHEN** `calls`、`impact` 或 `path` 返回多个图节点
- **THEN** MCP 渲染路径 MUST 使用批量符号查询获取签名，而非为每个返回节点单独执行一次 `find_symbol_by_id`
