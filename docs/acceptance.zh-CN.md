# 统一验收入口

从仓库运行 `python3 tests/acceptance.py`，默认只执行 quick 组。入口使用 Python 标准库（3.11+），编排现有 Rust 和无头系统用例；不进入 An 的运行时或 Cargo 发布包。清单以 [capabilities.toml](../capabilities.toml) 为准。

```sh
# 查看入口与依赖，不创建资源
python3 tests/acceptance.py --list

# 默认快速检查
python3 tests/acceptance.py

# 现有系统功能；先构建当前工作树的 target/debug/an
python3 tests/acceptance.py --group system

# 两组现有查询 benchmark，各串行五轮
python3 tests/acceptance.py --group benchmark --rounds 5

# 复验主线功能与查询基线
python3 tests/acceptance.py --group quick --group system --group benchmark

# 聚焦到一个入口或能力
python3 tests/acceptance.py --check workspace
python3 tests/acceptance.py --capability review-authority
```

多个选择取并集，入口不重复执行。默认 benchmark 五轮，其余入口一次。每个系统入口需要的 CLI 在本次运行中构建一次，构建失败不会使用旧二进制继续验收。缺失工具、容器服务或本地镜像时记录 blocked；不自动下载镜像或启动服务。模型用例使用自身的 counted backend，不调用真实模型提供商。

`instance-lifecycle` 属于 system 组，复用已有的 execution capacity、instance capacity 和 storage smoke 三个用例。它需要本地 `an-markdown-review:headless` 镜像，验证跨任务 FIFO 与取消、并发加载上限与任务图等待、磁盘和输出/日志预算及卸载清理。可用 `python3 tests/acceptance.py --check instance-lifecycle` 单独执行；临时注册库位于编排器管理的目录，结束后检查容器库存增量。它不执行进程崩溃、OOM 或整机重启故障注入。

可靠性故障注入必须逐项使用 `--check` 并提供 `--image`；选整个 reliability 组或包含它的能力会被拒绝。它们会影响本机测试执行，仅在另行安排的验收任务中运行。runtime-reboot 始终记为 manual / skipped 并指向人工规程，入口不会重启或关闭主机。

## 真实 agent 试验

先运行 `cargo build --locked`，启动 Apple Container，并备好本地镜像 `an-minutes-organize:provenance` 和 `an-minutes-format:confirmation`。默认使用已配置模型访问权限的 Codex CLI，会调用真实模型。显式选择此组才会运行试验。

```sh
python3 tests/acceptance.py --group agent-trial
# 也可直接运行，自定义任务或时限（默认 900 秒）
python3 tests/agent_trial.py --agent-prompt "把本任务的会议纪要整理成公告并交付最终文件。" --timeout 600
```

默认的 minutes 用例复用 minutes 工作区的输入、spool 和流转策略，从空目录启动新会话，只给 agent 一句任务说明。宿主自动批准该任务在工作区策略内提出的路由和权限请求。用 `--agent-cmd` 可替换启动命令；适配器需接受 Codex 风格的 `-c` 配置和 `--` 后的提示，并输出兼容的 JSONL 事件。

每次试验的原始事件、标准错误及 JSON、Markdown 报告保存在 `target/agent-trial/<UTC 时间戳>/`。报告按工具名统计 An MCP 调用，保留错误、agent 最终回复和运行耗时。minutes 用例成功表示 An 在本次工作区内列出了含文件的交付记录，公告内容质量需另行评阅。

同组的 `release-agent-trial` 使用五个本地镜像，构建命令见 [release pack](../examples/release/README.md)。用 `python3 tests/agent_trial.py --case release` 可单独运行。宿主模拟人员确认页面，只放行该版本的发布请求。报告逐项记录页面交付、至少五个运行节点、三个分支汇入组装节点、全部交付文件的内部标记检查，以及从页面句子到原始记录的引用追踪。

## 结果与隔离

每轮报告存入 `target/acceptance/<时间与随机标识>/report.json`，已受仓库忽略规则保护。报告保存提交、工作树文件散列、工具及机器信息、逐项退出码、耗时、跳过或阻塞原因、清理结果和原始数值。每个入口有单独日志，报告和用例目录使用私有权限；不打印宿主环境或完整容器配置。

子进程清除继承的 AN_* 控制凭据与 Python 注入配置，使用独立 AN_HOME 和临时目录；各现有用例继续负责自身资源的创建和清理。禁止 Python 优化模式，避免断言和断言中的操作被删除。日志可能包含临时凭据或文件路径，不能直接提交或上传。

退出码 0 表示所有选定的自动入口通过，且清理检查没有发现问题。任一 failed 或 blocked 返回非零；未选中和人工项目为 skipped。Ctrl-C 后保留已写入结果及目录，可能需要人工核对残留，不保证所有外部进程已清理。

清理检查覆盖每个用例的临时目录和容器库存增量。只在内存中比较容器 ID，报告保留新增数量，不保存完整容器配置。它不替代每个用例对任务关闭、授权撤销和镜像清理的断言，也不能把同时发生的其他容器创建准确归因给测试。运行时应避免并行启动其他容器；发现新增容器或无法取得结束库存时验收失败，不自动删除未知资源。失败目录保留供排查。

## 清单与测量协议

schema_version 2 的 requires 支持 cargo、rustc、rustfmt、cargo-clippy、python3、codex、prebuilt-an（已有的 target/debug/an）、an（构建当前 CLI）、container（服务库存可读取）、image:<本地镜像>、image（调用者传入的镜像）。人工项目使用 procedure，不提供 argv。编排器校验重复 ID、依赖名、参数占位及 capability 对入口的引用。

Rust projections benchmark 沿用 release、内存 SQLite、200 次采样和已有预热；inbox benchmark 沿用磁盘 SQLite、201 次采样排除首个值。编排器按现有输出提取每轮的中位数、可用的 P95 和写锁等待。缺少预期测量字段会失败。命令耗时包含构建和启动，不能当作查询延迟；inbox 没有测 P95，不推算补齐。

编排器测试位于 tests/test_acceptance_runner.py，使用临时脚本验证失败传播、依赖阻塞、环境隔离、残留检测和测量解析，不启动容器。现有查询基线见 [重构验收](baselines/2026-11-30-grant-refactor.md)。CLI/MCP 端到端和调度耗时仍未覆盖；本轮不扩充测量对象或设性能门槛。

## 代码治理检查

quick 组中的 Rust 检查通过 `cargo test --test architecture` 执行架构边界与检查器自身用例。`architecture.toml` 的未知字段、错误类型、失效路径和引用冲突会在源码检查前被拒绝；领域隔离使用真实编译，其他现有源码规则仍是有明确范围的文本检查。

`clippy` 入口现在运行 `python3 tests/sqlite_policy.py`：先执行原有全目标 Clippy，再离线编译 SQLite 构造入口的负向及合法例外 fixture。依赖 Python、Cargo 与 Clippy；不启动容器，不执行 fixture 中的数据库操作。单独运行原来的 Cargo Clippy 命令仍会执行生产代码策略，但不验证策略 fixture。配置随 Cargo 包携带，升级 rusqlite 时应复查构造函数清单。
