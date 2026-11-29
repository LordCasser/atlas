## Tasks

- [x] 1. 将 `StoreReader` 读连接池改为按需懒打开并修正单连接缓存预算
- [x] 2. 为 `StoreReader` 增加 `inventory_generation` 驱动的内存 `TokenBloom` 快照缓存并接入 `CandidateScanner`
- [x] 3. 消除 `QueryRuntime` 在 `is_tier0_complete`、`prepare` 和 `warm_investigation_files` 上的无谓锁争用
- [x] 4. 对齐 `Explore` 热区覆盖掩码、透传 `symbol_id`/`catalog_tier` 并批量化 `node_json` 签名查询
- [x] 5. 为 `ClosureEngine` 增加长会话 `ImportResolver` 周期缓存清理
- [x] 6. 补充针对性单元测试并验证 `ulimit -n 256` 下 `focus_materialize_e2e` 及全工作区测试与 Linux 7.1.0 复测
