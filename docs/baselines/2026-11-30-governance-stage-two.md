# Rust 治理重构：第二阶段

基于已推送的 `refactor/rust-governance@5d8f578867425e61bdca1b240cefaf162e95d1c4`。本阶段及后续字符串解码审阅修正已获批准，并以 `1311c8d` 推送至重构分支。第三阶段进度见分阶段计划。

## 实际改动

实例和运行记录仍使用现有 JSON 存储。[records.rs](../../src/instances/records.rs) 集中生命周期字段的类型化读取、写入及判断；`RunStatus` 表达现有运行状态，`InstanceStatus` 增加已有持久化值 `loading` 的类型表示。提交、取消、卸载、观察与 worker 结算路径使用这些适配函数，容量等待与 worker 共享同一个执行归属判断。

适配器仅改动调用者拥有的字段，不将整个记录反序列化再重建。未知扩展字段、历史缺省字段和未来状态值保持原有表示；无法识别的状态不会被当作可执行、已完成或已卸载。历史记录缺少 `active` 时仍按空闲处理。没有引入数据库迁移，也没有修改 CLI/MCP 响应格式、canonical JSON 或产物标识。

worker 原来的 `guest_settled` 同时承担执行结果和清理责任，改为显式 `ExecutionState`。保留以下已有行为：

| 失败发生时的状态 | run 状态 | 容量与清理 |
| --- | --- | --- |
| 命令尚未启动 | `failed` | 本地恢复成功或无需恢复后释放 |
| 命令已启动，尚未确认结束 | `unknown` | 保留容量，实例进入 `cleanup_pending`，请求停止 |
| 已确认命令结束 | `failed` | 本地恢复成功或无需恢复后释放 |
| 本地工作副本恢复失败 | `failed` | 保留容量，实例进入 `cleanup_pending`，请求停止 |

特别保留“执行已结束但恢复失败”的语义：它需要继续清理，但不把 run 改写为 `unknown`。只有后续观察确认终止才释放保留的容量。旧 worker 已不再拥有实例时，不覆盖新执行或取消结果。

沿原调用链核对了任务锁、worker lease、权限复查、事务开始及提交顺序；本阶段没有移动这些边界。适配器不是完整记录 schema，也不承担新的跨模块授权或全仓状态机约束。

## 实际验证

新增 4 项 Rust 测试，覆盖未来/缺失/错误类型状态、扩展字段保留、执行结果与释放责任的区别，以及实际数据库中的失败结算。后者使用隔离子进程，分别验证排队票据和已获执行名额的票据、恢复失败、未确认/已确认清理，以及过期 worker 写入保护。现有实例容量测试补充未来状态、null、数字和缺失状态，均不得释放实例名额。

`instance-lifecycle` 新入口复用三个已有 Apple Container smoke 用例，使用编排器临时目录，并登记到 system 组及容器可靠性能力。它使用已有本地 `an-markdown-review:headless` 镜像，没有下载镜像或运行崩溃/OOM 注入。

| 验收轮次 | 内容与结果 |
| --- | --- |
| `20261130T025439Z-bb273084` | quick、reviews、harness-recovery、registry-upgrade、instance-lifecycle 全部通过。审阅/交回 231.958 秒，恢复 33.133 秒，容量与存储 106.514 秒。所有执行项临时目录清理通过；容器用例结束库存增量为 0。 |
| `20261130T030158Z-de26872c` | 补充“已获执行名额”断言及 capability 引用后，quick 全部通过。Rust 98 项通过、1 项忽略；另执行 8 组 Python 架构检查器用例、8 组验收编排器用例；格式、全目标 Clippy 与 SQLite 构造入口 fixture 全部通过。清理检查通过。 |

执行命令：

```sh
python3 tests/acceptance.py --group quick --check instance-lifecycle --check reviews --check harness-recovery --check registry-upgrade
python3 tests/acceptance.py --group quick
```

第一轮执行期间保持工作树不变。两轮之间仅增强 worker 测试、关联验收 capability 并补充入口文档，生产 Rust 实现及系统用例保持不变。最终 quick 之后仅补充阶段报告与进度文档。

## 证据边界

真实容器用例验证了跨任务 FIFO 与取消、并发加载上限与实例复用、任务图等待后恢复、磁盘耗尽、总输出与日志预算、失败后继续执行和卸载清理。单元测试通过明确的终止观察值验证保留容量，不等于验证所有宿主或容器崩溃时序。

本阶段未执行完整 system 集合、benchmark、压力/进程丢失/OOM 注入、长测或整机重启，也没有性能提升结论。最终全仓验收仍按分阶段计划执行。原始报告、日志和临时注册库仅保存在忽略的 `target/acceptance`，不随源码发布。

## 审阅修正：生命周期字段仅接受字符串

审阅发现 Serde 的枚举解码还接受 `{"unloaded":null}` 等对象，导致畸形记录可能被识别为已卸载或已交付。现将 run status、instance status 和 instance intent 的读取全部先经过 `as_str`，再使用字符串反序列化器；对象形状无法取得状态或执行资格。

回归测试增加 unloaded/delivered/running 对象状态，以及 load/stop/unload 对象 intent，覆盖就绪、执行归属及关闭判断，同时保留合法字符串正向案例。修正后运行 `python3 tests/acceptance.py --group quick --check registry-upgrade`，报告 `20261130T031117Z-85fcbdeb` 全部通过（Rust 99 项通过、1 项忽略）。本次未重跑容器系统用例；前述容器证据属于修正前版本。
