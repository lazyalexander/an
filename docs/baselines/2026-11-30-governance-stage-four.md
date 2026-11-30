# Rust 治理重构第四阶段

基于 `refactor/rust-governance@5270170`。CLI 与 MCP 在追溯操作入口区分 controller 和委托凭据，操作事务持有的数据库连接负责核验当前授权。委托凭据在入口转换为摘要。存在但无法读取的委托 token 仍走委托拒绝路径。

认证、快照父授权、指令接收者、发布与通知复用已解析的 `GrantRecord`。授权有效性检查沿用原来的顺序，核验两端 scope、父授权、review parent 和 mandate。记录中的 rights 保留原始 JSON 以比较历史父子记录，构造授权主体时才解码具体权限。工作区交回通过投影取得 review parent 和披露批准引用，保留缺失字段的语义。

签发流程将请求 ID 和可选 mandate 传给各审批步骤。撤销与快照再委托分别在解析 ID 或 snapshot 后进入数据库操作。MCP 准入、事务内认证、幂等摘要与提交后唤醒仍位于各自的原有边界。

验收使用 `python3 tests/acceptance.py --group quick --check registry-upgrade --check provenance --check recorded-decisions --check notifications --check workspace --check reviews --check harness-recovery`。MCP 用例在同一会话中比较撤权前后相同决定请求的结果，并检查回执表。畸形授权用例检查授权记录和凭据索引均未增加。

最终报告 `20261130T040527Z-c5219e6f` 的全部选定入口和清理检查通过。Rust 102 项通过、1 项忽略。首轮开发验收为 `20261130T040039Z-33997a47`，最终结论取自包含交回字段投影与新增断言的第二轮。本阶段已审阅，本地提交为 `f4d4031`。
