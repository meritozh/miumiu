# 执行 Harness 与模型路由

MiuMiu 统一保管会话、上下文、工作与执行回执，通过 `AttemptCoordinator` 调度不同执行 Harness，并通过 `LlmRouter` 管理模型路由与运行预算。

## 执行 Harness

每轮新对话或 `Work` 轮次进入 `AttemptCoordinator` 后，宿主先持久化候选 profile、能力列表、选定版本、输入来源与工作区，再启动选定驱动，并在 MMDB 中记录 `Attempt`、fence、控制修订、产物版本与事件游标。

| Harness | 执行方式与范围 |
| --- | --- |
| `builtin` 与已保存的本地 Profile | 使用已配置模型、冻结工具快照与宿主权限校验；本地 Profile 可进一步限制模型、工具集、调用次数与 token 预算。写操作审批绑定到确切 Attempt 与目标。 |
| `codex` | 需要 Codex 0.179.0 或更新版本和 `process/shell` 授权。沿用本机登录与 Codex 自己的沙箱。计划模式新开线程并限制 MCP 配置。清除 MiuMiu 会话不会删除 Codex 的本机历史。 |
| `claude` | 运行本机 Claude Code，复用 `~/.claude` 登录。计划和逐次审批使用 `Ask`，其余档位使用 `AcceptEdits`。即便是完全访问也保留权限回调。 |
| `antigravity`、`grok`、`acp` | 在会话中确认 `modes` 映射和可选模型。自定义 `acp` 可指定命令与参数。这三类仅供聊天，不运行 Work 回合。 |

外部驱动在授权的工作目录运行，可看到未提交的内容。Claude Code、Antigravity、Grok 和自定义 agent 在 macOS 的 `sandbox-exec` 下运行，MiuMiu 的私有数据受到保护，agent 仍能使用本机登录。Codex 使用自身的沙箱。MiuMiu 只能裁决 agent 实际提交的权限请求，遇到受保护的目标就拒绝。请只配置你信任的程序。

- **选择驱动**。默认只有 `builtin`。外部驱动来自 [`harnesses` 配置](clients-and-daemon.md)，表中列出的是 `kind`，选择时用你指定的 id。自动路由依次考虑会话偏好、启用的 `harnessAdvisor` 建议、近期成功记录和 `builtin`。
- **披露给外部 agent 的内容**：聊天默认向外部适配器披露本轮问题和工作区。agent 自己的会话可以保留之前收到的内容。`--disclose-history` 另外带上最近可见的对话，`--disclose-standing-orders` 带上 standing orders。个人记忆与知识记忆从不发给外部 agent（记忆只在内置驱动的请求里注入）；Work 两样都不披露。
- **模式**：轮次按运行模式（`approval-required`、`auto-accept-edits`、`auto`、`full-access`）与交互模式（`plan` 只读、`default`）运行，profile 可以给两者设上限。内置 harness 在每个效果之前过闸门：`plan`（`miumiu harness … --checkout`）只读，看不到会写或跑命令的工具，读的是指定目录现在的样子（不必是 Git 检出）；`approval-required`（`--approve-writes`）时每个写文件、跑命令、调外部工具的效果都要审批；`auto-accept-edits` 时工作区里的编辑直接执行，命令仍要审批；`full-access` 与不指定时一样，不询问。读、子调用与只写 MiuMiu 自己记录的工具（如 Work 的报告、`work_intake`）在任何模式下都不询问。不指定模式时，聊天里的内置 harness 跑 `full-access`，外部 agent 与无人值守的 Work 回合跑 `auto-accept-edits`；聊天轮次没指定的模式取会话的设置（话题跟随会话），用 `miumiu session mode <id> <mode> [--plan]` 设置，`miumiu harness prefer` 只改偏好的 profile、不动模式。内置 harness 没有替你决定的审阅者，要求 `auto` 的轮次按 `approval-required` 运行，尝试记下这次回退；只映射计划模式的驱动总在 `plan` 下运行；它接手要求改东西的轮次只在你这一轮固定它或会话偏好它时，不会因为近期成功、顾问建议或作为兜底被自动选上。config 的 `maxRuntimeMode`（默认 `full-access`）是所有轮次的上限：要求更宽模式的轮次被拒绝（候选的原因是 `mode_refused`；所有候选因同一个原因被拒时，路由决定也写那个原因，这里就是 `mode_refused`，不再只说 `no_eligible_profile`），没有要求的降到上限。审批用控制命令 `decide` 回答（`accept`、`acceptForSession`、`decline`、`cancel`），尝试记下请求的类别（`command`、`file-change`、`permission`）、对象（工具名加实际输入的摘要）与回答；`acceptForSession` 另记下主人对这个对象的同意，本会话之后同一个对象（例如同一工作区里的同一条命令）不再询问，换了工作区就是另一个对象，照问；子 Agent（`delegate`）的请求按发起它的会话算，主人在那里给的本会话同意对它同样有效；清除会话时这些同意一并删除。`cancel` 拒绝并停下提问的这一轮。聊天里的审批 15 分钟没有回答就按拒绝处理；Work 回合的审批最多等到 Work 的活跃时间用完（等待也算活跃时间），至多 24 小时。`miumiu chat` 里的轮次等审批时就地提示 `[y]es / [s]ession / [n]o / [c]ancel`，会话的事件流（`/v1/events`）推送 `approval_requested`、`approval_resolved` 与 `approvals_changed`，子会话的审批推到它的根会话。`miumiu approvals` 列出等你回答的审批（`GET /v1/approvals`，也含停在审批步骤上的图运行），`miumiu approve <id> [--for-session|--decline|--cancel]` 按列表里的 id 回答，不必知道尝试的键与控制修订号；`miumiu harness control … approve|deny` 是 `accept` 与 `decline` 的写法。
- **预算和报告**。外部模型调用不经过 daemon 的计量器。设置了 token 或模型调用次数硬上限时不能交给外部驱动。达到截止时间或用完 Work 活跃时间时，daemon 会取消尝试，迟到的回答不结算。内置 `review_evidence` 可以在来源仍可见时读取同一会话中保存的回答，省略参数时查找最近完成的计划报告。
- **队列、纠偏、交接与恢复**：
  - 排队的 `Followup` 启动新轮次；`Steer` 可进入下一个符合条件的原生执行步，回执记录消费各输入的确切步次。
  - 会话一次只进行一轮：上一轮还开着时（等你核对它最后怎样了，或它的结果还在等重试写进对话），新消息留在队列里等，不开始也不失败，会话视图的 `queued` 列出它与它在等什么（排在前面的消息、等你核对的那一轮、结果在等写进对话的那一轮及其重试的次数、下次时间与最近的错误、还在跑的上一轮、会话里别的还开着的轮次（例如直接调用的工具），或所有会话共用的轮次名额都在用）；`miumiu chat` 在消息开始之前照这个打一行 `[waiting: …]`；那一轮一结束（你核对之后、重试写进去之后），它自己开始。等的时候撤回它，它立即结束；只有这条消息存下的行读不出时例外：撤回失败，它一直等着，daemon 重启也起不来（见下一条，已知问题）。以前上一轮等你核对时，新消息被记下、随即因 `session_busy` 失败；上一轮只是结果在等重试写进对话时，新消息照常开始，现在要等那一轮结束：等着的消息让重试立即再试一次（见下一条），存储已经恢复的，那一轮随即写进去、关上，消息开始；一直写不进去时，重试约 85 分钟后用完、以失败结束那一轮，消息随即开始，你也可以先撤回消息或不等了；存储整体坏了时，结束那一轮与「不等了」同样写不进去（每 10 分钟再试），消息一直等到存储恢复，除非你撤回它（它的行读不出时撤回不了，见上）；等着的时候读不出会话也不会丢下它，它过一会儿再读（1 秒起，最长 30 秒），存储恢复、那一轮关上之后照样自己开始。桌面端把进行中的消息标成它在等什么，对账卡片旁边的卡片给出那一轮的失败次数、下次重试与最近的错误，以及「现在重试」（立即再试一次，不算进 12 次）与「不等了」（卡片说正在放弃时，不再试，直接以失败结束那一轮、不带它的回答；否则再试一次，仍写不进去就以失败结束那一轮、不带它的回答，原因写明是你不等了与最近的错误；回答这次写进去了、或那一轮已经带着回答关上时什么也不放弃）；桌面端重启之后还在排队的消息显示为一行、可以撤回，撤回的消息把文字与附件放回输入框（见 [客户端与 daemon](clients-and-daemon.md) 的桌面端）。
  - daemon 重启后，排队但尚未开始的输入不会自动执行：它们被标为已撤回，所在会话收到一条提示，请你按需重新发送。有一条排队的消息存下的行读不出时（例如值坏了，或是存储形状不同的版本留下的），重启不会撤回它，daemon 起不来，报的错也不提示 `miumiu reset`（已知问题）：趁 daemon 还在跑，先清除这个会话（`miumiu session purge`，会话的历史与记忆一并清掉；有挡着清除的东西时清不了，例如它在等的那一轮还开着）；daemon 已经起不来时，只能先 `miumiu service stop`、再运行 `miumiu reset`，所有会话、运行与 Work 的状态移到一边。
  - 一轮的结果没能写进对话时（例如存储暂时出错），这一轮照旧显示为进行中，daemon 在 30 秒后重试，等待成倍增长到 10 分钟，最多 12 次（约 85 分钟；重启不会让次数从头算，每次启动时的那次尝试也算一次）；写进去之后这一轮照常结束，桌面端随即刷新。只有回答仍没写进去的失败算进 12 次：回答已经写进去、只差关上这一轮时，之后关不上的失败不算（失败次数停在之前的值，等待照样成倍增长）。有消息开始在这一轮后面等时，daemon 不等到点就立即再试一次，之后会话的队列有变化（又来了消息、有消息撤回）时也再催，同一轮两次这样的尝试至少隔 5 秒；这样提前的尝试失败了不算进 12 次，也不推迟原来的下一次重试。重试用完，或这一轮已被撤回，这一轮以失败结束，并写明「the answer could not be shown」与原因；回答已经写进去、只差关上这一轮的不会这样结束：重试不放弃它，接着再关，关上时这一轮带着回答结束。Work 回合的结果照旧由 Work 收尾。
  - 交接（handoff）关闭旧 Attempt，携带已验证效果与产物引用，在同一 `Run` 下绑定新 fence。从会改东西的模式下的 ACP agent 交出时，宿主没有看到它做了什么，交接记录写明它的效果未知，并列出你放行过的请求与它报告的编辑、命令等工具调用（标明是 agent 自己报告的）。
  - 对支持观察的驱动，重启后可通过 `miumiu harness observe` 核对原生回执（这一轮的结果已在等重试写进对话的，observe 不自己写，让重试立即再试一次，所以重试正在以失败结束的一轮照样以失败结束）；daemon 启动时自动观察一次，观察得到结果的一轮在这次启动里就写进回答并结束，不必等下次重启；观察不到结果的，在计划模式下跑的一轮什么也没改，结束为中断，其余效果仍未知的记录保持租约直至核对完成；只因委派的子 Agent 而说不清的一轮，子 Agent 已经结束或没开始时，启动时自动核对（actor 为 `recovery`），不等你。Work 委派的一步存疑时，你回答 Work 关于这一步的问题，这一步的尝试随之由 Work 核对为中断（actor 为 `work`，证据是问题、你的回答与这一步，不是你的核对；你在回答之前已经核对的，保留你的记录）。核对由主人说明这一轮最后怎样了（已完成、已失败或已取消）并附一段说明：`POST /v1/harness/attempts/reconcile` 只要尝试的键，daemon 记为主人的对账；已完成要求尝试留有回答，否则被拒、照旧待对账。`miumiu harness control … reconcile` 照旧可用，actor 自填。
  - 外部尝试以 harness id、配置内容与规范化工作区确定修订。只有修订匹配的会话才可续用。agent 拒绝恢复时重新开一个会话，历史回放不会混进本轮回答。Codex 的计划轮次始终新开线程。
  - 外部尝试都无法在 daemon 重启后向原进程查询结果。尚未结算的只读计划按中断收尾，可能写入或自行扩大权限的尝试留给你核对。Codex 路由检查版本并按可执行文件身份缓存，通过后如文件被替换，派发前会重新检查。其他适配器在实际连接时报告名称与版本。
- **Session Goal**：会话目标绑定 `Work` 与固定计划，由 Work 引擎结合人工审阅、有限轮次上限、待办状态与周期计划（带稳定 occurrence ID）逐轮受理。
- **CLI 入口**：`miumiu harness candidates|submit|receipt|withdraw|show|events|artifact|observe|retry-projection|abandon-projection|profiles|save-profile`。`submit` 打印消息的 id（`message_id=`；重发用 `--message-id`，以前叫 `--request-id`，印的却是消息 id），`receipt` 与 `withdraw` 按它找消息；`withdraw` 只撤回还在排队的消息，打印 daemon 的回应（`text` 是你输入的文字，不含附件；`attachments` 按发送的顺序列出附件的路径与名字），已经开始或已撤回时以非零退出。`retry-projection`、`abandon-projection` 按尝试的键（`<run> <attempt> --fence <n>`，`miumiu chat` 的等待行与 `miumiu harness session` 的 `awaiting_projection` 给出）是等写进对话的回答的「现在重试」与「不等了」，没有这个回答在等、或回答已经在对话里时以非零退出。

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
