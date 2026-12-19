# 执行引擎与模型层

MiuMiu 将“任务编排与权限归属”保留在宿主内部，把“模型调用”和“具体执行循环/外部驱动”封装为可组合的运行时组件。

## 执行 Harness 与 `AttemptCoordinator`（`src/harness/`）

```text
Chat turn / Claimed Work round
        |
        v
AttemptCoordinator (`coordinator.rs`)
  |-- Routing (`routing.rs`): session preference -> harnessAdvisor -> recent success -> builtin
  |-- Admission & Budget check (`DriverTraits::admits`: the scope a driver declares it enforces)
  |-- Ledger (`ledger/`): persist Attempt, fence, control revision, artifact versions, cursor
  `-- Dispatch to `HarnessDriver` (`driver.rs`, registry `Drivers` built in the composition root)
        |-- BuiltinDriver (`builtin.rs`: builtin loop `BoundTurn` + frozen `ToolSetSnapshot`; runs every custom profile)
        |-- CodexDriver (`drivers/codex.rs`: app-server stdio 0.167.2 + Git checkout broker)
        `-- ClaudeSdkDriver (`drivers/claude.rs`: Node SDK 0.3.322 stdio + Git checkout broker)
```

- **驱动接口（`HarnessDriver`，`driver.rs`）**：每个 harness 都实现同一个 trait：`id`、`traits`、`probe`（路由问这个候选能不能跑，以及候选要记下的版本、profile 修订、固定检出与模型）、`run`（跑一个已提交的尝试）、`observe`（重启后读回已受理尝试的结果）。coordinator 不问自己拿着哪个驱动，只读它声明的 `DriverTraits`（contracts 的 `harness.rs`，候选按原样记下它）：`in_process`（在 daemon 里跑、边跑边写历史；派发出错时还停在 Dispatching 就没有效果）、`observable`、`meters_model_calls`（能否守住硬的 token 与调用预算；硬预算只算这两项，截止时间与回合的活跃时间对任何驱动都由宿主取消来执行：`should_stop` 在进程外驱动的截止时间过了、或它的回合租约停了（例如 Work 的活跃时间用完）时记下停止，之后交来的回答判 `Cancelled`）、`input`（会话窗口 `SessionWindow` 或披露的文本 `DisclosedText`）、`workspace`（`Optional`，或只读一个显式工作区的固定提交 `PinnedCheckout`）、`resumes_native_thread` 与 `modes`（`PlanOnly`，或它能跑的运行模式集合 `Runtime`；内置驱动没有替主人决定的审阅者，不跑 `auto`）。准入（`Admission::admits`，`routing.rs`）、候选的描述、交接收窄（`AttemptScope::narrow`）、打包与交接说明、交给驱动的输入、续用原生线程、派发出错时是否已有效果与启动观察都按这些性质决定。候选会跑的模式由纯函数 `permission::resolve` 定（`Candidate.mode`）：请求按来源取第一个有值的（调用自己的选择；聊天再取会话设置 `SessionHarness`，话题跟随会话；Work 的选择就是规格），没有就取调用方的默认值：聊天里内置驱动 `full-access`、其余驱动 `auto-accept-edits`，Work 回合（以及将来非 Work 图的 Agent 节点，`Caller::Unattended`）一律 `auto-accept-edits`。界限（`Bound`）是 config 的 `maxRuntimeMode`，将来子调用再加上父级的有效模式：请求高于界限就拒绝这个候选（`mode_refused`，原因写明两档），默认值高于界限就降到界限，默认值不是请求。profile 的上限随后收窄，不拒绝。驱动跑不了时回退并记 `fallback`：`PlanOnly` 的驱动把尝试放在 `plan`（它比任何请求都严，所以不拒绝），内置驱动没有替主人决定的审阅者，`auto` 回退到 `approval-required`；连 `approval-required` 也不跑的驱动拒绝。记了 `fallback` 的候选只在这一轮固定它或会话偏好它时才被选中（`routing::runs_unchosen`），近期成功、`harnessAdvisor` 的建议与最后一档「eligible_profile」都不挑它，内置驱动作为默认值照跑。每次派发都重新解析，所以 daemon 重启后降低了 `maxRuntimeMode`，Work 规格或交接里写下的更宽请求会被拒绝。交接的后继先由 `ask_within` 把请求收窄到不宽于前任实际跑的模式，`narrow` 再要求后继两档都不比前任宽。每个候选记下它的驱动 id 与 `DriverTraits`。派发时由性质与模式算出 `AttemptScope.restart`（`RestartPolicy { in_process, observable, effects }`，`plan` 为 `ReadOnly`，其余为 `MayWrite`）与 `unmetered`（不计量）：启动恢复按 `restart.in_process` 判效果是否存疑，账本按 `unmetered` 给 Work 预留未计量的用量、交接按它把调用次数记为未知。注册表 `Drivers` 在组合根构造：内置驱动加 `disabledHarnesses` 之外的外部驱动，性质互相矛盾的驱动（在进程内却只读披露的文本或续用原生线程；在进程外却读会话窗口、声称计量或不是 `PlanOnly`，宿主管不住不在它进程里跑的驱动的写；要固定检出却不是 `PlanOnly`）构造时就被拒绝；每个驱动的 id 都保留给它，关掉的也一样，自定义 profile 不能占用；不在注册表里的 profile id 由内置驱动运行（自定义 profile 是内置驱动的配置）。内置驱动由组合根交给它账本与 `LlmRouter`：探测时解析模型并算出自己的 profile 修订，运行时在会话窗口里跑内置执行循环（`BoundTurn`），宿主取消 `DriverTurn.stop` 时中止它；模型开始之前它再同步问一次宿主的停止检查（`DriverInput::Local.stop_requested`），因为 `stop` 要到宿主下一次检查才取消。两个外部审阅驱动共用 `drivers/mod.rs` 里的固定检出、私有原生状态与修订绑定，只在各自的进程协议上不同。审阅驱动的 profile 修订由驱动名、它的 profile 摘要与固定检出（路径、设备号、inode、提交）算出，不必拉起进程：Codex 以 id 为名，摘要是登录代次加 MiuMiu 要求的只读配置，不含 Codex 自己报告的版本与生效配置，所以 Codex 更新不改变在途尝试绑定的修订；Claude 以钉住的 SDK 版本为名，摘要照旧含适配器、SDK 与 Node 的路径和密钥。探测时另与进程握手，确认它能守住只读 profile，并按可执行文件（每个文件的规范路径、inode、mtime 与 ctime，Claude 是 Node 与 SDK 的清单）记住它上次的回答，通过了或者报告了不支持的版本（Claude 的 SDK 版本在起会话之前从清单读出，不必等适配器退出）：只在第一次与可执行文件变了之后才拉起进程；版本以外的失败（超时、起不来、配置检查不过）不记，下一次再握手；登录、密钥、检出与私有原生状态目录每次探测照查。记下的通过只担保可执行文件与当时看到的宿主配置（配置层、挂载与权限 profile），这些可以在可执行文件不变时改变，所以派发时审阅进程没起来尝试（`NotStarted`）、或观察时读不了线程，驱动就忘掉记下的回答，下一次探测重新握手。缓存看不见包装脚本背后换了的可执行文件。派发与观察时由跑尝试、读线程的进程自己完整握手。Codex 驱动从组合根拿到在哪里找 `codex` 可执行文件与登录文件（`CodexInstall::host()`：`CODEX_BIN`、`PATH` 与 `codex login` 写的 `auth.json`），每次使用时重新查找、重新读取，所以装上 Codex 或登录不必重启；测试由此换上假的 app-server 与登录文件。

- **内置驱动的闸门（`permission.rs`、`native.rs`）**：内置尝试的每个效果先过 `builtin_gate(效果契约, 尝试的模式)`，按顺序第一条命中：`plan` 下会询问的工具一律拒绝（`plan` 的尝试也看不到它们：内置执行循环选工具快照时由 `NativeAttempt::visible` 只留只读、`child` 与 `internal` 的工具）；只读、`child` 与 `internal` 的效果放行；`full-access` 放行；Work 授权含 `ExecuteShell` 时（回合主人在 `limits` 里报告的 `standing_shell`），回合自己 worktree 里的 shell 放行，这是主人的长期同意（O1；授权分类里 `ExternalWrite` 加 `command` 只给这个 shell，`runtime::execution::is_project_shell`）；本会话已经 `acceptForSession` 过同一对象（工具名加实际输入的摘要，账本的 `grant/…` 行，按根会话记）时放行，仍用审批时固定的目标；`auto-accept-edits` 及以上放行 `workspaceEdit`（牢笼已保证规范化后的路径在工作区内）；其余询问，在账本上提审批，等主人决定后按固定的目标放行。审批的过期取代以前固定的 300 秒（`permission::approval_expiry`）：聊天 15 分钟（主人在场，等待时尝试一直占着工作区租约）；Work 回合取回合租约报告的剩余活跃时间（`ExecutionHandle::active_left`，等待期间这个钟在走）与 24 小时中较早的一个；都不超过尝试的截止时间；过期等于拒绝。主人的回答 `decide`：`accept` 与 `acceptForSession` 放行（后者在同一次提交里写下会话授权），`decline` 拒绝，`cancel` 拒绝并像 `Cancel` 一样停下尝试；会话清除时 `forget_session` 删掉它的会话授权。聊天轮次的工具在它指定的检出里（没指定就在话题的工作区里）照常是会话的工具快照，由闸门决定问什么。Work 图的工具叶子在回合尝试上过同一个闸门：派发 `work_graph` 的内置尝试与它的轮次（`DispatchAttempt`）随工具调用交给 Work 图的执行器（`WorkNodeExecutor`），每个叶子像轮次自己的工具调用一样过 `before_effect`，审批、动作意图与回执都记在回合尝试上，获准的叶子按审批时固定的目标执行，读只核对来源；叶子的效果不明时回执照记为 `effectUnknown`（`NativeAttempt::record_receipt`），由图挂起、交 Work 核对，回合尝试照常结算；节点超时或图被取消而丢下的叶子同样记为效果不明，回合结束时没有悬空的动作。委派出的子轮次仍不经闸门直接执行回合的工具，所以 `plan` 的回合与闸门会对回合的某个工具询问的回合仍用 `for_controlled_work` 藏起 `work_graph` 与 `delegate`；闸门对回合的每个工具都放行时（`full-access`，或 `auto-accept-edits` 下只有编辑、自己的 shell 与 Work 自己记录的回合），回合照常看到全部工具。
- **一个泵、一个结算、一个投影（`coordinator.rs`、`ledger/recovery.rs`）**：每个驱动走同一条路径：按 `input` 准备输入，`ledger.dispatch`，`driver.run` 的同时由事件泵收下它报告的 `DriverEvent`（`Accepted` 记受理，`Evidence` 先存成 `git-…` 产物再放行给驱动，`Draft` 喂实时预览，`Usage` 记最新用量），每次账本通知或每 100 ms 检查一次：宿主要停，或交给驱动的披露包 epoch 变了，就取消 `DriverTurn.stop`；收不下的报告与出错的检查让尝试失败，不管驱动之后说什么。`settle` 把驱动的结果变成阶段与报告：`Finished` 原样；`Answered` 先核对披露 epoch，再写回答产物、有回合时由回合主人出报告；其余结果带上驱动报告过的用量。读披露文本的驱动不管给出哪种结果，结算为 `Settled` 之前都再核对来源授权（连同 epoch），两道检查不过都判 `Cancelled`；会话窗口里的驱动不做这两道检查。`ledger.finish` 之后由 `project` 按报告的 `OutcomeProjection` 把结果写进轮次：`Live` 是内置驱动的终止事件，`Answer` 是回答加终止通知。实时尝试与启动重放（`replay_one`）用同一个函数，实时的还经 `ContextTurn` 与 `AgentTurn` 推给看着这个轮次的人；实时路径只在尝试结算之后投影回答（没结算的由 run 的错误结束轮次），回合的回答先交给回合主人，run 记录与投影确认仍由会话收尾。重启后的观察（`observe`）有自己的对应关系：结果标为观察所得，来源检查不比 epoch。
- **统一回执账本（`src/harness/ledger/`）**：所有 Harness 均向同一 MMDB 账本写入 Attempt、fence、控制修订、事件游标与冻结产物版本。账本实例只有一个，由组合根在启动恢复之前构造，再交给 `AttemptCoordinator`、启动时的轮次巡检（`ContextCoordinator::recover_interrupted`）、会话清除（`SessionCopies`）与 `WorkDriver`；它们共用一个控制通知。绑定在 Work 回合上的尝试，派发、模型调用意图与工具效果意图都要与回合主人的守卫写在同一次提交里，终止时再连同回合结算（未在进程内计量的尝试同时记入用量）一起提交：守卫是 harness 定义的端口 `RoundGuards`（`round.rs`），Work 用无状态的 `WorkGuards` 实现，组合根在构造账本时交给它（账本的启动恢复早于 Work 的构造）；没有编译 Work 时账本没有守卫，带回合绑定的写入报「Work owner unavailable」。没有实时请求时向回合主人问的事走另一个端口 `Rounds`：交接按 `meter` 计量回合已用的额度（`RoundMeter`：已结算的调用次数与 token、是否还有调用在途、按尝试记下的回合预算是否已经用完或说不清；派发时的读数以 `Spend` 记在 `AttemptScope.owner_meter_at_dispatch`，回合预算记在 `owner_budget`），重启后观察到外部尝试的回答时由 `reopen` 按回合预留的输入重建回合主人，对账决定回合尝试后由 `reconcile` 结算回合（`WorkRuntime` 实现，`restore` 时绑定）；没有回合主人时投影保持待处理，由 Work 启动时补上。`handoff.rs` 在切换驱动时关闭旧 Attempt、继承已验证效果与产物引用，并在同一 `Run` 下签发新 fence；`ledger/recovery.rs` 支持重启后通过 `harness observe` 对齐外部原生回执，未决效果保持租约直至核对完成。
- **回合主人（`RoundOwner`，`round.rs`）**：Work 回合经 `TurnRequest.round` 进入 harness，带着回合主人、准入的 `ExecutionInput` 与回合租约（`Round`）；聊天轮次没有 `round`。coordinator 只向回合主人问五件事：`limits`（预算、授权的根目录、排除外部驱动的原因、是否要改工作区、授权是否含回合自己的 shell，决定路由、尝试的授权与闸门）、`disclose`（交给外部驱动的任务文本，授权它的来源是回合输入的 guard 来源）、`pinned_tools`（内置尝试在固定检出上的只读来源）、`settle_answer`（外部回答在它跑的那个检出上变成回合报告）与 `submit`（把结算好的报告交给回合）。回合报告是主人定义的不透明值 `OwnerReport`：账本把它原样存进 `AttemptReport.owner_report`，再原样交回主人，Work 自己编码、读回它的 `ReportDraft`。Work 用 `WorkReview`（`work/harness.rs`）实现，`claim_execution` 认领回合时建好它，所以每个 Work 回合都有主人。harness 因此不按 `feature-work` 条件编译，也不引用 `crate::work` 的类型；`tools/verify-architecture.sh` 每次运行先检查 `src/harness` 里没有 `feature-work`，也没有通到 `crate::work` 的路径（`crate::work`、`super::…::work`，以及 `use crate::{…}` 分组里任何一行上的 `work`，按整个文件匹配），有就失败。
- **聊天前缀由调用方拼**：聊天轮次给模型的 Ephemeral 前缀由会话（`SessionAgent::chat_prefixes`，`src/runtime/chat_runtime.rs`）在调用 `AttemptCoordinator::execute` 之前拼好，放进 `TurnRequest.prefixes`：先是本会话其它话题的活跃话题板（关联的 Work 带本会话展示过的版本，取自会话持有的 `WorkIntake`），再是 `PromptRuntime` 的 Ephemeral 片段。会话同时用自己的特性快照算出 `recall_memory`；内置路径在所选 profile 定下之后才补上记忆召回，因为个人记忆能否带上取决于这个 profile 钉住的模型。交接到另一个内置尝试时前缀沿用路由之前的那份，不重新渲染；记忆每个内置尝试各召回一次。外部驱动不用这些前缀。Work 回合不带前缀、不召回记忆，由 coordinator 守住：`execute` 在路由与派发之前拒绝带 `round` 又带 `prefixes` 或 `recall_memory` 的请求。coordinator 不持有 `PromptRuntime`、会话特性与 `WorkIntake`。
- **Git Checkout Broker（`src/tools/pinned_checkout.rs`）**：只读出一个固定 Git 修订里的普通文件 blob，不挂载工作副本、Git 元数据、符号链接与子模块；git 在清空的环境里运行，输出与时长有界，超限时整个进程组被杀掉。外部只读审阅驱动（`codex`、`claude-code`）不直接获得宿主文件写权限，而是经它读取授权修订的文件列表与 UTF-8 内容，每页先由宿主持久化再交给驱动；审阅报告与 Git 摘录经 `evidence.rs` 冻结为可追溯产物，供后续轮次通过 `review_evidence` 工具核查。Work 的研究回合在 `plan` 下的固定修订读取与报告证据也用它。聊天的 `plan` 轮次不再固定检出：内置驱动用牢笼里的普通读工具（`read`、`glob`、`grep`）读它指定的目录现在的样子，所以不要求那里是 Git 检出；聊天里从审阅驱动交接给它时，它不钉提交，交接也不要求它钉前任的提交（`AttemptScope::check_binding` 对聊天轮次只在后继钉了提交时才比对）；Work 回合的后继仍必须读前任钉住的那个提交。
- **队列与纠偏（`src/harness/inbox.rs`）**：管理排队 `Followup`、运行中 `Steer` 与注入输入，并在持久回执中记录消费每条输入的确切执行步。

## LLM 运行时与协议适配（`src/llm/`）

- **Provider 注册表与原生 Wire 客户端（`src/llm/providers/`）**：
  - Provider 描述表 `PROVIDERS` 为每个编译期启用的 `ProviderId` 登记一个连接函数（`ConnectModel`）；`LlmRouter` 每次尝试按当前路由与凭据调用它（Codex 订阅模式每次重新读取本地凭据），在得到的 `Arc<dyn ModelClient>` 上完成单次请求与 agent 运行。Wire 实现：
    - `anthropic.rs`：`AnthropicModel`，对接 Anthropic Messages API（原生 HTTP/SSE）；
    - `openai_responses.rs`：`OpenAiResponsesModel`，对接 OpenAI Responses API 与 ChatGPT Codex 订阅 Responses 接口；
    - `sse.rs`：保留空行与前导空白的 SSE 流解析。
  - 所有 Provider 统一收敛为规范的 `ModelMessage`、`ModelRequest`、`ModelStreamEvent` 与可选用量字段（缓存命中、缓存写入、推理 token）。
- **路由器与注册表（`registry.rs`, `router.rs`）**：
  - `LlmRegistry` 持有已校验的 Provider 实例与任务路由（`chat`、`general`、`topic_router`），支持经 `/v1/settings` 与 `/v1/models/chat-route` 在线热重载。
  - `LlmRouter` 封装路由解析、瞬态失败重试、备选回退与熔断，并联动模型清单（`src/llm/catalog/`）。

## 内置执行循环（`src/llm/providers/agent_loop.rs`）

- 内置执行循环是一个具体类型 `BoundTurn`，没有可替换的循环接口：「换一种方式跑 agent 回合」由 Harness 驱动承担。它一步一步推进：模型步只在没有待执行的工具批次时开始，工具步只执行上一个模型响应冻结的那一批；状态是 `BoundTurn::run` 里的局部变量，每一步拿走它推进的状态、交回下一个状态：出错时状态随整个轮次丢掉，取消时随整个 future 丢掉，所以失败或被取消的一步不会再派发，一个错误就结束这一轮；只有终态带着输出。预算预留、路由切换、取消与持久回执都在步骤里经宿主授权。
- 它驱动“请求单步模型推理 -> 执行该响应冻结的工具批次 -> 持久化结果”的循环：
  - 同一窗口每累计 32 个模型步自动请求一次检查点，由宿主压缩/持久化进度并在同一 `Run` 内继续；
  - 支持可选 `AgentRunBudget`（`max_model_iterations`、`max_total_tokens`、`max_duration`），触达时保留已完成工具结果并返回类型化终止原因；
  - 独立运行协作式取消检查与重复相同工具调用检测。

## 沙箱与安全执行边界（`src/tools/`, `src/rooted_file.rs`）

- **文件系统沙箱（`src/tools/sandbox.rs`, `src/rooted_file.rs`）**：所有文件工具（`read`、`write`、`edit`、`glob`、`grep`）按当前焦点 `Topic`（或 `Work` 副本）冻结的根目录执行路径禁锢与资源限制，防止路径穿越与符号链接越界。
- **网络工具防护（`src/tools/implementations/search_tools.rs`）**：`web_fetch` 强制校验重定向目标并拦截私有/环回网络地址。
- **进程与命令执行（`src/tools/process.rs`, `shell_tools.rs`）**：统一管理子进程超时、信号终止与输出截断。
- **工具派发闭环（`src/tools/dispatch.rs`）**：先校验冻结快照的 `FeatureScopeId` 与 `feature_digest`，再按 `ToolEffectContract` 持久化调用意图与执行结果，确保崩溃后可根据副作用等级安全重试或挂起待核对。
