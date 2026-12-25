# 执行 Harness 与模型路由

MiuMiu 统一保管会话、上下文、工作与执行回执，通过 `AttemptCoordinator` 调度不同执行 Harness，并通过 `LlmRouter` 管理模型路由与运行预算。

## 执行 Harness

每轮新对话或 `Work` 轮次进入 `AttemptCoordinator` 后，宿主先持久化候选 profile、能力列表、选定版本、输入来源与工作区，再启动选定驱动，并在 MMDB 中记录 `Attempt`、fence、控制修订、产物版本与事件游标。

| Harness | 执行方式与范围 |
| --- | --- |
| `builtin` 与已保存的本地 Profile | 使用已配置模型、冻结工具快照与宿主权限校验；本地 Profile 可进一步限制模型、工具集、调用次数与 token 预算。写操作审批绑定到确切 Attempt 与目标。 |
| `codex` | 以 `codex app-server --stdio` 的稳定协议驱动 Codex（要求 0.179.0 或更新，版本不符时候选写明找到的版本），用你平常的 `~/.codex`：共用登录、配置与 MCP server，这些线程也出现在你的 Codex 历史里，清除 MiuMiu 的会话不会删它们。每个尝试拉起一个进程，环境只有它要的变量（另透传 `CODEX_HOME`）；它不在 MiuMiu 给外部 agent 的 `sandbox-exec` 下运行（Codex 自己的命令沙箱在那里面起不来），命令由 Codex 按下面的模式自己约束，所以 Codex 与它跑的命令读得到 MiuMiu 的数据目录，包括 `config.json` 里的密钥与 daemon 的能力文件；`full-access` 下命令还写得到，而计划模式以外的每一种模式里，Codex 不问就调用的你的 MCP 工具（例如 `node_repl`）也在任何沙箱之外运行、写得到它，读得到能力文件的 Codex 与这些工具还能调 daemon 的控制 API（例如回答审批）：这些你都已确认接受（见 `docs/plans/2026-12-h-line.md` §0.4 的 O5 与 §11 第 9 条）；在轮次的工作区里开一个线程（续用时接着会话上一轮的线程，Codex 已没有那个线程时开新的），发去披露包，回答边生成边显示。每一轮按模式带上 Codex 的权限：计划模式只读、从不询问，线程里还关掉你的 MCP server（连同插件与连接器带的，打开线程后逐个核对，有一个关不掉或者没列出来，这一轮就不开始；你的 Codex 钩子不在此列）；`approval-required` 只读、Codex 不信任的操作先问；`auto-accept-edits` 可写工作区、要更多时先问；`auto` 同上，但由 Codex 自己的审阅者回答；`full-access` 不设沙箱、不问。只有 `full-access` 能联网，调用的特性缺 `network/web` 时最高 `auto-accept-edits`；缺 `workspace/write` 时只在计划模式下运行；Codex 在计划模式以外会不问就执行它认为安全的命令，MiuMiu 拦不住，所以调用的特性没有 `process/shell` 时（例如 research bundle）Codex 不可用。Codex 问的命令、文件改动与权限交给你决定（涉及受保护目录的改动、调用不许联网时的联网请求当场拒绝），你本会话内同意过的同样请求之后直接放行（同一条命令在沙箱外重跑、写进命令的 stdin、认不出的请求只算这一次）；MCP server 的提问与工具要你输入的请求一律婉拒并记下。重启后 daemon 另开一个 Codex 从线程里读回这一轮（`turn/start` 的回执丢了也找得回）。研究 Work 可以选它：回合总在计划模式下运行，读 Work 指定的 Git 检出，回答在路由固定的提交上结算成回合报告（ACP agent 不跑 Work 回合，见 `acpAgents` 一行）。限度：计划模式以外的模式照常用你 `~/.codex` 里配置的 MCP 工具，Codex 调用它们不问也不经过 MiuMiu，这样的一轮重启后按可能改过东西对待（验收里 `auto-accept-edits` 的一轮就不问地用 `node_repl` 读了两次文件）；真实验收里看到的审批只有工作区外的文件改动（进了审批队列、拒绝后没有写），命令与权限的审批还只对照假的 app-server 测过。 |
| `claude-code` | 通过 stdio 驱动 `@anthropic-ai/claude-agent-sdk` `0.3.322`（自带 Claude Code `2.1.322`）的适配器（清单见 `src/harness/drivers/claude-sdk/package.json`，驱动只认这个版本），复用同一宿主 Git broker。需配置 `MIUMIU_CLAUDE_SDK_DIR`（指向固定 Node 依赖的绝对路径）及 daemon 的 Anthropic 凭据。 |
| `acpAgents` 的每个条目（例如 `agy`） | 以 Agent Client Protocol（ACP，协议 v1）驱动配置的 agent，每个尝试拉起一个进程：在轮次的工作区里开一个会话（续用时加载上一轮的会话，agent 已没有那个会话时开新的），发去披露包，把 agent 的回答写进轮次，回答的文字边生成边显示。进程在 `sandbox-exec` 下运行，读写不了 MiuMiu 的数据目录（含 `config.json` 里的密钥），环境只有它要的变量。尝试在条目 `modes` 把它的模式对应到的 agent 会话模式下运行（Antigravity：计划对 `plan`，`approval-required` 与 `auto-accept-edits` 对 `default`，`auto` 与 `full-access` 对 `auto`），agent 请求的每个权限由 MiuMiu 按尝试的模式回答：涉及受保护目录（MiuMiu 的数据目录与 `~/.ssh`、`~/.aws` 等凭据目录）的操作不论哪种、什么模式一律拒绝，与内置 harness 的文件工具一样；计划模式只放行读、搜索与思考；`auto-accept-edits` 及以上放行所有路径都在工作区内的编辑；`full-access` 放行调用的特性允许的一切（缺 `workspace/write`、`process/shell`、`network/web` 时对应的编辑、命令、联网一律拒绝）；agent 在 `auto` 与 `full-access` 下跑命令、联网多半不问，这种拒绝就落不到它头上，所以调用的特性缺 `process/shell` 或 `network/web` 时（例如 minimal bundle），它最高在 `auto-accept-edits` 下运行，尝试记下这次回退；同样的原因，在比会话工作区更窄的检出里它不在 `auto` 与 `full-access` 下运行；其余交给你决定，你本会话内同意过的同样请求之后直接放行（只说了标题、没给出命令内容也没给路径的请求，本会话同意只算这一次；agy 的命令请求带模型写的说明与等待时长，同一条命令下一次多半算不同的请求，会再问你）。只放行一次，从不替你答应「总是允许」。agent 自己换到更宽的模式时，这一轮被取消、等你核对。真实的 agy（1.6.4）在改家目录里的文件、跑命令之前请求过权限，只给「允许一次」「拒绝一次」；验收里它的请求被拒绝过（你拒绝的那次），取消这一轮时等着的请求先被回答「已取消」，还没有一个真实的请求被放行过。拒绝 agy 的一个请求时（验收里是你拒绝的那次），它不再做这一轮剩下的事、也不给回答就结束，这一轮以失败结束，而不是像别的 harness 那样跳过这一步、接着做；失败的原因写明它是在一个请求被拒绝（你拒绝、审批过期或按模式拒绝）之后不给回答就结束的：「the agent ended its turn without an answer after one of its requests was refused」。但验收里它在 `default` 模式下有两处编辑没请求权限就做了：工作区里一处、工作区上一级目录里一处，工作区在临时目录（`$TMPDIR`）下；家目录里的那处它问了。它按什么决定问不问还不知道（只在临时目录下不问，还是在工作区附近不问，都说得通），工作区不在临时目录下时没有观察过。这样的编辑不经 MiuMiu 就做了，MiuMiu 只在事后记下它的工具调用，`auto-accept-edits` 的工作区包含检查管不住它们，`approval-required`（同样对到 `default`，没在真实的 agy 上试过）多半也管不住；你已接受这项风险（见 `docs/plans/2026-12-h-line.md` §11 第 10 条）。桌面端模式选择里各档的提示说的是 MiuMiu 怎样回答 agent 问的，下面另有一句对所有外部 agent 都成立的脚注：外部 agent 自己决定哪些操作要问，可能不问就改文件、跑命令，计划模式也一样，它不问就做的不会到你这里；`miumiu harness … --approve-writes` 的说明同样写明。agy 报告的 token 用量 MiuMiu 还不记，ACP 尝试的用量为空。聊天里默认 `auto-accept-edits`；调用的特性没有 `workspace/write` 时只在计划模式下运行。ACP agent 不跑 Work 回合：研究回合在计划模式下跑，agy 的 `plan` 模式先交一份计划、等你确认再做（第 25 步验收实测），交不出研究回合要的 JSON 报告，回合多半以「invalid work report」失败、照样花掉活跃时间与额度，你已决定先停用研究 Work 交给 agy。探针对每个 Work 回合都报不可用（不只 agy），候选写 `an ACP agent runs no Work round`：固定 ACP agent 的研究回合（`miumiu work create --harness`、`work revise` 与 `work reopen --spec-file` 都能把它钉在 Work 上）在路由被挡，不拉起 agent，Work 以中断待恢复、等你取消或改规格；只是偏好它的回合由别的 harness 跑。编码 Work 本来就不用外部 agent。计划一行对到 agy 的哪个模式仍待定（`docs/plans/2026-12-h-line.md` §11 第 11 条），重新打开之前先问你。 |

- **路由优先级**：自动选择按“会话偏好 -> 启用的 `harnessAdvisor` 建议 -> 近期成功记录 -> `builtin` 默认”依次决定；Codex 只在配置了 `codexAppServer` 时参加路由（还要求调用授予 `process/shell`），Claude Code 在 `claudeCode.enabled` 为 `false` 时不参加；ACP agent 去掉 `acpAgents` 里的条目就关掉了。
- **披露给外部 agent 的内容**：外部适配器只拿到本轮问题与工作区；`--disclose-history` 另外带上最近可见的对话，`--disclose-standing-orders` 带上 standing orders。个人记忆与知识记忆从不发给外部 agent（记忆只在内置驱动的请求里注入）；Work 两样都不披露。
- **模式**：轮次按运行模式（`approval-required`、`auto-accept-edits`、`auto`、`full-access`）与交互模式（`plan` 只读、`default`）运行，profile 可以给两者设上限。内置 harness 在每个效果之前过闸门：`plan`（`miumiu harness … --checkout`）只读，看不到会写或跑命令的工具，读的是指定目录现在的样子（不必是 Git 检出；只有外部审阅驱动与 Work 的研究回合读固定的提交）；`approval-required`（`--approve-writes`）时每个写文件、跑命令、调外部工具的效果都要审批；`auto-accept-edits` 时工作区里的编辑直接执行，命令仍要审批；`full-access` 与不指定时一样，不询问。读、子调用与只写 MiuMiu 自己记录的工具（如 Work 的报告、`work_intake`）在任何模式下都不询问。不指定模式时，聊天里的内置 harness 跑 `full-access`，外部 agent 与无人值守的 Work 回合跑 `auto-accept-edits`；聊天轮次没指定的模式取会话的设置（话题跟随会话），用 `miumiu session mode <id> <mode> [--plan]` 设置，`miumiu harness prefer` 只改偏好的 profile、不动模式。内置 harness 没有替你决定的审阅者，要求 `auto` 的轮次按 `approval-required` 运行，尝试记下这次回退；只读审阅驱动总在 `plan` 下运行；它接手要求改东西的轮次只在你这一轮固定它或会话偏好它时，不会因为近期成功、顾问建议或作为兜底被自动选上。config 的 `maxRuntimeMode`（默认 `full-access`）是所有轮次的上限：要求更宽模式的轮次被拒绝（候选的原因是 `mode_refused`；所有候选因同一个原因被拒时，路由决定也写那个原因，这里就是 `mode_refused`，不再只说 `no_eligible_profile`），没有要求的降到上限。审批用控制命令 `decide` 回答（`accept`、`acceptForSession`、`decline`、`cancel`），尝试记下请求的类别（`command`、`file-change`、`permission`）、对象（工具名加实际输入的摘要）与回答；`acceptForSession` 另记下主人对这个对象的同意，本会话之后同一个对象（例如同一工作区里的同一条命令）不再询问，换了工作区就是另一个对象，照问；子 Agent（`delegate`）的请求按发起它的会话算，主人在那里给的本会话同意对它同样有效；清除会话时这些同意一并删除。`cancel` 拒绝并停下提问的这一轮。聊天里的审批 15 分钟没有回答就按拒绝处理；Work 回合的审批最多等到 Work 的活跃时间用完（等待也算活跃时间），至多 24 小时。`miumiu chat` 里的轮次等审批时就地提示 `[y]es / [s]ession / [n]o / [c]ancel`，会话的事件流（`/v1/events`）推送 `approval_requested`、`approval_resolved` 与 `approvals_changed`，子会话的审批推到它的根会话。`miumiu approvals` 列出等你回答的审批（`GET /v1/approvals`，也含停在审批步骤上的图运行），`miumiu approve <id> [--for-session|--decline|--cancel]` 按列表里的 id 回答，不必知道尝试的键与控制修订号；`miumiu harness control … approve|deny` 是 `accept` 与 `decline` 的写法。
- **只读审阅与预算门控**：外部适配器用于只读代码审阅（只在 `plan` 下运行）；若请求有 token 或模型调用次数的硬上限，而适配器的模型调用不经 daemon 计量，记录阻塞决策而不放行。截止时间与 Work 的活跃时间不再挡住外部适配器：到点时（截止时间过了，或 Work 的活跃时间用完）daemon 取消它的尝试，之后才交来的回答按取消处理，回合拿不到报告。后续轮次可通过内置 `review_evidence` 工具在源仍可见时查看审阅报告与 Git 摘录。
- **队列、纠偏、交接与恢复**：
  - 排队的 `Followup` 启动新轮次；`Steer` 可进入下一个符合条件的原生执行步，回执记录消费各输入的确切步次。
  - 会话一次只进行一轮：上一轮还开着时（等你核对它最后怎样了，或它的结果还在等重试写进对话），新消息留在队列里等，不开始也不失败，会话视图的 `queued` 列出它与它在等什么（排在前面的消息、等你核对的那一轮、结果在等写进对话的那一轮及其重试的次数、下次时间与最近的错误、还在跑的上一轮，或轮次名额）；`miumiu chat` 在消息开始之前照这个打一行 `[waiting: …]`；那一轮一结束（你核对之后、重试写进去之后），它自己开始。等的时候撤回它，它立即结束。以前上一轮等你核对时，新消息被记下、随即因 `session_busy` 失败；上一轮只是结果在等重试写进对话时，新消息照常开始，现在要等那一轮结束：等着的消息让重试立即再试一次（见下一条），存储已经恢复的，那一轮随即写进去、关上，消息开始；一直写不进去时至多约 85 分钟，桌面端这期间只把消息显示为进行中，不说明在等什么。
  - daemon 重启后，排队但尚未开始的输入不会自动执行：它们被标为已撤回，所在会话收到一条提示，请你按需重新发送。
  - 一轮的结果没能写进对话时（例如存储暂时出错），这一轮照旧显示为进行中，daemon 在 30 秒后重试，等待成倍增长到 10 分钟，最多 12 次（约 85 分钟；重启不会让次数从头算，每次启动时的那次尝试也算一次）；写进去之后这一轮照常结束，桌面端随即刷新。有消息开始在这一轮后面等时，daemon 不等到点就立即再试一次，之后会话的队列有变化（又来了消息、有消息撤回）时也再催，同一轮两次这样的尝试至少隔 5 秒；这样提前的尝试失败了不算进 12 次，也不推迟原来的下一次重试。重试用完，或这一轮已被撤回，这一轮以失败结束，并写明「the answer could not be shown」与原因。Work 回合的结果照旧由 Work 收尾。
  - 交接（handoff）关闭旧 Attempt，携带已验证效果与产物引用，在同一 `Run` 下绑定新 fence。从会改东西的模式下的 ACP agent 交出时，宿主没有看到它做了什么，交接记录写明它的效果未知，并列出你放行过的请求与它报告的编辑、命令等工具调用（标明是 agent 自己报告的）。
  - 重启后可通过 `miumiu harness observe` 核对原生回执；daemon 启动时自动观察一次，观察得到结果的一轮在这次启动里就写进回答并结束，不必等下次重启；观察不到结果的，在计划模式下跑的一轮什么也没改，结束为中断，其余效果仍未知的记录保持租约直至核对完成；只因委派的子 Agent 而说不清的一轮，子 Agent 已经结束或没开始时，启动时自动核对（actor 为 `recovery`），不等你。核对由主人说明这一轮最后怎样了（已完成、已失败或已取消）并附一段说明：`POST /v1/harness/attempts/reconcile` 只要尝试的键，daemon 记为主人的对账；已完成要求尝试留有回答，否则被拒、照旧待对账。`miumiu harness control … reconcile` 照旧可用，actor 自填。
  - 外部审阅尝试（Claude）绑定的 profile 修订只含驱动、它要求的只读配置、密钥与固定检出，不含工具自己报告的配置；检出有了新提交，修订就变，尝试不再续用。Codex 的修订只含驱动与工作区，Codex 更新或你重新登录之后照样续用线程、重启后照样读回。
  - 路由每轮都探测准入的外部驱动，但只在第一次、工具的可执行文件变了之后（Claude 另在派发与重启后观察时它的进程没起来之后）才拉起它的进程核对版本；版本不符时候选的原因写明它报告的版本，换了可执行文件才再试，其它失败下一轮再试。
- **Session Goal**：会话目标绑定 `Work` 与固定计划，由 Work 引擎结合人工审阅、有限轮次上限、待办状态与周期计划（带稳定 occurrence ID）逐轮受理。
- **CLI 入口**：`miumiu harness candidates|submit|receipt|show|events|artifact|observe|profiles|save-profile`。

## LLM Provider 与任务路由

- **内置 Provider（按 Cargo Feature 编译）**：
  - `provider-anthropic`：`AnthropicModel`（Anthropic Messages API）
  - `provider-openai`：`OpenAiResponsesModel`（OpenAI Responses API）
  - `provider-codex`：`OpenAiResponsesModel`（ChatGPT Codex 订阅 Responses 接口）
- **任务路由（`llm.routing`）**：
  - 必填路由（配置任意路由后两项及其凭据必须通过校验）：`chat`、`general`。
  - 可选路由：`topic_router`（未配置时回退至 `general`）。
  - 旧配置中的 `memory_dream`、`memory_lawyer` 路由（随 Dream/Lawyer 管线退役）在读取时忽略，不再校验其凭据；其它未知路由键仍会报错。
  - 首次使用跳过向导时允许 `llm.routing` 为空对象 `{}`，待用户后续在设置中配置。
- **实时切换与推理强度**：`POST /v1/models/chat-route` 支持运行时切换聊天模型与可选 `reasoningEffort`（`low` / `medium` / `high` / `max`）。
- **容错与模型清单**：`LlmRouter` 负责路由选择、重试、回退与熔断；内置模型清单（`assets/catalog-default.json` 及 `~/.miumiu/catalog/catalog.json`）支持通过 `miumiu catalog` 与 `/v1/catalog/*` 查看、刷新、对比与重置。

## 运行预算与检查点

- Agent 运行默认由任务完成驱动，无硬性轮次、token 或时长上限。
- 内置执行循环在同一窗口累计执行 32 个模型步后主动请求检查点，由宿主持久化进度并在同一 `Run` 内继续推进。
- 可通过 `agents.runBudget`（`maxModelIterations`、`maxTotalTokens`、`maxDurationSecs`，省略维度即不限制）配置硬预算，触达后保留已完成工具结果，并以类型化终止原因（`iteration_limit`、`token_budget`、`deadline`）结束未完成轮次。`delegate` 派出的子 Agent 只能用发起它的轮次剩下的额度（扣掉轮次自己与先前子 Agent 用掉的调用次数、token 与时间，再与 `agents.runBudget` 取小），调用次数另留一次给发起它的轮次作答，所以子 Agent 用完了它的额度，轮次仍能交回结果；返回后它用掉的计回发起它的轮次；没有可给的额度时 `delegate` 不派出子 Agent。token 与时间不留：子 Agent 用光了它们，发起它的轮次在下一步停下。
- 协作式取消与重复相同工具调用检测作为独立安全机制持续生效。
