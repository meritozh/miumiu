# 运行时与存储架构

MiuMiu 将所有本地状态组织在单一数据根目录（默认 `~/.miumiu/`）下，通过内嵌 MMDB 将**执行状态**与**可重置内容/记忆**物理分离，并由各领域运行时在单一所有权下推进状态机。

## 数据根目录与双存储布局

```text
~/.miumiu/
|-- config.json                       # 全局配置、LLM 路由、Agent profiles 与 daemon 参数
|-- catalog/catalog.json              # 本地模型清单覆盖/刷新缓存
|-- state-v2/
|   |-- runtime-context-v1/           # 执行态存储 (格式 ID: `miumiu-runtime-v5`, MMDB StateStore)
|   |-- content-v2/                   # 内容与记忆存储 (格式 ID: `mmdb-content-v5`, MMDB Database)
|   `-- memory-operator.capability    # daemon 本地能力令牌（0600），所有非 `/health` 路由的认证
|-- run/                              # daemon PID / 端口与运行态文件
`-- skills/                           # 用户本地 Skills
```

## 内嵌 MMDB（`crates/mmdb`）

MMDB 底层基于 `fjall` LSM 引擎，对外暴露三个核心模块：

- **`StateStore`（`crates/mmdb/src/state.rs`）**：承载 `runtime-context-v1`，提供命名空间隔离的 JSON KV 存储、乐观 CAS 修订检查与跨命名空间原子批量提交（用于 Run、Topic、Work、Harness Ledger、Graph Journal 等执行态记录）。
  - 执行态命名空间（`miumiu-runtime-v5`）：会话登记 `runtime.chat_sessions`、`runtime.work_sessions`、`runtime.internal_sessions_v1` 与项目 `runtime.projects`；run 与步骤 `runtime.runs`、`runtime.run_steps`、`runtime.agent_progress`、`runtime.work_starts`；聊天请求与输入队列 `runtime.chat_requests_v1`、`runtime.harness_inbox_v1`；话题 `runtime.session_topics_v1`；Harness `runtime.harness_attempts_v1`、`runtime.harness_profiles_v1`、`runtime.session_harness_v1`（会话的 `SessionHarness`）；图 `runtime.graph_v1`；Work `runtime.work_v1`、`runtime.work_content_v1`、`runtime.work_front_intake_v1`、`runtime.work_dialogue_v2`；上下文辅助 `context.era`、`context.compact`、`context.dialogue_revision`、`miumiu.working-context.v1`；直接调用工具的请求摘要 `daemon.tool_operations`；记忆提炼的计划与水位 `memory.distill_v1`（`plan/{session}`、`watermark/{session}`）。
  - 会话轮次与工具调用只在 MMDB 历史里，执行态存储不再保存副本：`miumiu-runtime-v3` 删除了 `runtime.conversation_turns`、`runtime.tool_calls`、`runtime.tool_calls_by_turn` 与 `runtime.session_view_revision`，`miumiu-runtime-v2` 的存储需要 `miumiu reset`。`miumiu-runtime-v4`（M3）改了持久化的 `HarnessSelection`（输入队列与 Work 规格里都有）：`disclose_preferences` 改名为 `disclose_standing_orders`，`preference_sources` 删除，v3 的存储需要 `miumiu reset`。M3 删除旧记忆栈后，早先存储里的 `assistant_memory.*` 命名空间不再有读者，`miumiu reset` 之后随旧状态目录一起移走；执行态格式没有因此升级。`miumiu-runtime-v5`（Harness 线第 7a 步）是 H 线唯一的一次格式升级，v4 的存储需要 `miumiu reset`；v5 在 H 线结束前仍会改形状、不再升号，中间提交写出的数据不保证被后续提交读懂（[H 线设计](../plans/2026-12-h-line.md) §7.5）。至今改了：尝试授权里的回合预算与派发时的回合读数改为与 Work 无关的 `owner_budget`、`owner_meter_at_dispatch`（`Spend`），尝试报告里的 Work 提案改为回合主人的不透明值 `owner_report`；`HarnessSelection`（输入队列与 Work 规格里）、`HarnessProfile`、尝试授权与工作区租约的 `read_only`、`approve_writes` 改为运行模式与交互模式（`runtime_mode`、`interaction_mode`，授权里是 `mode: EffectiveMode`，租约里是 `shares_workspace`），授权另记 `restart: RestartPolicy` 与 `unmetered`，候选的 `capabilities` 改为 `driver`、`traits` 与 `mode`，会话偏好 `runtime.harness_preferences_v1` 改为 `runtime.session_harness_v1` 里的 `SessionHarness { preference, runtime_mode, interaction_mode }`。工具的效果契约加上 `approval: ApprovalClass`，图计划钉住的工具契约摘要因此也变了；尝试的审批加上 `kind`、`subject` 与 `decision`，控制命令（记录在命令回执与事件里）的 `approve`、`deny` 合成 `decide`；账本加上会话授权行 `grant/{会话摘要}/{对象摘要}`（第 8 步）。`RunKind` 删去没有生产者的 `workflow` 与 `memory`。Work 的 `Mandate` 里的授权快照 `FeatureSnapshot` 的 `grants` 改以 `FeatureId` 为键、值只剩 `{configDigest}`，特性摘要的域名升为 `miumiu.feature-profile.v2` 与 `miumiu.feature-snapshot.v2`，run 与 Work 记下的特性摘要因此都变了；特性 `orchestration/workflow` 改名为 `orchestration/work-graph`，持久化的 Work 规格里按旧名记下的授权不迁移。图计划（`PlanRevision.graph`）与节点执行里的节点种类 `opaqueLegacy { adapter, config }` 改为 `agent { prompt, selection }`，旧种类的图读不回来。图运行的上下文（`GraphRun.context`）删去没有写者的 `constraints`、`constraintRevision` 与 `constraintSources`，图计划删去 `constraintRevision`，交给规划器的上下文也不再带约束；这几个结构不拒绝未知字段，旧记录里的这些键读取时被忽略。
- **`Database`（`crates/mmdb/src/database.rs`, `context/`）**：承载 `content-v2`，数据库自身的 era 与摘要键存在 `context_meta_v1`，在同一数据库快照下提供：
  - **Context 账本**：按 `(session, sequence)` 单调递增保存用户原文、助手输出、工具调用/结果与 `TopicCheckpoint`。工具结果以调用为可用性依赖，调用被清除后结果随之不可用；例外是正文为空、结果为 `EffectUnknown` 的结果：它只说明调用的效果未知，不复制调用的任何内容，只按调用标识配对，因此也能给已不可用或依赖链已到深度上限的调用记下结果；
  - **会话轮次**：每条历史记录带轮次标记 `TurnMark`：`Open { kind }` 开启写入 run 的轮次，`Continue` 写入该 run 或其直接父 run 的未结束轮次，`Close { outcome }` 由开启轮次的 run 关闭，`Once { kind, outcome }` 是自成一轮的单条记录（可以没有 run，不留轮次摘要）。一个 run 在一个会话里最多开一轮，同一会话可有多个未结束轮次。`context_meta_v1` 维护未结束轮次 `(会话, run)`、已关闭轮次摘要（类型、结果、开闭序号）与每轮工具调用索引；违反规则的写入返回 `ContextError::Turn`，已提交事件的精确重试在轮次关闭后仍返回原回执；
  - **会话状态**：会话头带状态 `Active`、`Expired { at }`、`Purged { at }`。`expire_session` / `purge_session` 要求会话没有未结束的轮次，写一个小墓碑批次：会话头换状态并多占一个没有记录的位置（`history_position` 加一，按位置失效的会话视图缓存因此失效），清除还推进可用性 epoch 与 checkpoint 的 redaction epoch。之后会话拒绝写入（`ContextError::SessionInactive`）；Expired 会话的正文读出 `ContextError::Expired`，记录头与来源边保留，依赖它的记录照常可用；Purged 会话的记录及依赖它们的记录在所有视图里不可用；`search_history` 跳过两者。正文由 `sweep_session` 分批删除（先历史，再按「会话 → checkpoint」索引删 checkpoint），游标随批次提交，重启后继续，`pending_sweeps` 列出还有游标的会话；清除的清扫另外抹掉记录头与轮次摘要里的轮次错误文本，所以清除总是从头再扫一遍；`history_sessions` 不列出已清除的会话，`history` 对已清除的会话返回 `SessionInactive`；
  - **记忆记录**（`RecordKind::Memory`，M3）：正文 `MemoryBody { class: Personal | Knowledge, text ≤ 1 KiB, origin: Distilled | Owner }`，来源只能是历史记录（每个修订至多 8 个，可以没有；提炼出的个人记忆只来自用户消息），任何记录都不以记忆为来源。可用性是浅的：只看记忆自身的记录头和来源记录及其会话是否被清除。修订、遗忘（`RecordState::Retired`）与清除都不推进可用性 epoch。`context_meta_v1` 维护「来源会话 → 记忆」（每个修订的每个来源都登记，清除其中任一会话就清除这条记忆）与按类别、最新修订在前的列表；知识记忆的最新修订登记在词项索引里。召回只有 `ContextCoordinator::memory_prefix` 一个入口（`src/runtime/context/memory_prefix.rs`），只读不写；
  - **词项索引（`lexical.rs` / `search_index.rs`）**：知识记忆最新修订的词项（英文按词、中文按单字与双字切分），按 owner 与作用域分流，查询预算只花在可见的记录上；
  - 记录类型只有历史（History）、checkpoint 与记忆（Memory）三种。`mmdb-content-v5`（M3 第 5 步）删除了旧的记忆栈（断言、实体、关系、提案、导入产物及其 `memory_metadata_v1`、`artifact_snapshot_blobs_v1` 分区）与通用本体记录 Type/Object/Relation/Action（及 `context_adjacency_v1`），v4 的存储需要 `miumiu reset`。
- **`store_format`（`crates/mmdb/src/store_format.rs`）**：管理存储格式标识校验与进程级独占租约（租约文件在存储根目录旁边，防止多进程并发打开同一目录）。格式不符时唯一的出路是 `miumiu reset`（`src/runtime/state_reset.rs`）：持有两个存储的租约，把整个状态目录移到一旁。

## 核心领域运行时

### 1. 会话与对话调度（`src/runtime/`）

- **`Runtime`（`src/runtime/chat_runtime.rs`）**：daemon 持有的运行时入口，聚合已装配服务并对缺失的可选能力显式返回 `feature_unavailable`；它目前同时承担会话轮次编排、会话构建与配置重载（收窄见 `docs/plans/2026-12-roadmap.md`）。
- **Agent 调用（`SessionRuntime::run_agent_call`，`src/runtime/agent_call.rs`）**：轮次到达 harness 的唯一入口，也是 `AttemptCoordinator::execute` 唯一的调用方。聊天轮次（会话认领排队的输入、开始 run 之后）与 Work 回合（`SessionRuntime::run_work`，run 由认领回合时开始）都以 `CallSession::Owned` 调它：调用方交来它所在的会话、已开始的 run、看着这一轮的 `AgentTurn` 与这一轮最初的视图，Work 回合另带回合输入与回合主人（`RoundSpec`）。它恢复模型窗口、开轮次（聊天 `begin_turn`，Work `begin_execution`）、拼聊天前缀、经 harness 跑这一轮的尝试，再结束 run、关闭轮次、确认投影。会话持有它的 `SessionRuntime` 的弱引用（运行时的池持有会话），会话的轮次经它调用；会话之间共用的存储、上下文、话题、话题路由、run 引擎、指标与 `WorkIntake` 只由 `SessionRuntime` 持有，会话经这个弱引用读，自己不持有，会话也只由 `SessionRuntime::session_agent` 建；子调用（`CallSession::Child`，目前只有 `delegate` 发起）在自己的子会话里跑：子会话与子 run 的 id 由父 run 与调用的键（工具调用的 id）算出（contracts 的 `ChildCall::of`），所以父级在调用开始之前就知道它们，同一个键再调用时找到同一个子调用，已有结局就直接返回、不再跑。`RuntimeStore::child_session` 在一个 CAS 批次里写子会话的主人行（`InternalSessionPurpose::Child`，记下父会话、父 run 与键）并登记在父会话之下（`runtime.child_sessions_v1`），`RunEngine::begin_child` 以 CAS 只开一次子 run（同一个键的另一次调用抢先开了它时返回 `None`，这次调用读那次调用的结局，还在跑就报错、算效果不明，不算没开始），`ContextCoordinator::begin_child_turn` 只在子会话里为那次调用的子 run 开轮次（`TurnKind::Agent`），任务以父级对这次调用的记录为来源，子调用的每个效果之前都核对它。子调用由临时建的 `SessionAgent` 在自己的 tokio 任务上跑（不进会话池），随父尝试停下：`CallParent.stop` 是父尝试的停止令牌（`NativeAttempt.stop`，即泵交给内置驱动的 `DriverTurn.stop`），`run_agent_call` 取它的子令牌，调用方不再等子调用时也取消它；令牌取消时子轮次的 `AgentTurn` 中止，宿主的 `should_stop` 随即对子尝试下 `Cancel`、取消子驱动，特性是父尝试的减去 `orchestration/delegate`，说明替换系统提示，工作区与父尝试相同，模式不宽于父尝试（路由的界限加上父级模式），子尝试记下父尝试（`CallParent.attempt` 经 `TurnParent` 写进 `AttemptScope.parent`），在父尝试的工作区租约旁边跑，也记下子会话的根会话（`RuntimeStore::root_session`，经 `TurnParent` 写进 `AttemptScope.root_session`），本会话同意按它记，不读会话设置、不拼聊天前缀、不召回记忆。结局（`AgentCallOutcome`）按子尝试的阶段读出：完成带回答产物，失败、取消、中断带原因，存疑为 `effect_unknown`（run 与轮次留给对账），另带子 run 的花费（`spend`，账本的 `run_spend`）。子级的 `Agent` 由 `AgentFactory::build_child` 建，运行预算是配置的 `agents.runBudget` 收窄到 `CallParent.budget`（父轮次剩下的额度，调用次数少一次，留给父轮次收尾）。子会话不是聊天会话：不进会话列表、打不开、不计入 `maxSessions`；`RuntimeStore::root_session` 沿主人行上溯到根会话（H 线设计 §4.2 第 15 步的出入）。
- **默认会话（`SessionRuntime::default_session`）**：daemon 的默认聊天会话（`/v1/bootstrap` 的 `defaultSessionId`）与其它会话一样放在 `SessionPool` 里，计入 `maxSessions`，闲置时也可能被换出、下次打开时恢复。它的 id 只由 `SessionRuntime` 持有，存在 StateStore 的 `runtime.default_session_v1/current`；每次取默认会话时（启动时与 `/v1/bootstrap`）在一把锁下核对 MMDB 里这个会话仍是 Active，否则新建 `chat-<ulid>` 会话、写入它的会话记录后再记下新 id。清除与过期都不碰这个 id，所以清除中途崩溃也不会让结束的会话重新成为默认会话。
- **`SessionPool`（`src/runtime/session_pool.rs`）**：管理会话容量与空闲清理；`conversation.rs` 负责对话投影。`Steer`/`Followup` 输入队列在 `src/harness/inbox.rs`，重启后的队列恢复由 `Runtime::recover_chat_inputs` 在 daemon 启动时执行：补写已投影的步输入，退回没有建立 run 的认领，再撤回所有尚未开始的输入并给相应会话写一条提示，不自动执行。
- **`RunEngine`（`src/runtime/run/`）**：管理 `Run` 持久身份、输入、预算预留与结算以及中止/终止原因。一个 run 的工具调用与结果不在这里，读 MMDB 中该 run 轮次的调用索引（`context::turn_receipts`）；Work 结算回合时按回合所在会话读它。

### 2. 话题注册与前置路由（`src/runtime/topic/`）

- **`TopicRegistry`（`registry.rs`）**：持有每会话的 `TopicRecord`（状态 `active` / `waiting_user` / `suspended` / `resolved`、可选 `workspace_root`、`compacted_through_seq`、`pending_attention` 与关联 `Work` 摘要），在状态变更时发布 `topic_updated` SSE 事件。
- **`TopicRouter`（`router.rs`）**：在入站边界执行“显式锚点（`topicId` / `replyToItemId`）短路 -> 极轻量无工具 JSON 路由模型（`topic_router` 回退至 `general`）-> 超时/失败回退至最近活跃焦点 Topic”的三段式判定，并负责识别 `ambiguous` 歧义与跨话题引用。

### 3. 上下文协调与工作上下文（`src/runtime/context/`）

- **`ContextCoordinator`（`mod.rs`, `window.rs`, `turn.rs`, `read.rs`, `recovery.rs`）**：
  - 负责用户原文与工具调用/结果先落盘再曝光给模型；
  - 按当前焦点 `Topic` 组装非对称窗口（静态 `System` + 焦点与跨引用 `Topic` 切片 + 近期跨话题纯文本短尾 + `Ephemeral` 活跃话题状态板与记忆召回）；状态板与记忆前缀由它渲染，聊天轮次的前缀由会话拼好交给 harness（见[执行引擎与模型层](execution-and-llm.md)）；
  - 按 `CheckpointScope::Topic` 对单个超限 `Topic` 生成并推进 `TopicCheckpoint`；
  - 是开、关轮次的唯一位置：`begin_turn`、`begin_execution`、`begin_work_child` 开轮次，`close_turn` 以 `{run}:close` 和开轮次时的来源写入最终状态（先关者为准；从未开轮次的 run 写一条 `Once`）。在实时调用之外结束的 run（对账、观察、Work 结算、投影重试）经 `close_ended_turn` 按 run 记录关闭轮次，并经上下文的 `presentations` 推一条 `TurnCompleted`，会话的 `/v1/events` 流转发给看着它的人；轮次已关闭时它不写也不推。实时收尾、账本对账、Work 结算、子 agent 回合与启动恢复都调用它。关闭前，轮次里还没有结果的工具调用各写一条 `EffectUnknown` 结果（调用已不可用或依赖链已到深度上限时写空正文的结果），所以关闭的轮次里每个调用都有结果；
  - 启动恢复（`recovery.rs::recover_interrupted`）只遍历未结束的轮次，不读已关闭的轮次。重启后内存里没有任何执行：每个未结束的轮次都从开轮次的记录读到会话末尾，给没有终止的 assistant 消息补 Interrupted，不管轮次之后由谁关闭；只有还欠着的投影自己写的回答消息留给投影（`RunAttempt::Unprojected` 带上它的 id）：重试写完它，放弃时补成 Interrupted。「在世主人」只剩 harness 尝试：结果尚未决定的（等待核对或交接）由决定它的人投影结果并关闭轮次；已决定、启动重放却没能投影的（`RunAttempt::Unprojected`，不绑定 Work 回合）由投影重试投影并关闭轮次（见 [执行与模型](execution-and-llm.md) 的投影重试）。恢复不关这两种轮次。其余未结束的轮次都被重启打断，现在关闭：状态取尝试已决定的结果（绑定 Work 回合、投影还等回合主人确认的也一样），否则取 run 记录的终止状态，都没有时为 Interrupted（图的 agent 节点、Work 委派子任务、直接工具调用没有 run 记录）。之后账本重放若发现轮次已关闭，只投影 run 记录，不再写历史；
  - 清空会话与撤销先把 `context.dialogue_revision` 推进到下一条记录的序号再写记录，崩溃在两者之间只会多作废一次冻结的 Work 受理，启动时不再扫描历史修补；
  - 读取会话（`session_index.rs`）只投影 MMDB 原文：轮次的状态、错误、完成时间与耗时取自它的关闭记录（自成一轮的回执取自那条记录），没有关闭记录的轮次一律显示为运行中；缓存按 MMDB 历史位置与可用性代次失效。`ConversationTurnRecord` 不带用量，用量只在关闭记录与实时 `TurnCompleted` 事件里。会话列表按 `runtime.chat_sessions` 的活跃时间排序，标题、预览、可见轮次数与最近一轮状态取自该会话的历史。
- **清除与过期会话（`src/runtime/session_purge.rs`）**：`SessionEndGuard` 是两者共用的阻碍规则：未结束轮次（`ContextCoordinator::open_runs`）、`WorkRuntime::unfinished_authorized_by`（Work 的创建原文或当前规格的授权来源在这个会话里）与未结束的图运行；默认会话也可以清除和过期（见上文的默认会话）。`SessionExpirer::expire`（由 `MemoryUpkeep` 调用）在会话的历史锁下检查阻碍，用 `RuntimeStore::freeze_chat_session` 把列表要显示的标题、预览、轮次数与状态固定到会话记录（不动 `updated_at_ts`），再调 `ContextCoordinator::expire_session`：在同一次 MMDB 调用里核对位置仍是提炼覆盖到的位置，然后 `expire_session`；成功后丢掉内存里的会话、唤醒 `SessionSweeper`，并通过 `ControlEvents` 推送会话列表。会话列表与 `get_chat_session_summary` 对 Expired 的会话不读历史，用固定下来的内容并带 `expired_at_ts`；快照接口不加载它，直接返回空内容与 `expiredAtTs`。`Runtime::purge_preview` 汇总 MMDB 的事实（位置、`memories_from_session`）与 `SessionEndGuard` 的阻碍，算出确认摘要；`Runtime::purge_session` 在会话历史锁下重算预览、核对摘要，再调 MMDB 的 `purge_session`，然后由 `SessionCopies::forget` 让各模块删自己的行：`harness::inbox::forget_session`（输入与步投影，否则重启会重放进已清除的会话）、`AttemptLedger::forget_session`（回答 blob，别的会话仍引用的保留；待投影的结果；`last_success`）、`TopicRegistry::clear_session`、`work::intake::forget_session`（冻结的提案、对话绑定、待显示的通知、Work 的回传通道）、`memory::upkeep::forget_session`（提炼计划与水位）、`GraphStore::forget_session`（已结束的图运行）、`RunEngine::forget_session`（运行、步骤与进度）与 `RuntimeStore::forget_chat_session`（会话记录）。`runtime.work_sessions` 的归属行保留，这个 id 不会被别人占用；没有正文的 `runtime.chat_requests_v1`、`miumiu.working-context.v1`、`context.compact`、`context.dialogue_revision`、`runtime.session_harness_v1`、`daemon.tool_operations` 不删。`SessionSweeper` 在后台按 MMDB 的 `pending_sweeps` 清扫，清除的会话先补删副本；组合根在账本恢复与重放之前先补删上次没删完的副本，启动的输入队列恢复也跳过已清除的会话。会话列表与 `get_chat_session_summary` 不返回已清除的会话；分叉的会话记录带 `forked_from`。
- **`WorkingContext`（`working.rs`）**：为每次 `Run` 保留最多 8 个修订，记录输入、授权目标、来源 pin、检查点与 token 差值遥测；`shadowPlannerEnabled`（默认关闭）只做 token 遥测对比。`planner.rs` 是五层非对称话题窗口规划器。

### 4. 记忆（`src/memory/`）

- **提炼与维护（`distill.rs`, `upkeep.rs`，`knowledge/memory`）**：
  - `MemoryDistiller` 是提炼器的接口：给它一个窗口（编号的记录与带编号的记忆），它提出变更。`LlmDistiller` 调一次模型（`distill_task`：有 `memory` 路由用它，否则 `general`，路由不可信时返回 `DistillError::Untrusted`）；测试用脚本化的替身。`validate` 是纯函数，按窗口把提议解析成 `DistilledChange`（来源 pin、目标记忆与期望修订号），不合规的丢弃。
  - `MemoryUpkeep` 是唯一的后台任务，由组合根在 `knowledge/memory` 编译进来且默认 profile 授权时启动（提炼关掉时也启动，负责过期）、停机时最先停下：启动后先写完遗留的计划，之后每 60 秒一个 tick（`run_once(now)`），按会话单飞。每个会话的状态机：会话不是 Active 就跳过；有遗留计划先写完；提炼开着、不在等待重试、水位之后有已稳定的记录，并且闲置满 `idleMinutes`、关闭轮次满 `turns` 或已到过期天数，就跑至多 4 轮赶上；闲置满 `decayAfterDays` 时交给 `SessionExpirer`，提炼开着时要求水位不低于会话位置（并把这个位置交给它复核）。一轮：`ContextCoordinator::distill_activity`（只读记录头：位置、稳定到哪、关闭的聊天轮次、最后一条的时间）与 `distill_window`（读正文、按格式取文本，格式只在 `src/runtime/context/distill.rs`）→ 提炼器 → 校验 → 计划写入 `memory.distill_v1` → `write_distilled` 逐条写（操作 id = 计划摘要与序号）→ 一次 CAS 批量提交删计划、推进水位。没有变更时只推进水位。每次写计划或水位之后都复查会话是否已被清除，是就删掉这两行，所以与清除竞争也不会留下行。

### 5. 工作流图（`src/runtime/graph/`）

- **`GraphEngine`**：由 `planner`（初始规划与重规划）、`validator`（来源与图结构校验）、`frontier`（可执行前沿调度）、`journal`（节点与效果日志）、`runtime_executor`（节点执行与工具快照绑定）与 `redaction`（公开载荷与规划提示的脱敏）组成。`planner` 只由持续工作的 goal 模式使用。
- **节点种类**：`tool`、`restrictedAgent`（单次推理，不带工具、不写）、`guard`、`approval` 与 `agent`。`agent` 节点是一次 agent 调用，只有任务（`prompt`）与调用选择（`selection`：harness、运行模式、交互模式、工作区，contracts 的 `CallSelection`）；它跑在什么说明下由执行它的执行器决定：非 Work 的图由 `RuntimeGraphExecutor` 以组合根交给它的 delegate 说明（主人的系统提示加子 Agent 附言）另开一轮，Work 的图由 `WorkNodeExecutor` 以 Work 的委派说明在 Work 会话里按子租约跑。生产者只剩 Work 的 `delegate`：聊天的 `delegate` 改为子调用、不再建图，非 Work 的图眼下没有生产者；规划器不能产出它。校验要求任务非空、声明 `NonIdempotentWrite`，并暂时拒绝非默认的选择：两个执行器还走旧的子轮次路径，照不了它（[H 线设计](../plans/2026-12-h-line.md) §7.1）。

### 6. 持续工作引擎（`src/work/`）

- 由 `store`（状态与格式栅栏）、`intake`（`work_intake` / `work_query` 提案校验与 `(session_id, topic_id)` 对话绑定 `runtime.work_dialogue_v2`）、`transition`（状态机转移与版本校验）、`driver`（并发槽调度 `maxActiveWork` 1..=4）、`execution` / `graphs` / `harness`（工作轮次与子图执行）、`rounds`（按回合尝试的结果结算回合：槽结束时、启动时与对账决定尝试时都走 `WorkRuntime::settle_round`）、`environment`（独立 Git 工作副本管理）、`tools` / `coding_tools` / `front_tools` 与 `usage` 组成。
