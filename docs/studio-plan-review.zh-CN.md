# Studio 指令、计划评审与交付

建议新增 `an_plan_propose`，复用 `an_scope_propose` 的路线校验与人的权限裁决。**Run 批准某一版可执行图，Publish 批准某一次交付的具体文件版本。** 两个动作分别留收据。批准路线可以覆盖多次合法的数据流，不能据此推断人批准了下一版计划。

## 当前实现与可复用部分

| 路径 | 已有行为与缺口 |
|---|---|
| `studio/orchestrator/{__main__,graph_server,config}.py`、`studio/config/` | 支持附着 task 或从 workspace 启动。浏览器从 URL fragment 取得会话密钥，以 Bearer 调本机 HTTP；页面读取 locale、轮询间隔和 panel 超时。 |
| `studio/an_host/{client,controller,commands,task_registry,task_view}.py`、`controller.toml` | HTTP 经 client 和本地 socket 请求 controller，后者持有 turn，按白名单调用 An CLI。view 聚合简化后的节点、活动、时间线、权限、交付和 agent 状态。登记 workspace 新任务时已写入第一条指令。 |
| `studio/orchestrator/macro/graph/{index.html,graph.js,graph.css}`、`src/{cli/decision,graph/surfaces}.rs` | 当前从任务时间线打开 panel。基础面板按 schema 渲染，HTML 面板经 sandbox iframe 和 MessageChannel；加载完成才发 viewed，草稿经 draft，提交经 respond。CLI 的 `an decision answer --task T --node N --request R --json -` 读取 decision、标记 viewed，再 respond；An 核对 request、authority、seen 和响应 schema。 |
| `src/{intent,mcp,graph}.rs`、`src/tools.json` | `an_scope_propose(routes,instruction_cursor?)` 提交 turn scope；人经 `permission intent-decide` 逐路线选 allow/ask/deny。现有 `an_graph_submit` 校验 base_revision、幂等键、可选指令游标及节点准入，然后推进调度。这里缺少对整份执行计划的批准。 |
| `src/graph/{instructions,wait}.rs`、`studio/an_host/runner.py` | 人用 `an graph --task T instruct` 写入 user/instruction；agent 用 `an_graph_say(text,reply_to?,idempotency_key)` 回复。runner 从 task-cursors 发现新事件，持租约启动配置的 agent.command，通过 stdin 给事件和当前任务的委托 MCP 配置。默认 command 为空。`an_graph_wait(after,timeout_seconds)` 已有 failed、completed、awaiting_person、awaiting_permission、timeout；completed 可携带 delivery ID 和文件名。 |
| `src/graph/{confirmation,deliveries}.rs`、`src/provenance/{publication,query}.rs` | reviewed delivery 可绑定确认目标、展示版本、workspace 和 attempt，记录 publication_release。graph deliveries/open/resume 支持查看和续作；`an_deliveries` 可供 agent 查询。provenance sources 可从一个块沿引用回查，每跳检查版本读取权。 |
| `tests/agent_trial.py`、`examples/release/{trial.py,assemble/process.py}` | release 路线先将 publish 设为 ask，测试 host 回答普通 confirm，再按展示的页面 revision 批准发布请求。测试在交付后才登记各阶段生成物和 blocks.json 并验证句子来源。产品需要把这两项关联和登记前移到 An 的发布确认路径。 |

## 建议的写入契约

以下 MCP 操作继承连接绑定的 task。人的操作只经持有当前 controller 身份的 CLI；请求体里的角色、浏览器按钮和 agent 消息都不能产生批准。

1. **人的指令。** Compose 或追问经 `instruct {text,revision,seen_cursor}` 返回 `{cursor,revision,stale,context,...}`。这里的 revision 是展示的执行图版本，返回的 cursor 才是后续的 instruction_cursor。区分编辑草稿与发送。workspace 入口先创建/附着尚无指令的任务、取得真实 catalog，再允许发送；沿用 task_registry 的委托和恢复逻辑。runner 为退出的 agent 新开 wake；在途 agent 可由 wait 取新事件。
2. **Agent 起草。** 新增 `an_plan_propose({idempotency_key,instruction_cursor,base_revision,previous_plan_revision,steps,nodes,routes}) → {plan_id,plan_revision,status:"pending",digest,cursor}`。首稿 previous_plan_revision 为 0。steps 为有序的 `{node,description}`，description 为非空单行；每个 run 恰好对应一步，次序须满足依赖，互不依赖的步骤可并行。nodes 使用真实提交结构，含 spool digest、argv、绑定、端口以及声明的预览和交付目标；surface/delivery 显示为控制节点。routes 沿用 scope 的 operation、origin、source、destination、producer_argv。An 根据节点和 catalog 核对所需路线，列出已获准及待决定项。
3. **草稿无执行副作用。** 抽取可共享的纯校验，提议时不调用会建 attempt、声明 continuation 或 advance 的准入路径。以原始指令、图基线、权限 stamp、规范化 steps/nodes/routes 和发布目标计算摘要。新稿显式指向上一稿；同一 instruction 的版本只在新稿成功落库时加一。补充保留前稿供修改，拒绝将前稿标为 discarded 供重拟，均保留历史。
4. **人审计划。** 新增 `an plan review --task T`，stdin 为 `{plan_id,plan_revision,digest,action,feedback?,idempotency_key}`，action 取 `changes_requested|rejected|run`。补充须有非空文本，拒绝理由可空，Run 原样批准；有未发送文字时提示先补充或清空。返回 `{review_id,status,plan_revision,cursor}`。单事务核对当前版本、controller、stamp、基线和未决状态，写收据及事件。Run 复用 intent 的逐路线决定机制，展示将获准的数据流，已有 deny 继续阻断，publish 留为 ask，额外请求仍走现有权限界面。
5. **提交与执行。** 在已由 host 设置 `plan_review_required` 的任务中，扩展 `an_graph_submit`，接受 `{plan_id,plan_revision,digest,base_revision,instruction_cursor,idempotency_key,nodes}`，原有返回 `{status,revision,cursor}`。An 在任务锁及同一事务中验证最新批准、精确图内容及权限，消费一次收据、准入、记账，再启动调度。重复同键同内容返回原结果；旧版、不同载荷、撤权、替换输入均拒绝。提交后用 plan→graph revision 映射显示实际进度。
6. **确认与发布。** An 按已批计划的交付目标，由 controller 在生成物冻结后绑定 reviewed delivery、publication_review 和 confirm_delivery；运行期才分配的 request/attempt 由 host 填入。仅进入 Confirm 后开放 `an publication review --task T`，输入 `{plan_id,plan_revision,node,request,delivery_attempt,material_revision,action,feedback?,idempotency_key}`，action 取 `changes_requested|rejected|publish`，返回 `{review_id,status,cursor}`。加载预览成功才记 viewed；沿用 surfaces 的 seen/schema 检查和 confirmation 的展示物校验。Publish 在同一决定中记录精确版本的肯定收据，并仅批准匹配此次目的地、文件绑定和版本的待发路线；调度成功才产生 delivery。事务后失败可按收据恢复。多文件须冻结完整绑定集。
7. **确认时退回。** 两个负向动作均原子封住旧 delivery attempt、撤销待发布请求、记录原文及目标。补充要求 agent 从现有结果拟修订；拒绝要求丢弃该候选并重拟。两者都回 Plan，须再次 Run，再审新候选。普通 confirm 的 `{confirmed:true}` 本身不足以发布；CLI、graph respond 和执行器须走同一审批准入，避免从旧接口对过期请求放行。

### 存储、等待与读取

- 复用 An 的事务型对象存储，新增不可变 `plan_revision`（task、plan_id、版号、前版、指令/反馈 cursor、图基线、摘要、步骤、节点、路线、stamp）和 `plan_review`（阶段、动作、原文、controller identity、精确目标、幂等键、时间、cursor）。每任务保存当前指针和已消费的提交/交付收据引用。写版本、决定、指针及 graph event 同事务完成，无须另建 Studio 数据库。并发操作仅一方可改变当前版，另一方得到 conflict 和当前目标。
- 扩展原 `an_graph_wait({after,timeout_seconds})`。新增 `instruction_received`（新的人类指令）、`review_feedback`（两个阶段的 changes_requested/rejected）、`plan_approved`（可提交）及 `awaiting_plan_review`（尚待人审）。前三者返回最早的未读事件，含 `cursor,instruction_cursor,text` 或 `cursor,stage,plan_id,plan_revision,review_id,action,feedback`。返回游标止于该事件，优先于持续性的 completed/awaiting 状态，避免漏掉交付后的追问；没新事件时沿用现有超时和阻塞语义。Publish 完成继续用 completed + deliveries。
- 扩展 runner 的 wake_events 和 `examples/agents/codex_agent.py` 的白名单、提示及事件解码。agent 已退出时也要收到反馈、批准、最终 delivery；按 review_id/指令游标及已提交、已交接记录消重。等待中的 agent 与 runner 共享同一事件事实，恢复后按收据对账。停用 runner 时保存指令并显示“等待 agent 连接”。
- 新增 controller 只读 CLI，均返回 task 范围的投影：`an plan show --task T [--revision R] [--plan-id P]` 返回版本、steps、图、routes、状态与执行关联；`an plan history --task T --after C` 返回版本与评审摘要；`an graph --task T conversation` 输入 `{after,limit}` 返回人的原文、agent 的 say、评审、关联版本与游标。分页统一 `{items,next}`。让 agent 通过新增只读 `an_plan_get({plan_id?,plan_revision?})` 取回当前或指定稿，按自己的权限裁剪反馈和历史。
- Compose 增加 `an graph --task T catalog`，复用 `runtime::catalog`，仅投影输入名及可用 spool 的名称、摘要、镜像引用；有权且有实际大小时才显示大小。Run 的 task_view 增加允许展示的依赖边、状态、镜像和时间。确认面板返回授权预览及 `{artifact,version,material_revision,blocks:[{id,bytes}]}`；映射 UTF-8 字节区间到页面中的可选句段，支持重复句和 HTML 转义。
- 点击块通过 host 白名单动作 `block-sources` 调已有 `an provenance --task T sources`，输入 `{artifact,version,block}`，返回现有 `{precision,blocks,edges}`。host 先校验所点块属于当前可见预览或交付；逐跳过滤仍交给 provenance。保留文件级 graph sources 入口。无声明时展示文件级来源，无读取权时只显示允许的路径。

## 权限与兼容

- `architecture.toml` 规定 provenance 经 CLI/MCP facade 进入，grant 与 inbox 有专属存储边界；`studio/architecture.toml` 规定 HTTP 层只依赖 an_host.client。新增操作登记到 host 白名单，controller 持 turn，agent 仅持委托 token。Rust core 保持通用，release 的键名、步骤名和块声明留在 examples。
- 阶段 2 的工作区新任务默认沿用 scope 流程；可在 Studio 配置中设定 `agent.plan_review_required = true`，从创建时启用计划评审。阶段 4 交付评审界面后再切换默认值。附着旧任务须由 controller 显式启用并核对在途活动后才进入此流程。标志在服务端持久化，agent 无法关闭。覆盖 graph submit 的 CLI/MCP、直接 an_run/an_publish/an_handoff、可变 spool、外部 MCP 调用及内部扩图等旁路；首期仅允许已批的静态 run 图及 host 生成的评审/交付节点，其余可执行操作对该模式默认拒绝。retry、supersede 或新增节点需纳入新版本；旧 scope、一次性许可、直接 decision answer 均不能代替计划或发布收据。
- 实际运行、数据流、预览、导出仍逐项核对 workspace policy、task grant、当前 authority 和不可变产物版本。在调度/发布生效点复核，覆盖授权变更、并发退回与重启。新指令使未消费旧批准过期；运行中收到改动后停止派发旧计划未启动步骤、冻结发布，记录已启动 attempt 的实际结果，允许新计划明确复用。

## 界面与原型对应

| 屏幕 | 真实交互与数据 |
|---|---|
| Compose | 独立居中布局，列出任务输入与可用 spools。发送非空指令后显示等待起草；示例快捷词只填输入框。 |
| Plan | 左侧虚线图显示 planned，右侧按顺序列一句话步骤、读入文件、拟发布文件与目的地，可展开预览/交接路线。顶部显示指令及计划版号，下面保留会话。单输入框对应“补充细节 / 拒绝 / 运行”。提交评审后等待真实新稿或准入回执。 |
| Run | 同一张图显示实际 attempt 的排队、运行、等待、完成或失败；点节点看输入输出、镜像及耗时。下方可发新指令，下一版获批前保持旧运行记录。 |
| Confirm | 默认选中交付候选并展示实际页面；鼠标或键盘选句后，沿块引用展开“页面句段 → 分支产物 → 事实 → 输入条目”。同一输入框对应“补充细节 / 拒绝 / 发布”。沙箱预览保持无主页面权限，评审按钮在可信父页面；来源文本按权限显示。 |
| Delivered | 从真实 delivery 显示最终文件并交回 agent，保留只读页面与句子溯源。下一条指令显式引用该 delivery；开放任务继续 instruct，已关闭任务由 host 在同工作区续建任务并重新授权。每次追问都进入 Plan。 |

布局、窄屏堆叠、键盘选点和阶段切换参照 `target/prototype/an-studio.html`。原型中的翻译节点、内部标记、耗时和来源链是样例，实际界面从 catalog、授权投影及运行记录取值。

## 分期与验收

| 阶段 | 独立验收 |
|---|---|
| 1. 草稿、审批、执行门禁 | Rust 集成测试用最小静态图验证提议和两次退回均为零 attempt；空补充失败、无理由拒绝成功。双窗口审批、旧摘要、篡改 argv、直接 run/publish、越权 token 全部被拒；批准后合法重试只产生一次提交。运行架构测试。 |
| 2. 指令、唤醒、读投影 | 扩展 `studio/tests/test_runner.py`、`test_controller.py` 与 MCP 测试。分别用正在 wait 和已经退出的假 agent 处理 instruction → 补充 → v2 → 拒绝 → v3 → Run；重启核对历史、原文、游标及无重复运行。覆盖无 command、撤权和旧任务。 |
| 3. 确认、退回与溯源 | 将 release 的不可变 material/blocks 登记提前到 Confirm 前，按实际 attempt 分配版本并解析引用。对未发布页面点击首句，断言 page → announce → facts → release；另验受限来源、重复句及 UTF-8 区间。确认时分别补充、拒绝，断言零交付、旧 attempt 无法发布；新版本经 Run、Publish 后只交付一次。 |
| 4. 五屏与 release 端到端 | 扩展 `tests/agent_trial.py --case release` 的 person 模拟器，用上述 CLI 走 v1 补充、v2 无理由拒绝、v3 Run，再从 Confirm 退回、重审、Publish；记每次 review_id、版号、attempt、delivery 和 agent 接收文件的事件。保留原五项 release 断言，并验证交付后追问产生新稿。浏览器在桌面/窄屏实际点击五屏、键盘选句，刷新能还原当前阶段。 |

**可独立交付的诊断修复。** 最新记录 `target/agent-trial/20261201T134932.263379Z/events.jsonl` 第 31 行：节点 confirm 未声明 save，却提交两个输出；agent 修正后最终交付成功。建议在 `src/graph/admission.rs` 返回：`Node 'confirm' (surface) has no save binding. Expected outputs ["response"], got ["response","document"]. For confirm-release use ["response"] and keep the page in inputs.doc. A surface with save requires ["response","document"] in that order.` 面板名和绑定名从实际请求取值。分别测试有/无 save 及输出顺序，验证报错后没有新增节点。

## 需用户定案的取舍（已定案）

- 运行中收到新指令时，已启动的步骤继续至结束，未启动的步骤停止派发，发布立即冻结。不提供“取消在途步骤”操作。
- 每版计划都是完整的静态图。执行期间图不扩展；任何变更（包括 expand 原本会生成的节点）均须另提新版，由人重新评审。计划评审模式拒绝动态扩图。
- 使用一个 Publish 按钮，同时表示“内容准确”和“批准发布”。按钮旁列出本次交付的全部文件、各自版本及目的地。
- Studio 的计划审阅卡片已上线（`c84156d`），但新任务仍默认不开启计划审阅。确认阶段的“补充 / 驳回 / 发布”完成后，再把 `agent.plan_review_required` 改为默认开启（2026-12-15 定）。改默认值会改变 controller 握手核对的有效配置，届时仍在运行的旧 controller 需按提示重启一次。

## 第 2 期已知遗留问题

- **已解决（加固第 4 步）。** 旧版声明面板有提交归属凭据时可按原请求列出和回答。缺少凭据时 controller 签发独立的新确认请求，旧请求退役并保留审计关联。回归用例 `previous_reviewed_panel_keeps_cursor_review_and_receipts`、`previous_unproven_panel_issues_one_linked_controller_request`。
- **已解决（加固第 4 步）。** detached controller 在连接时协商协议和 `wake-authority` 能力。缺能力时提示作用于原目标的完整重启命令，显式和省略的默认设置均可重连。回归用例 `test_version_window_and_restart_command`、`test_effective_configuration_reconnect_and_stop`。
- **已解决（加固第 2 步）。** 停止回执、当前事件与历史事件按每个 run 的任务与生产权限筛选 ID，实际取消覆盖全部目标。回归用例 `stopped_run_ids_follow_each_producer_in_receipt_state_and_history`。
- **已解决（加固第 2 步）。** 同任务已发布交付在权限轮换后仍列出可申请类型，查看证据正文时重新检查 preview/log 权限。回归用例 `same_task_published_source_types_survive_rotation`。
- **已解决（加固第 2 步）。** 重放无 `reply_to` 的消息时，按回执游标核验原消息当前可见性。回归用例 `message_replay_without_reply_to_requires_visible_original`。
- **已解决**：运行中权限变化会使旧唤醒的 MCP 调用及等待失效。runner 终止旧进程，在新权限下为待处理事件启动独立的 Codex 会话（`src/permission.rs`、`studio/an_host/runner.py`、`examples/agents/codex_agent.py`）。
- **已解决（加固第 3 步）。** 文档写入节点失败、取消或被替代后，调度器将对应终态和事件一起提交。CLI 刷新与重启均保留终态，回归用例 `document_writer_terminal_state_survives_refresh_and_restart`。
- 节点可见性检查需要扫描提交事件，长历史下的性能尚未测试（`src/graph/projection/visibility.rs` 的 `visible_definitions`）。

架构改进方案另行评审
