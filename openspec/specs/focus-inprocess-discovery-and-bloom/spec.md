# focus-inprocess-discovery-and-bloom Specification

## Purpose
在完全不依赖外部 CLI 二进制（`rg`/`git`/`kill`）的前提下，通过纯 Rust `ignore` 发现、持久化 256 字节双模式 `TokenBloom`（Schema V6）与进程内 SIMD/Rayon 扫描，为冷仓库提供确定性、可剪枝、零子进程的文件与候选发现能力。

## Requirements

### Requirement: 生产路径不得依赖外部二进制子进程进行文件发现、候选扫描或锁探针

系统 MUST 完全在进程内使用纯 Rust 实现文件发现、冷候选扫描与文件锁进程存活检测，不得在生产路径调用 `rg`、`git` 或 `kill` 等外部 CLI 二进制。

#### Scenario: 无外部工具环境冷启动发现与候选扫描

- **WHEN** 运行环境 `PATH` 中不存在 `rg`、`git` 或 `kill` 可执行文件
- **THEN** 文件发现、锁存活检测、冷符号候选发现与逆向引用候选发现 SHALL 全部正常完成，不得静默返回空结果或因缺失外部命令失败

#### Scenario: 文件发现遵循忽略规则与子树作用域

- **WHEN** 项目目录包含 `.gitignore`、`.atlasignore` 或内置排除目录（如 `.git`、`target`、`node_modules`），且调用方请求指定 `scope`
- **THEN** 进程内发现器 MUST 忽略被排除路径并仅返回受支持源码语言文件，且在指定子目录 `scope` 时直接从该子树开始遍历

### Requirement: SQLite Schema V6 必须持久化 `file_inventory.token_bloom` 并移除 `symbol_hints`

系统 MUST 将 `CURRENT_SCHEMA_VERSION` 升级至 `6`，在 `file_inventory` 表中持久化 `token_bloom`、`bloom_mtime`、`bloom_size`，并移除未在生产查询路径使用的 `symbol_hints` 表与相关接口。

#### Scenario: 批量写入文件清单与位图

- **WHEN** Bootstrap 或冷范围搜索写入一批新发现的文件或更新其 `token_bloom`
- **THEN** 系统 MUST 在单个 SQLite 事务内完成批量持久化，且 `mtime`/`size` 未变化时保留已有 `token_bloom`

#### Scenario: 旧版本数据库拒绝静默迁移

- **WHEN** 打开已有的 Schema V5 非空数据库
- **THEN** `Store::init_schema` MUST 按既有契约拒绝初始化并提示删除 `.atlas/atlas.db` 重建

### Requirement: 进程内三级候选扫描与 `TokenBloom` 必须保持零假阴性

系统 MUST 通过 L0 路径词干加权、L1 `Rayon`+SIMD 原生字节复核与 L2 持久化 256 字节双模 `TokenBloom`（精确标识符 + 3-gram）定位冷候选文件；对缺失或过期位图、非 UTF-8 遗留编码文件及非函数类型声明均不得漏报。

#### Scenario: 定位非函数声明与限定名符号

- **WHEN** 在冷仓库查询 `struct`、`class`、`interface`、`enum`、`type`、`const` 或 `Foo::bar` 等符号
- **THEN** 进程内扫描器 SHALL 识别定义所在文件并将其排序高于仅含 `import`/调用的消费方文件，不得因缺少括号后缀而漏检

#### Scenario: `TokenBloom` 过期或非 UTF-8 编码文件不产生假阴性

- **WHEN** 某文件 `mtime` 或 `size` 变化导致位图过期，或文件采用 GBK/Windows-1252 遗留编码
- **THEN** 候选扫描器 MUST 对该文件回退至解码/实时字节复核，不得将其错误排除

### Requirement: 打开冷项目应异步启动轻量清单预热而不阻塞 `open`

系统 SHALL 在 `project(action="open")` 激活无持久化事实的冷项目后立即异步启动非阻塞轻量 Tier 0 清单发现与低优可抢占 `token_bloom` 填充，且 `open` 响应本身 MUST 立即返回而不等待扫描完成。

#### Scenario: 冷项目打开即时返回并后台就绪清单

- **WHEN** 客户端对空 `.atlas/` 项目调用 `project(action="open")`
- **THEN** `open` 调用立即返回成功，同时后台轻量发现线程在单事务批量写入 `file_inventory` 后可被后续首个查询直接复用
