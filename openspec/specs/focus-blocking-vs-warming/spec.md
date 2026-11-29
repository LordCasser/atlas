# focus-blocking-vs-warming Specification

## Purpose
分离 Focus 运行时中阻塞本次查询终态的 `pending_closure_ids` 与推测性后台预热 `warming_closure_ids`，结合 `Condvar` 事件唤醒、前台协作写抢占与轻量符号探测，消除冷仓库单文件/单跳出向查询的人为阻塞与重复准备。

## Requirements

### Requirement: 查询阻塞型后台作业与热区预热型作业必须分离

系统 MUST 在 `FocusResult` 中区分阻塞当前查询终态的 `pending_closure_ids` 与仅服务后续热区扩展的 `warming_closure_ids`。仅当后台作业直接决定本次查询结果的完整性或可用性时，系统 SHALL 将其纳入 `pending_closure_ids` 并触发 `analysis.retry_after_ms` 与 18 秒交互等待窗口。

#### Scenario: 前台已完备的单文件或单跳出向查询立即返回终态

- **WHEN** 在冷仓库调用 `symbol(view="detail")`、`trace(kind="point")`、`calls(direction="outgoing")`、`lifecycle` 或 `branch_diff`，且前台最小闭包（含单函数数据流）在预算内完成
- **THEN** 响应 MUST 直接返回完整终态结果且不含 `analysis.retry_after_ms`，推测性后台扩展作业通过 `warming_closure_ids` 异步执行而不扣留本次结果

#### Scenario: 跨文件逆向或多跳查询继续保持严格终态门限

- **WHEN** 在冷仓库调用 `calls(direction="incoming")`、`calls(direction="both", depth>1)`、`explore`、`impact`、`path` 或跨文件 `trace(kind="variable")`
- **THEN** 其跨文件闭包扩展作业 MUST 保持在 `pending_closure_ids` 中，由现有 18 秒窗口与 `resume_query` / MCP Tasks 机制收敛后才发布结果

### Requirement: 冷符号种子定位不得盲取单一未验证候选且不得重复执行 Focus 准备

系统 MUST 对冷符号候选通过轻量符号探测确认真实定义文件，不得把 `FocusSeed::Symbol` 盲目锁死到首个消费方文件；同一 MCP 工具请求内 MUST 复用首次 Focus 准备结果，且 `ClosureEngine` 在 0 轮前台闭包中 MUST 只执行一次带可见性过滤的 scoped resolution。

#### Scenario: 非函数类型或高消费频次符号冷定位

- **WHEN** 在冷仓库按名称查询一个被多个文件引用的结构体或函数，且扫描返回的首个文件仅包含导入/引用
- **THEN** 种子定位 SHALL 跳过仅含引用的消费方文件并定位到真实定义文件

#### Scenario: 单次冷工具调用不执行冗余解析与双次准备

- **WHEN** 冷仓库首次调用 `calls` 或 `symbol(view="detail")`
- **THEN** 前台 0 轮闭包 SHALL 仅执行一次 scoped resolution，且 handler 不得在同一请求内对同一意图连续触发两次完整 `prepare_focus_query_with_roots`

### Requirement: 后台调度与前台等待必须采用事件驱动唤醒与协作抢占

系统 MUST 使用条件变量（`Condvar`）唤醒后台 `FocusScheduler` 线程和前台 `settle_focus_response` / `wait_for_dataflow` 等待方，并 MUST 在前台 Focus 准备期间通过 `ProjectWriteCoordinator` 通知低优后台预热与 Bootstrap 在检查点协作让路。

#### Scenario: 后台闭包完成后前台即时唤醒重放

- **WHEN** `settle_focus_response` 正在等待一个 `blocking` 后台闭包完成
- **THEN** 后台 `JobTracker::mark_done` 调用后前台 SHALL 在毫秒级立即唤醒重放，无需等待 500ms 调度器空转或 50ms 固定轮询间隔
