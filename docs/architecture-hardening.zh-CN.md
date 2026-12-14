# An 第 2 期架构加固提案

**结论。** 让 Rust 投影层独占私有证据的对外读取权，让一次库内状态转换只有一个事务提交者，可以从结构上避免新增字段意外公开、请求与图检查点只落下一半。显式确认、共用的事件判定和带版本的会话契约，可以防止漏唤醒、旧线程续用等问题反复出现在新入口。外部调用仍有结果未知的窗口，需要持久意图和可验证的恢复规则。以下依据 `dev` 已提交的第 2 期（`124bde07`）；遗留清单见 `docs/studio-plan-review.zh-CN.md:73`。

## 五个结构性成因

### 1. 可见性由每个出口分别决定

确认面板的旧回答曾在权限轮换后出现在图投影中，现已有回归用例。相同风险仍见于 `stopped.cancelling`：事件带停止者的权限标记，数组里的 run ID 却可能来自多个生产者。无 `reply_to` 的消息按幂等键重放时也会直接返回旧回执，缺少对原事件的可见性复核。模型观察把整条调用记录复制进 activity，调度器再把 activity 写入事件；读端筛过事件后仍复制整条记录。见 `tests/native_core.rs:490`、`src/graph/control.rs:62`、`src/graph.rs:311`、`src/graph/model.rs:178`、`src/graph/scheduler.rs:254`、`src/graph/view.rs:188`。

Claude 建议先给证据加私有的 `Stamped<T>`，仅在校验读者后揭示值；Codex 建议先封闭响应类型，再收紧存储。**建议先收出口**，在同一读快照中按任务、当前权限和历史位置逐字段构造响应，嵌套项也各验生产者；未知字段默认不输出。先覆盖 state，再覆盖 view、wait、会话、请求、模型账本、来源、历史与回执重放。已发布交付可列出可申请的类型，打开正文仍走当下的 preview/log 授权；仅获位置授权的历史读者只见位置。见 `src/graph/sources.rs:70`、`src/graph/sources.rs:94`、`src/graph/sources.rs:136`、`src/provenance/decisions/history.rs:29`。

成本中等。再把敏感值收进无公开序列化实现的类型；若长历史基准要求拆存储，用不可变版本引用绑定 task、attempt 与生产时权限，计入索引和 GC。以可变模型账本的最新值重建旧快照会改写历史含义，这部分迁移成本较高。

### 2. 一次状态转换有多个事务提交者

面板权限请求先提交，节点状态和事件随后才提交；交付也可先于图检查点落库，接收新指令前必须补记交付以保持游标顺序。模型待批分支同样先把请求 ID 放进内存状态再提交，重启时该分支先于通用请求恢复返回。第 3 步的子进程故障注入已确认此处会重复建单，结果见下文。见 `src/graph/scheduler/presentation.rs:54`、`src/graph/scheduler/presentation.rs:105`、`src/graph/scheduler.rs:239`、`src/graph/instructions.rs:43`、`src/graph/model.rs:148`、`src/graph/scheduler.rs:311`。

两份分析都主张合并库内写入。沿用任务锁，由私有转换入口持有事务，子操作借用事务；一起写请求或授权消费、端口、activity、事件和历史点。保留多端口 savepoint，回滚时丢弃内存改动；同一 attempt 下按操作、端口、权限和确切内容区分请求。图提交与幂等回执已有可复用的范例。见 `src/graph.rs:203`。

Claude 建议外部操作统一用 outbox 重放。采纳 Codex 对重放条件的限制：先记稳定操作 ID 和意图，事务外启动或发送，另开事务结算；仅在可查证未执行或对端支持幂等时自动重试。发送后失联沿用 `unknown`，显式重试。模型已有发送前落库与失联结算。见 `src/graph/model.rs:376`、`src/graph/model.rs:77`。库内迁移成本中等，拆运行预留、启动与恢复成本较高。

### 3. 从上下文推断确认、权限和执行资格

起草期间到达的新指令曾被误当成已确认。HEAD 允许省略 `instruction_cursor`，仍记录草拟时的最新位置，另用 `instruction_cursor_explicit` 标明是否显式传入。另一个例子是旧提交事件可证明节点存在，却不足以证明面板定义可读；CLI 需要投影中的面板声明才能列出待确认项。见 `studio/tests/test_runner.py:420`、`src/graph/plan.rs:383`、`src/graph/view.rs:95`、`src/cli/decision.rs:92`。

将草拟位置与 `InstructionAck` 分开，只有明确传入、且经 task、当前权限和指令位置校验的确认才能抑制唤醒。批准绑定计划版本与摘要，准入时仍须复核当前依赖；HEAD 的提案与消费已经共用该检查，应保留。保存文档也需显式处理写入节点失败的终态，否则面板会停在 `saving`。见 `src/graph/plan.rs:150`、`src/graph/plan.rs:588`、`src/graph/scheduler.rs:117`。

Claude 倾向一次性补齐旧标记；Codex 建议读旧格式时仅凭不可变凭据恢复归属。建议后者：缺显式证据即无 Ack，归属无法唯一证明即隐藏正文，旧计划摘要、幂等键保持有效。类型拆分成本低，旧面板归属恢复及验收成本中等。

### 4. Rust 与 Python 各自决定哪些事件需要处理

审查中出现过期的 Run 批准仍会唤醒 agent。Rust wait 取游标后的首条可见事项，Python 却要从未读批次重算确认、已报告交付和有效批准，再决定是否推进游标。Studio 摘要也需多次读取才能拼出一次展示。见 `studio/tests/test_runner.py:393`、`src/graph/wait.rs:22`、`studio/an_host/runner.py:65`、`studio/an_host/runner.py:263`、`studio/an_host/task_view.py:4`。

两份分析都建议 Rust 拥有事件判定。采用 Codex 对消费方式的区分：同一快照先关联指令、确认、当前计划和交付报告，再分页。wait 取下一条及原因；runner 取待唤醒批次、安全推进位置、停止游标和权限。暂停保留未消费事项。Studio 摘要在推进一次后从一个快照读取。Claude 建议先迁 runner；建议先立 CI 边界，再用同一轨迹比对两端后切换。判定提取成本低，迁移游标、暂停与恢复成本中等。

### 5. An 外状态与版本兼容缺少明确契约

旧 Codex 线程曾在撤权后被续用。HEAD 已能终止旧唤醒，样例按权限隔离线程；不过 runner 交给适配器的仍是任务目录。另一个待办是运行中的旧 detached controller 缺少 wake 的 `authority`，配置握手成功后，新适配器才在唤醒时失败。服务端按原始配置全等比较，客户端为可选默认值试两种报文。见 `studio/an_host/runner.py:220`、`studio/an_host/runner.py:295`、`examples/agents/codex_agent.py:64`、`studio/an_host/server.py:19`、`studio/an_host/client.py:49`。

由 host 按 task 与 authority 分配会话目录，任务级租约和消费位置独立保存。受支持适配器只在同一范围续用；轮换使旧委托失效，迟到结果不得覆盖新会话。握手声明版本与能力，比较有效配置；旧进程缺必要能力时，在连接阶段提示重启。wire、registry、SQLite 各自定版本，先部署兼读新旧格式的 reader，再启用新 writer。两份分析方向一致；会话契约成本低，跨版本在途任务验证成本中等。

## 测试策略与不变量

| 测试 | 构造与必须成立的不变量 |
|---|---|
| 双轨可见性 | 两个临时库保留相同公开拓扑、状态、位置及可申请类型，只替换旧权限下的文本、文件名、run ID、版本引用和模型输出。分别轮换 turn、流策略和主机策略，遍历读接口、历史分页、回执重放及 wake。新读者所见结构和值逐项相同；原权限读者可见对应差异。同任务及跨任务交付均可发现已公开的来源，正文须经对应授权。 |
| 状态机随机交错 | 用独立参考模型生成指令、起草、批准、上游失败、提交、轮换、暂停、分页和重试，逐步从真实入口比对。省略游标不产生 Ack；未确认且仍有效的指令保持可处理；相同订阅的判定与分页切法无关。失效依赖使首次提交失败且不耗批准，同键成功重放返回原回执。保留种子并缩减失败序列。 |
| 事务边界崩溃注入 | 在建请求、预留、图检查点、外部发送前后及结算处杀子进程，重开同库；两连接用屏障交错撤权与提交。库内转换全有或全无，同一未决效果只有一张可操作请求；完成交付只记一次，早于随后到达的指令。假服务计数验证发送结果未知时不会自动重发。 |
| 跨版本升级 | 固定上一受支持版本的真实 controller、新旧 client 和旧 registry/SQLite 样本；覆盖待确认面板、未结 attempt、无标记线程与在途 wake。有能力的组合可重连并保留游标、审核要求和回执，缺能力的组合在连接时给出恢复办法；无凭据不扩大读权，轮换后不恢复旧线程。 |

## 分步实施与验收

规模按单人有效开发日粗估，含该步测试。以第 2 期清单中的七项待办为关闭口径，已修的在途唤醒撤权单列回归。

| 步骤与范围 | 验收标准 | 对应第 2 期遗留 | 规模 |
|---|---|---|---|
| 1. 先在 `architecture.toml` 和 `tests/architecture.rs` 登记证据投影、图转换提交两条边界，同步 Python 严格 schema 与检查器。只为已有调用点登记例外，逐步删减。**已完成。** 按函数登记投影允许项 44 个、待移除 3 个，另按表达式限定 19 个内部、已投影或可直接返回的输出。转换提交允许项 29 个（含 11 个测试或基准建库函数）、待移除 6 个，另登记 35 个借用连接写入或转调写入助手的函数。 | 常规 CI 接受当前树；在未授权位置直接读出或序列化私有证据、单独提交图转换的负例分别被拒。文本检查用于对常见写法发出告警。第 2 步用封闭的响应类型约束可返回的数据，第 3 步用借用事务的 API 约束写入与提交的归属。 | 建立防线，此步不关闭行为缺陷。 | 1–2 天 |
| 2. **已完成。** `src/graph/projection` 在同一快照内构造 state、事件、view、wait、会话及计划历史页、请求、模型账本、来源目录、历史节点和消息、提交、计划回执。新建排队 attempt 单独记录 ID 的归属；旧库缺归属时只显示状态。已发布来源只列可申请类型，preview/log 继续按当前权限审批。证据投影允许项由 44 减至 37，待移除项由 3 减至 0。 | `closed_state_matches_previous_wire_for_owned_records` 核对旧响应及未知字段。`dual_registry_projection_is_identical_after_each_authority_rotation` 比较 turn、流策略、主机策略分别轮换后的实际读接口和历史位置。`test_dual_registry_wake_payload` 比较适配器 stdin 中的任务数据。 | 停止事件的 run ID、同任务来源类型、旧消息回执三项。 | 4–6 天 |
| 3. **已实施。** 模型待批和预留、面板、交付、运行预留与输出端口均由调度器转换提交。外部启动和发送在意图提交后执行，另行结算。 | 已验证迁移前的重复模型请求、迁移后的原子性、撤权交错、交付游标顺序及未知发送恢复。写入失败或取消后，刷新和重启均显示对应终态。Apple Container 系统组与真实 agent trials 待运行。 | 文档保存失败后一直显示 `saving`，已关闭。 | 5–9 天 |
| 4. **已实施。** Rust 校验显式指令位置并产生 `InstructionAck`。旧面板的投影与回答共用提交归属凭据。controller 连接时核对协议窗口、所需能力和有效配置。 | 固定旧版进程与 SQLite 样本已验证游标、审核与回执。可证明的面板沿用原请求并只结算一次，无法证明时由 controller 签发独立的新请求并保存审计关联。缺少 `wake-authority` 时返回可执行的重启命令。 | 旧待确认面板、旧 detached controller 两项已关闭。另关闭第 2 步的确认目标游标问题。 | 3–5 天 |
| 5. **已实施。** Rust 在同一快照关联事件后分页，wait 和 controller 共用判定。Studio 一次推进后读取摘要。host 为每个任务及权限分配会话目录。 | 旧 runner 与新批次已比对；固定种子逐步验证确认、分页和暂停恢复。覆盖旧 MCP 调用及等待失效、旧线程隔离、迟到结果和二进制回滚。Apple Container 系统组和真实 agent trials 待用户运行。 | 在途撤权保留为回归。另关闭第 4 步延期的二进制符号链接与探测重试两项。 | 4–6 天 |
| 6. **已完成测量。** 基线见 [长历史读取基线](baselines/2026-12-15-long-history.md)。10,000 条事件下 `wake-monitor` 热读 13 ms，`state` 71 ms，提交一个节点 113 ms，均在建议预算内（监控 25 ms、读取 100 ms、提交 200 ms），本步不加索引。依赖校验改为线性拓扑排序，历史触发器改用物化 CTE。 | `linear_validation_matches_the_previous_fixed_point_on_random_graphs` 用 20,000 张随机图逐一比对新旧 `validate()` 的接受、拒绝和报错，并经变异检查确认能发现临时响应边错误。`indexed_history_trigger_matches_the_previous_trigger_on_random_checkpoints` 比对新旧触发器写出的 `pv_point`、`pv_node`、`pv_node_history`。 | 节点可见性长历史性能已测量，未超预算。另关闭第 2 步延期的模型用量字段异常问题。 | 已完成 |

### 第 5 步的事件和消费契约

- controller 调用 `an graph --task TASK wake-batch`，stdin 接受 `after` 和 `limit`（1–200，默认 200）。返回 `items: [{event, reason}]`、`safe_cursor`、`tip`、`stop_cursor`、`authority` 与 `plan_review_required`。Rust 在一个 SQLite 读事务中核对整段历史的归属、显式 Ack、当前计划版本与摘要、批准状态和交付报告，随后在仍需处理的事件中切页。审核模式的显式确认覆盖截至该指令的旧指令。普通提交只确认点名的指令。
- `safe_cursor` 止于下一条未返回事项之前，全部处理完时到达图末尾。暂停时批次为空，允许越过待办前面的空档。`stop_cursor` 单独给出全任务最近停止位置，跨权限生效。正在运行的 agent 调用 wait 仍可主动读取；wait 保留事件游标、原有 reason、持续阻塞和整图完成的语义。失效的评审保留在计划历史中，已确认指令和已报告交付退出事件队列。
- 切换前在 `studio/tests/test_wake_batch.py` 的四组轨迹中对照 `10dc630` 的 Python 判定，逐项比较事件及顺序，包括两条指令、显式与推断起草位置、重新提案、交付先于后续指令、暂停和轮换，以及两份 v1 注册库。有效记录的唤醒选择一致。Rust 还核对已存计划状态与图头是否一致，以及交付事件引用的发布记录是否属于当前任务及权限。旧 runner 接受的这两类不一致记录现与 wait 共用校验。分页和去重使用全历史，暂停时可以安全推进到首条保留事项之前。
- `test_randomized_actionable_interleavings` 的种子为 `51337`、`72919`、`90481`，每个种子执行 65 步。在真实 CLI/MCP 上交错指令、提案、评审、批准、提交、交付及报告、暂停、恢复、撤权和轮询。独立模型逐步核对显式 Ack、仍有效的指令、每页推进位置、相同可观察机会下不同订阅切页与轮询批次的唤醒集合及消费后的去重。每步从头重读可发现被某一页误吞的工作；失败附种子及首个失败前缀。
- Studio 使用 `summary` 在一次推进后的同一事务读取任务、时间线、请求与交付。runner 继续持有任务级 `wake.lock` 和 `cursor`，委托时复核批次权限。适配器的 cwd、`session_dir` 和兼容字段 `state_dir` 指向 `agents/TASK/AUTHORITY`。同权限沿用原有已分范围的 Codex 线程；轮换产生新目录，旧进程的迟到写入留在原目录。任务根目录的旧线程不会被导入。握手声明 `session-dir`、`wake-claim` 和 `supervised-admission`，启动唤醒所用二进制声明 `wake_batch`、`wake_monitor` 和 `wake_claim_v2` 能力。

### 第 5 步：runner 监管重设计

- 每个 wake 保存启动批次的权限与最近停止位置。纯转换函数接收启动结果、权限证据、停止证据、能力结论、进程组退出和单调时钟期限。启动成功进入 running；撤权、新 Stop、明确不兼容、运行时限或 controller 关闭使其向进程组发 SIGTERM 并进入 stopping。一秒宽限期到期后，监管者向仍存活的进程组发 SIGKILL，进入 killing；仍存活则继续核验和清理，退出后进入 ended。每次转换保留原因，迟到的读结果只属于发起读取的 wake。
- controller 专用的 `wake-monitor` 在只读 SQLite 快照内返回 `verifiable`、`authority`、`stop_cursor` 和 `tip`。先检查注册库版本，再读取该版本的权限数据。不支持的版本返回 `unsupported_registry`，明确失效的 controller 凭据返回 `credential_revoked`，两种响应都只含判定结果。缺行、残缺响应或超时触发逐任务复核。启动要求有效的 generation，运行中收到完整的已结束或已撤权通知即可停止 wake。每个 runner 最多使用四个 worker 执行普通轮询和调度，另留两个 worker 执行运行中 wake 的复核。worker 启动失败的任务会在后续轮询重试。任务租约覆盖启动和结算，分页消费位置、启动时的 Stop 与已核验图末尾分别保存。
- **wake 准入分两阶段，先预留，再提交。** controller 持有任务租约，准备完整 stdin 与候选游标 `cursor.launch`，登记 `launching` 并启动期限线程和结算线程。两条线程及用于结算的租约均已就绪后才启动 broker。任何预留失败都会释放已取得的资源，原游标保持未读。期限线程负责运行时限、SIGTERM 宽限期和后续 SIGKILL，切换期限复用同一线程。
- **提交点是 Rust 监管进程将 `cursor.launch` 原子重命名为 `cursor.admitting`。** broker 先在私有套接字上登记进程组，收到 Rust 监管进程确认后才检查启动器和进入所选解释器。登记和准备共用五秒期限。已登记的组准备超时时，监管进程发送 SIGTERM，一秒后向仍在运行的组发送 SIGKILL，直至组退出才释放租约。启动器准备完成后，broker 单独请求认领。监管进程在 SQLite 写事务内检查 controller 凭据、任务权限、暂停状态和最近 Stop 游标，再执行重命名。先提交的 Pause 或 Stop 会保留未读指令，即使 Stop 后紧接着 Resume，旧批次也要重新读取。认领成功后，broker 启动适配器并发布游标。意外退出留下的认领标记继续阻止重复投递。
- Rust 监管进程位于适配器进程组之外，独立持有同一份任务租约。适配器主进程先退出时，租约持续到组内最后一个成员退出。controller 退出会关闭私有套接字，监管进程接手 Stop、撤权和运行超时。任务级检查点记录退出码和监管原因，stdout 和 stderr 只写入产生它们的权限目录。旧检查点中来源不明的失败文本在读取时显示为通用错误。
- 直接配置的 Python 适配器由执行它的解释器读取入口文件，核对打开文件的身份和内容摘要，在认领前复核所选路径，然后执行这份内存中的代码。能力探测沿用同样的读取和校验过程。controller 最多等待 broker 应答五秒。结算先发布终态，再写日志。终态检查点写入失败时，内存与 Studio 显示持久化错误，已经发布的游标继续生效。运行中的 wake 暂时无法核验 Stop 或权限时，Studio 在运行状态旁显示诊断，复核成功后清除。
- 二进制按所选绝对路径与目标文件的设备、inode、大小、纳秒修改时间识别；路径保留符号链接。launcher 按配置的完整命令和实际入口文件身份识别。只探测直接配置的 Codex 入口，其他 launcher 使用显式能力声明。缓存确定结论，暂时失败指数退避；文件替换立即重新判定。逐任务核验按任务和观察到的图末尾退避，新末尾立即核验，成功清除该任务的诊断。
- `test_supervision_model` 使用种子 `50311`、`50821`、`51203`、`51817`、`52361`、`52901`、`53503`。每个种子分别注入租约、候选游标、租约副本、跟踪登记、期限线程、结算线程、应答管道和 broker 启动的预留故障。关闭点覆盖租约获取前、各项预留后、broker 认领前后、适配器启动后、游标发布后和运行中。每次重启都检查原批次能否重试、持久占用是否有认领证据，并在认领时核对两个监管线程和租约。随后覆盖交接、撤权、worker 和日志故障，再执行 220 次随机操作，失败附首个失败前缀。模型驱动进程、监视读取、文件替换、暂停恢复和时钟模型，逐步核对信号顺序、升级期限、投递游标、调度完成与探测次数。真实进程覆盖忽略 SIGTERM、旧 Stop 与分页、二进制回滚、旧适配器和故障隔离。v1 已审核提交依靠已消费计划证明确认范围；带决定回执的事件继续服从原投影权限。仅对可能影响本页的提案确认查询计划归属。

### 第 4 步的跨版本验收

- 计划的 `instruction_cursor` 仍表示起草位置。提交或提案显式指定的游标必须指向本任务、当前权限下先前的用户指令。Rust 向事件读者提供校验后的 `instruction_ack`，runner 只消费该字段。旧提案的显式标记可以作为校验输入，只有起草位置的记录继续唤醒。升级沿用已存的计划摘要和幂等回执。
- 旧版已审核提交可通过同一任务的提交回执、已消费计划、提交键和摘要核对归属。带权限的创建检查点或显式指令锚点也可证明归属。后续等待、重试或预览授权不能证明原声明。缺少凭据时，controller 在任务锁和同一事务内退役旧请求，建立独立的“是否重新审核”面板。`panel_reconfirmation` 保存旧节点、冻结的旧 activity、新节点和新请求 ID。新面板只收集本次决定，原面板的材料和发布动作仍须在当前权限下重新声明。
- socket 协议支持 v2 和 v1，未声明版本的旧 client 按 v1 读取。新 client 要求 controller 声明 `wake-authority`。缺少该能力时，连接立即给出带原目标、harness、二进制及配置文件的 `an_host … restart` 命令。重启命令携带客户端解析后的 registry 绝对路径。新 client 在每个操作上绑定握手返回的实例 ID，controller 被替换后需要重新连接。启用 runner 前检查所选 An 二进制是否声明支持 `instruction_ack`。比较配置前补齐默认项并规范化环境变量名称列表。任务登记文件沿用原映射，独立的 `tasks.version` 支持 1、2，未标版本按 1 读取。SQLite `user_version` 支持 0、1。窗口外提示使用对应版本读取备份并逐版迁移。
- 进程夹具 `studio/tests/fixtures/controller-v1.zip` 固定 `5ca5eb38` 的 controller、client、runner 和配置。`test_version_window_and_restart_command` 用真实旧进程创建任务，执行报错中的命令并用新旧 client 重连。`test_controller_crash_during_launched_wake_does_not_replay` 在旧 runner 的子进程持有租约期间模拟重启。`test_codex_thread_resumes_only_within_wake_authority` 覆盖旧的无权限目录标记的线程文件及轮换。
- `tests/native_core/fixtures/v1-{reviewed,unreviewed}.json` 来自同一提交的旧二进制，以测试材料运行后导出对象、提交位置与节点历史。两份样本都有等待中的声明面板和排队交付。`previous_reviewed_panel_keeps_cursor_review_and_receipts` 核对原请求和回执，`previous_unproven_panel_issues_one_linked_controller_request` 检查重发、审计和旧入口拒绝。`confirmation_definition_uses_the_submission_checkpoint_after_target_retry` 验证交付重试后声明仍显示冻结目标。Apple Container 系统组和实际 agent trials 由用户另行运行。

### 第 3 步的崩溃与恢复记录

在改动调度器前，`scheduler_commit_boundaries_survive_restart` 用同一临时库分别在两次 SQLite 提交的前后终止子进程。第一次提交后，模型分支重启会留下两张同权限、同 attempt、同内容的 pending 单，图只链接其中一张。面板分支重启能找回原单。交付和 `graph_ready` 已持久化时，完成事件和历史点仍可缺失；旧指令入口会先补记一次完成，再接收指令。

迁移后，这三条路径各有一次提交。原测试分别在该提交前后退出，重新打开注册库核对业务记录、节点、事件与 `pv_point`。旧库继续识别已发布交付和旧面板请求。模型按任务、权限版本、attempt、操作范围及内容匹配旧请求，合并链接时退役多余的待批单。

- 任务锁内的 `scheduler::transition::transition_event` 持有 IMMEDIATE 事务，在暂存的 activity 上执行借用操作，提交成功后才替换内存图。多端口 savepoint 保留先前端口的批准，待最后一项满足后整体消费。运行队列票据、实例占用、运行记录和 running 检查点一起提交；worker 在事务外启动，取得任务锁并核验已结算的 PID 后才能执行。
- `policy_rotation_cannot_split_a_presentation_transition` 用两个 SQLite 连接交错撤权与面板提交。`run_reservation_and_checkpoint_commit_before_worker_launch` 检查运行预留两侧。`model_send_crashes_preserve_unknown_without_resending` 在发送意图和结果结算的前后终止 worker，假服务记录实际收到的调用数。发送意图已提交、结果未落库时，重启保留 `unknown`；多次推进仍不重发。`tests/model_node_smoke.py` 另通过回环 HTTP 服务验证断开响应与显式重试。
- `document_writer_terminal_state_survives_refresh_and_restart` 经 CLI 推进图、刷新 view、再启动进程读取状态。写入节点的 `failed`、`cancelled` 和 `superseded` 分别传播到文档，历史各记一次。
- 转换待移除项从 6 减至 0，旧签名借用者从 35 减至 29。以第 2 步结束时的实际清单计算，生产 owner 从 18 减至 17；测试和基准建库 owner 从 12 增至 16。

#### 第 3 步已知遗留（延期，不阻塞）

- 写入节点失败后仅重试写入节点，面板不回到 `saving`，写入节点一直排队。应保留终态直到重试，再恢复为 `saving` 并沿用原回答（`src/graph/scheduler.rs:130`）。
- 旧库同一效果有两张请求时，已关联的 `pending` 优先于未关联的 `once` 或 `turn` 批准。应保持拒绝优先，再优先已批准的请求，并撤销多余的 `pending`（`src/graph/model.rs:132`）。
- 容器启动失败时先标记失败，未复制已提交运行的证据，之后无法查询该运行的输入与代码版本（`src/graph/scheduler/run.rs:188`）。

### 第 2 步的 Python 系统回归

先用 `cargo build --offline` 更新系统测试调用的 CLI。验收入口 `python3 tests/acceptance.py --group system` 同时包含无容器用例与 Apple Container 用例。

| 运行条件 | 验证项 |
|---|---|
| 无容器，`system` 组 | `--check provenance --check recorded-decisions --check notifications --check models --check registry-upgrade` 分别运行 `tests/provenance_mcp.py`、`recorded_decisions.py`、`decision_notifications.py`、`model_node_smoke.py` 和 `registry_upgrade_smoke.py`。 |
| 无容器，独立运行 | `tests/instruction_context.py` 验证指令选区与撤权。`natural_interaction.py` 的 `model_scenario` 和 `harness_recovery.py` 的 downstream 场景也可单独运行。另运行 `tests/native_mcp_smoke.py` 和 `tests/bridge_mcp_smoke.py` 检查 MCP 宿主与下游通信，两者需要 Python MCP SDK。 |
| Apple Container 与 minutes 示例镜像 | `--check reviews` 运行 `tests/spool_follow_up.py`，核对实际选块执行的绑定、隔离和交回。同一脚本调用 `single_review_approval.py`、`review_disclosure.py`、`parallel_reviews.py` 和 `stage_six_materials.py`。 |

同样读取图投影的容器系统测试包括以下入口与场景文件（均在 `tests/` 下）。

- `workspace_inbox.py` 调用 `execution_snapshot.py` 和 `workspace_mandate.py`，读取收件材料对应的图位置。
- `harness_recovery.py` 通过 `harness_agent.py` 重连并读取答复。`natural_interaction.py` 调用 `interaction_history.py`，读取历史答复与交付。
- `fixed_review.py`、`markdown_review_smoke.py` 和 `revision_gc_smoke.py` 读取实际运行的状态、权限请求或交付。
- `instance_lifecycle.py` 中的 `apple_instance_capacity_smoke.py` 读取排队及恢复后的节点。`agent_trial.py` 的 minutes 与 release 场景还需要真实 agent。

## 明确不做的事

- 不重写图引擎或全量改为事件溯源。SQLite、任务锁与提交回执足以按路径迁移，旧库仍需要可验证的恢复路径。
- 不把进程管理搬进 Rust。租约、启动、终止和退避由 Python host 管理；Rust 负责需要授权快照的业务判定。
- 不持数据库写锁跨网络调用，不承诺外部效果恰好一次。对端收到请求后失联时，本地事务无法判定执行结果。
- 不批量给旧记录盖当前权限标记，也不把目录隔离当成对自定义宿主程序的沙箱。前者可能把证据交给错误的读者，后者无法约束程序读取其有权访问的其他目录。

## 第 1 步检查器已知漏报（延期，不阻塞）

第三轮审查确认以下文本匹配漏报均为 CI 绊线缺口，不是现有运行时泄露或半提交。按约定不再逐条加固检查器，由第 2–3 步的封闭响应类型和借用事务 API 从结构上覆盖：

- `src/mcp.rs::text` 未识别为响应出口（`tests/graph_boundaries.py:92`）。
- `anyhow::Result<String>` 等带路径的返回类型不触发返回检查（同文件 `:107`）。
- `Value::to_string` 后经局部变量返回会丢失来源（同文件 `:180`）。
- 第 3 步已覆盖调度器转换中的原始 SQL 提交。借用的 `&Transaction` 无法调用按值消费的 `commit(self)`；SQLite authorizer 在借用期间拒绝事务控制语句，包括通过 `execute` 或 `prepare` 发出的 COMMIT、END 和 ROLLBACK。
- 第 3 步已覆盖调度器转换中通过借用事务 prepare/execute 的写入。该写入随 owner 一起提交或回滚，见 `borrowed_sql_cannot_end_transition_or_leak_prepared_writes`。文本检查器仍不能枚举所有 SQL 写法，其他连接不在此运行时约束内。
- 内联模块中不带路径的同级调用未解析（同文件 `:301`）。
- SQL 写入的 `kind` 未绑定到实际占位参数（同文件 `:239`）。

## 第 2 步已知遗留（延期，不阻塞）

第四轮审查无 P1。以下 P2 延期处理，均不泄露旧权限数据：

- 历史事件中只有版本号的绑定按当前图尖端判断，追加无关事件后会从已返回的历史事件里消失；应按事件游标处的检查点解析（`src/graph/projection/producer.rs:276`）。
- **已解决（第 6 步）。** 模型用量字段只保留非负整数计数，无效值被省略，不再导致整份图状态读取失败。回归测试 `malformed_model_usage_is_omitted_without_hiding_the_graph`。
- **已解决（第 4 步）。** 确认目标与动作中的 attempt 在声明的提交游标核对。交付重试后仍可读原目标，执行发布时继续核对当前 attempt。
- 对话和计划历史分页会先为整段历史建执行索引；这两类页面不需要，应直接用锚定可见性检查（`src/graph/projection/pages.rs:48`）。

## 第 4 步已知遗留（延期，不阻塞）

- 旧提交的归属校验逐条扫描提交回执（`src/graph/projection/visibility.rs:118–120`）。第 6 步已测量，10,000 条事件下仍在预算内，暂不加索引。
- 每次轮询等待中的面板时，逐面板扫描声明历史。后续可在一次轮询内复用声明位置（`src/graph/surfaces.rs:62–64`）。
- **已解决（第 5 步）。** 客户端及 runner 保留用户选择的绝对路径，按当前目标的文件身份检查能力。包管理器切换同一符号链接可触发升级或回滚检查。
- **已解决（第 5 步）。** 有效能力列表及旧 CLI 的未知子命令诊断按文件身份缓存。超时、启动失败、无效应答和其它运行错误按 1 秒起步的指数退避重试，最长 60 秒。

## 用户已定（2026-12-02）

1. 升级支持窗口为当前版和前一版。窗口外给出重启或迁移路径，并以此建立真实进程的跨版本测试。
2. 旧待确认面板无法证明归属时，由 controller 发起新的确认请求；旧记录保留并与新请求建立审计关联。
3. 长历史读取先在固定机器上测出千条、万条事件的基线，再据此确定延迟阈值和是否拆分存储。

实施按上表分批进行，每批单独审查、提交。

## 第 5 步已知遗留（延期，不阻塞）

- 操作系统调度仍可能让进程组退出、管道关闭和监督线程交接以现有测试未覆盖的顺序发生。后续用操作系统级故障注入测试覆盖这些竞态，重点检查退出后的租约释放、游标和输出截断记录。已用真实进程覆盖批次返回后 Pause、Stop、Stop 后 Resume，以及 controller 崩溃时组内子进程继续运行并接受 Stop。相关实现位于 `src/graph/wake_guard.rs`、`studio/an_host/runner.py` 和 `studio/an_host/wake_process.py`。
- 仅开发期间使用过的旧版未提交实现可能留下缺少写入者身份的 `cursor.admitting`。遇到这种标记时，`studio/an_host/runner.py` 会挂起该任务的投递。开发者须人工核对任务事件、游标和适配器的执行记录，确认执行结果后再处置标记；直接删除可能导致重复执行。
