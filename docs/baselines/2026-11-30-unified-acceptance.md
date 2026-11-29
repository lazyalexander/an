# 统一验收入口验收

日期：2026-11-30。被测后端为 a8a024e，本轮工作树增加验收编排器、清单 schema_version 2 及编排器测试。后端源码和 Cargo 依赖没有变化。运行开始时的工作树文件散列保存在本地报告；说明文档及本报告在运行过程中或完成后整理。

执行命令：`python3 tests/acceptance.py --group quick --group system --group benchmark --rounds 5`。

## 功能与隔离

Rust 84 项通过、1 项忽略；编排器 8 项测试通过。现有七项系统入口及新增旧注册库升级用例全部通过。格式、Clippy 和 Rust 内包含的 TOML 架构检查通过。构建来自本轮工作树，未使用快照实验分支的二进制。

| 入口 | 状态 | 秒 |
| --- | --- | --- |
| rust | passed | 7.816 |
| build | passed | 0.314 |
| provenance | passed | 0.54 |
| minutes | passed | 86.328 |
| recorded-decisions | passed | 0.127 |
| notifications | passed | 0.743 |
| workspace | passed | 21.231 |
| reviews | passed | 218.694 |
| models | passed | 2.143 |
| format | passed | 0.172 |
| clippy | passed | 2.537 |
| acceptance-runner | passed | 0.327 |
| registry-upgrade | passed | 0.078 |

所有选定入口的临时目录残留为 0；容器用例前后新增容器为 0。库存比较只保留数量，不能归因同时发生的其他容器活动，也不代替用例自己的任务、授权和镜像清理断言。五项可靠性入口和人工整机恢复均记为 skipped，没有运行。

编排器测试覆盖依赖缺失、失败退出码传播、失败后继续记录其他结果、构建失败阻止旧二进制复用、环境隔离、临时文件与容器残留、测量缺失及优化 Python 拒绝。

## 现有查询测量

两组 benchmark 各串行五轮，沿用原始查询与预热方法。下表为各轮中位数和 P95 的范围，单位为微秒；未测量的分位数保持空缺。命令耗时含构建，不作为查询延迟。

| 查询 / 无关数据量 | 中位数范围 | P95 范围 |
| --- | --- | --- |
| sources / 0 | 90.8–130.2 | 163.2–258.7 |
| sources / 50000 | 87.5–90.6 | 95.8–99.1 |
| impact / 0 | 87.0–106.7 | 105.8–127.2 |
| impact / 50000 | 89.8–92.0 | 97.4–101.5 |
| history / 0 | 43.0–45.1 | 47.6–54.6 |
| history / 50000 | 42.4–43.6 | 45.7–50.6 |
| inbox / 0 | 3.2–3.4 | 未测量 |
| inbox / 50000 | 3.3–3.6 | 未测量 |

环境：Mac17,6，64 GiB 内存，Darwin 27.2.0，arm64；rustc 1.98.0 (88d9e12ae 2026-08-18)；Python 3.15.2；container CLI version 1.7.1 (build: release, commit: a15b460)。

Rust 查询使用 release 内存 SQLite；inbox 使用临时磁盘 SQLite。环境为日常使用机器，缓存与负载会影响波动；本轮没有设置回归阈值或进行优化。既有对照见 [原重构验收](2026-11-30-grant-refactor.md)。这些查询测量仍不覆盖 CLI/MCP 授权链、审计写入和调度端到端性能。

## 范围与后续

快照扩展留在本地 experiment/execution-snapshots 的 24ddea2，未纳入本轮后端，也未推送。统一入口本轮只覆盖清单登记的入口；其他独立资源或桥接脚本没有被隐含计为通过。

原始日志、临时资源和机器可读测量保存在忽略目录 target/acceptance。当前任务至此结束，后续测量扩展或功能开发另行确定范围。

[验收使用说明](../acceptance.zh-CN.md) · [计划与状态](../backend-roadmap.zh-CN.md)
