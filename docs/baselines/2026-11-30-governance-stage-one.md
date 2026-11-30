# Rust 治理重构：第一阶段

基于 `dev@28bf1b6769ab69bc05b587b9381ed9bafc3064e2`，实施分支为 `refactor/rust-governance`。开始前已只读核对 GitHub `dev` 与本地一致；工作区原本干净。第一阶段已获用户审阅批准，授权提交、推送重构分支并继续第二阶段；未合入 dev。

第一阶段提交 `5d8f578867425e61bdca1b240cefaf162e95d1c4` 已推送，远程分支引用已核对一致。

## 交付范围

- 架构 TOML 在读取源码前验证全部节、字段、类型、非空值、重复项、路径、依赖及适配器引用；越界路径和角色冲突被拒绝。
- 把入口、inbox SQL、授权记录访问检查提取为可测试函数。负向 fixture 与生产源码经过相同检查函数；增加 8 组检查器测试，由普通 Cargo 测试入口执行。
- Cargo 启用 `clippy::disallowed_methods = deny`，限制 rusqlite 0.36 的 8 个连接构造入口，包括原始句柄构造。连接工厂使用函数级 expectation；隔离测试数据库有明确局部例外。
- `clippy` 验收入口先执行原有全目标检查，再通过独立临时 crate 编译 fixture，验证别名调用也被拒绝，以及工厂和测试例外合法。fixture 只编译，不执行数据库操作。
- `clippy.toml` 纳入 Cargo 发布清单。已使用 `cargo package --list --allow-dirty --offline` 核对，不发布包。

生产 Rust 文件的 diff 已通过去除新增 lint 注解后与基线逐文件比较，确认没有运行语句变化。未修改 CLI/MCP、注册库格式、版本哈希、权限、事务或生命周期策略。

## 实际验证

| 轮次 | 内容与结果 |
| --- | --- |
| `20261130T023904Z-15ff6bd5` | 首次沙箱内基线：本地替身端口绑定被拒绝、容器库存不可访问；首次 release 构建留下 Xcode 的 `xcrun_db` 缓存，清理判定失败。保留原记录，不算通过。 |
| `20261130T023946Z-4cc0bbd1` | 改动前沙箱外完整基线：quick、system、两组 benchmark 各五轮全部通过，45 条测量；所有执行项清理通过。源码在该轮结束前保持不变。 |
| `20261130T024713Z-b8e3c8c8` | 改动后首轮 quick + registry-upgrade：Rust 用例通过，但沙箱构建的 Xcode 缓存使清理失败；Clippy 拒绝了尚未标注例外的历史注册库 fixture。已给该函数补充局部 expectation，未放宽全局规则。 |
| `20261130T024814Z-b2bd9da5` | 修正后沙箱外 quick + registry-upgrade 全部通过，临时目录和容器清理均通过。Rust 94 项通过、1 项忽略；其中架构入口另执行 8 组 Python 检查器用例。SQLite fixture 验证全部 8 个构造入口被拒绝，并接受工厂及测试例外。 |

最终验证命令：`python3 tests/acceptance.py --group quick --check registry-upgrade`。验收之后仅补充本报告与阶段计划文档；代码、检查器及策略保持该轮内容。

## 证据边界

领域依赖隔离使用真实 Cargo 编译，SQLite 构造入口限制使用 Clippy 的符号解析。现有 facade、SQL 表名、授权存储字面量及 include 检查仍是保守文本检查，不是完整 Rust/SQL 语义分析；新增受治理调用者需要登记到契约中。策略不禁止所有 SQL 操作，也不证明授权和事务正确。

依赖升级时须同时复查 `clippy.toml` 与构造入口 fixture。Clippy 未执行时，普通 Rust 编译不会强制此 Clippy 规则；统一 quick 组会执行。未新增远程 CI。

完整业务和性能基线属于改动前版本。改动后完成第一阶段所需的 quick 与旧库升级验证，没有再次运行所有容器系统用例或 benchmark，也没有性能提升结论。压力故障注入、长测和整机重启未执行。

原始报告、日志、临时注册库与测量仅保存在忽略的 `target/acceptance`，不得将其作为源码发布。
