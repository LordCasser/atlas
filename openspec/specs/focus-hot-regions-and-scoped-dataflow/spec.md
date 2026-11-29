# focus-hot-regions-and-scoped-dataflow Specification

## Purpose
将 `HotRegionTracker` 升级为区分核心区/边界区与方向覆盖位图并吸收后台成果与 `Investigation` 预热的语义热区控制器，同时在 `LazyDataflow` 下执行函数级字节区间裁剪，并为 `GraphState` 提供零拷贝刷新与 1-hop Store 直查快路径。

## Requirements

### Requirement: HotRegionTracker 必须区分核心区与边界区、追踪方向覆盖并吸收后台成果

系统 MUST 在 `HotRegionTracker` 中分别维护已完整物化的 `core_files` 与外围待扩展的 `boundary_files`，记录方向覆盖位掩码（`Outgoing`、`Incoming`、`Type`、`Dataflow`），并 MUST 将后台完成闭包物化的文件回流合并至对应热区。

#### Scenario: 后台闭包完成后热区覆盖自动更新

- **WHEN** 一个后台闭包作业完成多个文件的结构物化并标记为完成
- **THEN** 下次热区状态排空或查询准备时，这些文件 MUST 自动合并入对应热区的 `core_files` 并更新方向覆盖位掩码

#### Scenario: 方向覆盖不足时不会误判热区命中

- **WHEN** 某文件热区仅覆盖 `Outgoing` 方向，随后收到该符号的 `Incoming` 调用查询
- **THEN** `HotRegionTracker` MUST 识别 `Incoming` 方向未覆盖，不得误判命中而跳过逆向调用者扩展

### Requirement: LazyDataflow 必须按目标函数窗口裁剪无关函数体且与全量提取语义等价

系统 MUST 在 `ExtractionMode::LazyDataflow` 下仅对 `window.units` 覆盖的目标函数体构建 CFG 与函数内数据流，跳过同一文件中无关兄弟函数体的重计算，同时 MUST 保证目标函数产生的符号、绑定、数据流边与 CFG 与 `ExtractionMode::Full` 完全一致。

#### Scenario: 多函数大文件单函数数据流裁剪等价

- **WHEN** 对包含数十个独立函数的源文件以 `ExtractionMode::LazyDataflow` 仅提取其中 1 个目标函数（含嵌套闭包或模块级常量引用）
- **THEN** 系统 SHALL 跳过其余兄弟函数体的 CFG 与数据流构建，且目标函数的最终数据流边、变量绑定与 CFG 节点/边 MUST 与 `ExtractionMode::Full` 完全一致

### Requirement: GraphState 增量刷新必须避免全表文件扫描与无竞争深拷贝

系统 MUST 仅按变更的 `file_ids` 批量读取文件元数据，并在无并发快照读者时通过 `Arc::make_mut` 原地更新 `GraphSnapshot`，不得每次单文件刷新都扫描整张 `files` 表或无条件深度克隆整张图快照。

#### Scenario: 单文件更新原地增量刷新

- **WHEN** `GraphState` 已持有已构建快照且无其他外部强引用，并对单个变更 `FileId` 调用 `refresh_graph_for_files`
- **THEN** 系统 SHALL 仅按该 `FileId` 查询文件记录并在原 `GraphSnapshot` 内存上就地替换该文件的节点与边，不执行全表 `list_files()` 与整图克隆
