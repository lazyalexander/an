<p align="center"><img src="assets/icon.png" alt="An" width="96"></p>

# An

[English](README.md) · 简体中文

**An 是 agent 与它要调用的程序之间的中间层。** Agent 通过任务级 MCP 网关下达指令；An 把指令组织成由程序构成的图，在固定镜像版本的隔离 spool 中逐个运行，沿边传递产出，最后把终产出交还给 agent。

```
agent ──MCP──▶ An ──▶ spool A ──▶ spool B ──▶ 结果 ──▶ agent
                       └──────▶ spool C ──┘
```

由于每一步都经过 An，它还能在运行前检查权限，在需要决定的节点请人或获得委托的 agent 作决定，并记录每次执行实际收到和产出的版本。事后，审阅者可以从终产出中的一句话，沿块引用追到它所依据的决定和输入。文档如何处理、输出块引用了哪些来源，由相应的 spool 声明。运行 spool 需要 Apple Container。

## 快速开始

```sh
cargo build --locked                  # 构建 CLI 和 stdio MCP 网关（target/debug/an）
python3 tests/acceptance.py           # quick 组：cargo test，不需要容器
```

端到端运行会议纪要无头示例（需要 [Apple Container](https://github.com/apple/container)）：

```sh
container build --tag an-minutes-organize:provenance examples/minutes/organize
container build --tag an-minutes-format:confirmation examples/minutes/format
python3 examples/minutes/provenance.py
```

`python3 tests/acceptance.py --list` 列出全部已登记的检查；需要安装用的二进制时运行 `cargo build --release --locked`。


[会议纪要无头示例](examples/minutes/provenance.py)展示一版决定如何被公告和行动清单采用，以及单独修订公告后如何追查旧交付。[Markdown 审阅示例](docs/graph-studio.md)展示同一后端如何通过 Studio 请人作选择，并交付修订文档和补丁。

压感绘画、CAD、图像服务和视觉组合评测保存在[视觉实验分支](https://github.com/lazyalexander/an/tree/experiment/visual-studio)。`dev` 可以打开和导出已发布的视觉文件，也能用原交付创建新任务。尚在编辑的视觉任务请在实验分支继续。

固定操作版 Markdown 审阅把两份候选稿交给独立的 MCP 审阅应用。graph 等待浏览器选择，再用同一只读 spool 生成定稿。[运行示例与协议](docs/spool-images.md#fixed-headless-operations-in-anspoolv3)

[架构](docs/architecture.md) · [Spool 镜像规范](docs/spool-images.md) · [工作区绑定](docs/workspaces.md) · [权限机制](docs/permissions.md) · [增量任务与宏 UI](docs/graph-studio.md) · [配置](docs/configuration.md)

[后端目标与进度](docs/backend-roadmap.zh-CN.md) · [能力清单](capabilities.toml)

[统一验收入口](docs/acceptance.zh-CN.md)
