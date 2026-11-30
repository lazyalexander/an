# Rust 全仓分阶段重构

采用 Rust 代码治理和设计模式技能，收敛现有类型、状态、授权及模块边界。以 `dev` 为主线，每阶段本地验收后由用户审阅，再决定提交、推送或合入；不修改 `main`，不自动开始下一阶段。

允许必要的版本化迁移，但当前方案不要求改变 CLI、MCP、持久化格式、canonical JSON 或产物标识。若出现必须迁移的问题，先给出该阶段的替换设计，包括版本识别、失败恢复和兼容验证。

| 阶段 | 范围 | 状态 |
| --- | --- | --- |
| 1：可执行治理 | 严格 TOML 契约、可测试边界检查、SQLite 构造入口限制、现有验收接入 | 已推送 `refactor/rust-governance@5d8f578`，未合入 dev；见[阶段报告](baselines/2026-11-30-governance-stage-one.md) |
| 2：实例与执行 | instance/run 记录适配、状态转换、worker 结算及资源占用；保持锁与事务顺序 | 已推送 `refactor/rust-governance@1311c8d`，包含字符串解码审阅修正；见[阶段报告](baselines/2026-11-30-governance-stage-two.md) |
| 3：任务图 | attempt 生命周期、清理后的目标状态、显式内部执行上下文；保持事件及恢复语义 | 已推送 `refactor/rust-governance@5270170`；见[阶段报告](baselines/2026-11-30-governance-stage-three.md) |
| 4：授权与追溯 | 类型化授权记录传递、入口凭据与事务内动态权限检查分离、请求解析边界与可见性收敛 | 已审阅，本地提交 `f4d4031`；见[阶段报告](baselines/2026-11-30-governance-stage-four.md) |
| 5：入口与收口 | CLI/MCP 职责整合、permission CLI 与领域逻辑分开、镜像布局解析与注册编排分开；完整验收 | 完整验收及审阅通过，获准推送 dev；见[阶段报告](baselines/2026-11-30-governance-stage-five.md) |

每阶段先运行 quick，再按影响执行聚焦系统用例；持久化适配改动执行旧库升级检查。最终运行全部现有 system 和两组 benchmark 各五轮，与第一阶段前的完整基线比较；不设未经依据的性能门槛。

本轮不恢复实验功能，不新增远程 CI，不自动实施 UI、真实 harness、完整执行快照、可靠性故障注入或整机恢复。阶段完成只表示该阶段交付通过已列检查，不代表全仓重构完成。
