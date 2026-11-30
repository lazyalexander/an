# Rust 治理重构：第三阶段

基于 `refactor/rust-governance@1311c8d`。本阶段已完成本地实现和指定验收，审阅未发现需要修正的问题，已获准推送。

## 交付内容

- attempt 状态读取只接受字符串；对象形状枚举、缺失、null、数组、数字和未来状态不能取得完成、重试或关闭资格。调度、模型及停止路径通过类型化状态写入方法更新已有字段。
- 清理目标集中为 Done、Failed、Cancelled、AuthorizationExpired 四种内部类型；进入待清理和恢复目标使用统一函数。清理未完成时重新保留目标，已确认后沿用原有终态与 `after_cleanup: null` 表示。
- 无效清理目标明确报错，错误包含节点与 attempt，保留持久化记录。CLI 回归覆盖连续两次读取失败且原始图及事件未被改写。
- 图调度使用专用加载/执行入口和 `GraphRunContext`，显式传递 attempt、绑定、来源及可选 review grant。提交层使用 `SubmitRequest` 汇集普通参数和可选图上下文，避免扩大函数参数列表。
- 移除该调用链中的六个隐藏 JSON 参数；普通外部请求仍拒绝保留参数。内部类型不代替动态授权，事务内权限复查、历史 driver 归属证据、审批消费及 worker 启动顺序保持原样。

保留合法记录的 JSON 格式、CLI/MCP 响应、图 run 的 attempt ID、持久化 `graph_bindings`、事件及重试语义。不进行整条记录的反序列化重建，不新增依赖或数据库迁移。未知字符串和扩展字段继续保留；显式异常记录处理属于本阶段约定的收紧。

## 验收记录

| 报告 | 结果 |
| --- | --- |
| `20261130T032255Z-6ec82147` | 首轮所有指定系统用例通过，但新增上下文使提交函数超过 Clippy 参数限制；整轮不算通过。随后合并为提交请求类型，未放宽 lint。 |
| `20261130T033113Z-d36530d1` | quick、registry-upgrade、reviews、harness-recovery、natural-interaction、models、instance-lifecycle 全部通过。审阅 235.160 秒、恢复 29.904 秒、自然交互 28.539 秒、容量/存储 99.655 秒；所有执行项清理通过，容器库存增量为零。 |
| `20261130T033821Z-b033d2d2` | 后补保留参数回归测试遗漏模块限定，测试编译失败；保留该失败记录。 |
| `20261130T033837Z-4369fdd1` | 修正测试路径后 quick 全部通过：Rust 102 项通过、1 项忽略，另有 8 组架构检查器及 8 组验收编排器测试；格式、Clippy 及 SQLite 构造入口 fixture 通过。 |

系统验收命令：

```sh
python3 tests/acceptance.py --group quick --check registry-upgrade --check reviews --check harness-recovery --check natural-interaction --check models --check instance-lifecycle
```

系统验收之后只增加外部参数伪造测试并运行 quick，生产实现保持不变。最终 quick 后仅更新阶段文档。沿用现有本地镜像和模型替身，未下载镜像或调用真实模型提供商。

## 验证边界

既有测试覆盖 unknown 不自动重放、暂停和停止、审批失效、driver 预留、清理重试以及接续。新增测试覆盖畸形状态、四种清理目标、错误记录保持和外部上下文伪造。未进行全 system 集合、benchmark、进程崩溃/OOM 注入、长测或整机重启；没有性能收益结论。

原始报告及日志留在忽略的 `target/acceptance`。第四阶段尚未开始。
