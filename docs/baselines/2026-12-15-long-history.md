# 长历史读取基线（第 6 步）

2026-12-15 在 `dev`（`bde50c7` 之上的工作树）测量。机器为 Apple M5 Max、64 GB 内存、macOS 27.2.1，release 构建。复现命令：

```sh
cargo test --release --offline --test native_core long_history -- --ignored --nocapture
```

## 工作负载

真实任务先提交 32 个面板节点并写入一条人的指令，由此得到带真实权限标记的提交事件和指令事件。之后按这两种事件的形状换新游标，把历史扩展到目标长度：

- **instructions**：扩展部分全部是指令事件。
- **half submissions**：扩展部分提交事件与指令事件各半，用来放大节点定义可见性扫描（`visible_definitions`）的工作量。

节点数固定为 32。每项先测一次冷读，再测 7 次取中位数。每次测量都包含启动一次 `an` 进程，这与 Studio 和 runner 的实际调用方式一致；新任务上 `wake-monitor` 的耗时约 3 ms，可作为进程启动的参考。`an_graph_wait` 只经 MCP 提供，这里不单独测；它与 `wake-batch` 共用同一段事件判定。

## 结果

| 工作负载 | 事件数 | 操作 | 冷读 ms | 热读中位数 ms |
|---|---|---|---|---|
| instructions | 1,000 | state | 29.3 | 28.7 |
| instructions | 1,000 | view | 7.4 | 6.5 |
| instructions | 1,000 | wake-batch（一条新事件） | 30.1 | 28.6 |
| instructions | 1,000 | wake-monitor | 5.5 | 4.4 |
| instructions | 1,000 | summary | 25.3 | 25.0 |
| instructions | 1,000 | conversation（最后 50 条） | 4.6 | 4.3 |
| instructions | 1,000 | 提交一个节点 | 30.3 | — |
| instructions | 10,000 | state | 75.1 | 70.7 |
| instructions | 10,000 | view | 25.9 | 25.8 |
| instructions | 10,000 | wake-batch（一条新事件） | 47.2 | 44.6 |
| instructions | 10,000 | wake-monitor | 14.3 | 13.1 |
| instructions | 10,000 | summary | 51.4 | 51.5 |
| instructions | 10,000 | conversation（最后 50 条） | 15.7 | 15.0 |
| instructions | 10,000 | 提交一个节点 | 112.7 | — |
| half submissions | 1,000 | state | 24.4 | 24.6 |
| half submissions | 1,000 | view | 5.6 | 5.1 |
| half submissions | 1,000 | wake-batch（一条新事件） | 20.5 | 21.6 |
| half submissions | 1,000 | wake-monitor | 3.9 | 3.6 |
| half submissions | 1,000 | summary | 21.9 | 24.2 |
| half submissions | 1,000 | conversation（最后 50 条） | 4.9 | 4.4 |
| half submissions | 1,000 | 提交一个节点 | 28.8 | — |
| half submissions | 10,000 | state | 62.5 | 63.8 |
| half submissions | 10,000 | view | 22.2 | 20.3 |
| half submissions | 10,000 | wake-batch（一条新事件） | 39.0 | 42.0 |
| half submissions | 10,000 | wake-monitor | 12.2 | 12.3 |
| half submissions | 10,000 | summary | 49.6 | 49.5 |
| half submissions | 10,000 | conversation（最后 50 条） | 13.0 | 12.4 |
| half submissions | 10,000 | 提交一个节点 | 90.0 | — |

事件数扩大 10 倍时，各项耗时增长约 2.5–4 倍，没有出现二次方增长。

## 建议预算

按"先公布基线、再定阈值"的约定，建议以 10,000 条事件、本机 release 构建为准：

| 操作 | 预算（热读中位数） | 当前 | 依据 |
|---|---|---|---|
| wake-monitor | 25 ms | 13 ms | runner 每 500 ms 对每个运行中的唤醒调用一次 |
| state、summary、wake-batch、view、conversation | 100 ms | 13–71 ms | Studio 刷新与 agent 等待的交互延迟 |
| 提交一个节点 | 200 ms | 113 ms | 含依赖校验和历史触发器写入 |

当前各项均在预算内，因此本步不加索引。第 2、4 步记下的四项扫描（`visible_definitions`、旧提交回执、逐面板声明历史、会话页执行索引）保留为已测量的延期项；超出预算时再按"逐位置等价"测试加索引。

## 未覆盖

- 未与第 1 步基线提交对比：`wake-batch`、`wake-monitor`、`summary` 在该提交中尚不存在，`state` 与 `view` 的返回形状也已改变。
- 扩展部分复用同一提交事件，节点定义不随提交数增长；真实长任务中定义更多时，`visible_definitions` 的成本可能更高。
- 未测 MCP 进程常驻时的 `an_graph_wait`，以及多任务并发轮询。
