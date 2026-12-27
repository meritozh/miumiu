# 运行时与存储架构

MiuMiu 将所有本地状态组织在单一数据根目录（默认 `~/.miumiu/`）下，通过内嵌 MMDB 将**执行状态**与**可重置内容/记忆**物理分离，并由各领域运行时在单一所有权下推进状态机。

## 数据根目录与双存储布局

```text
~/.miumiu/
|-- config.json                       # 全局配置、LLM 路由、Agent profiles 与 daemon 参数
|-- catalog/catalog.json              # 本地模型清单覆盖/刷新缓存
|-- state-v2/
|   |-- runtime-context-v1/           # 执行态存储 (格式 ID: `miumiu-runtime-v7`, MMDB StateStore)
|   |-- content-v2/                   # 内容与记忆存储 (格式 ID: `mmdb-content-v7`, MMDB Database)
|   `-- memory-operator.capability    # daemon 本地能力令牌（0600），所有非 `/health` 路由的认证
|-- run/                              # daemon PID / 端口与运行态文件
`-- skills/                           # 用户本地 Skills
```

## 内嵌 MMDB（`crates/mmdb`）

MMDB 底层基于 `fjall` 3 的 LSM 引擎，对外暴露三个核心模块：

- **`StateStore`（`crates/mmdb/src/state.rs`）**：承载 `runtime-context-v1`，提供命名空间隔离的 JSON KV 存储、乐观 CAS 修订检查与跨命名空间原子批量提交（用于 会话、Run、Harness Ledger 等执行态记录）。
  - 执行态命名空间（`miumiu-runtime-v7`）：会话登记 `runtime.chat_sessions`、`runtime.child_sessions_v1` 与项目 `runtime.projects`；run 与步骤 `runtime.runs`、`runtime.run_steps`、`runtime.agent_progress`；聊天请求与输入队列 `runtime.chat_requests_v1`、`runtime.harness_inbox_v1`；Harness `runtime.harness_attempts_v1`、`runtime.harness_profiles_v1`、`runtime.session_harness_v1`（会话的 `SessionHarness`）；上下文辅助 `context.era`、`context.compact`、`context.dialogue_revision`、`miumiu.working-context.v1`；直接调用工具的请求摘要 `daemon.tool_operations`；记忆提炼的计划与水位 `memory.distill_v1`（`plan/{session}`、`watermark/{session}`）。
  - 会话轮次与工具调用的原文由 MMDB 历史持有。两份存储的格式标识均已升至 v7。旧数据根需在停止 daemon 后运行一次 `miumiu reset`。该命令把 `state-v2/` 移到 `retired/`，不迁移旧记录，保留配置文件。
- **`Database`（`crates/mmdb/src/database.rs`, `context/`）**：承载 `content-v2`，数据库自身的 era 与摘要键存在 `context_meta_v1`，在同一数据库快照下提供：
  - **Context 账本**：按 `(session, sequence)` 单调递增保存用户原文、助手输出、工具调用和结果。工具结果以调用为可用性依赖，调用被清除后结果随之不可用；例外是正文为空、结果为 `EffectUnknown` 的结果：它只说明调用的效果未知，不复制调用的任何内容，只按调用标识配对，因此也能给已不可用或依赖链已到深度上限的调用记下结果；
  - **会话轮次**：每条历史记录带轮次标记 `TurnMark`：`Open { kind }` 开启写入 run 的轮次，`Continue` 写入该 run 或其直接父 run 的未结束轮次，`Close { outcome }` 由开启轮次的 run 关闭，`Once { kind, outcome }` 是自成一轮的单条记录（可以没有 run，不留轮次摘要）。一个 run 在一个会话里最多开一轮，一个会话一次只有一个未结束的轮次：别的 run 的轮次还开着时 `Open` 返回 `TurnViolation::SessionBusy { open_run }`（同一 run 已开或已关的照旧先报 `AlreadyOpen`、`AlreadyClosed`），`Once` 不受它约束（只要求写入的 run 自己没有未结束的轮次），格式不变。`context_meta_v1` 维护未结束轮次 `(会话, run)`、已关闭轮次摘要（类型、结果、开闭序号）与每轮工具调用索引；违反规则的写入返回 `ContextError::Turn`，已提交事件的精确重试在轮次关闭后仍返回原回执；
  - **会话状态**：会话头带状态 `Active`、`Expired { at }`、`Purged { at }`。`expire_session` / `purge_session` 要求会话没有未结束的轮次，写一个小墓碑批次：会话头换状态并多占一个没有记录的位置（`history_position` 加一，按位置失效的会话视图缓存因此失效），清除还推进可用性 epoch 与 checkpoint 的 redaction epoch。之后会话拒绝写入（`ContextError::SessionInactive`）；Expired 会话的正文读出 `ContextError::Expired`，记录头与来源边保留，依赖它的记录照常可用；Purged 会话的记录及依赖它们的记录在所有视图里不可用；`search_history` 跳过两者。正文由 `sweep_session` 分批删除（先历史，再按「会话 → checkpoint」索引删 checkpoint），游标随批次提交，重启后继续，`pending_sweeps` 列出还有游标的会话；清除的清扫另外抹掉记录头与轮次摘要里的轮次错误文本，所以清除总是从头再扫一遍；`history_sessions` 不列出已清除的会话，`history` 对已清除的会话返回 `SessionInactive`；
  - **记忆记录**（`RecordKind::Memory`，M3）：正文 `MemoryBody { class: Personal | Knowledge, text ≤ 1 KiB, origin: Distilled | Owner }`，来源只能是历史记录（每个修订至多 8 个，可以没有；提炼出的个人记忆只来自用户消息），任何记录都不以记忆为来源。可用性是浅的：只看记忆自身的记录头和来源记录及其会话是否被清除。修订、遗忘（`RecordState::Retired`）与清除都不推进可用性 epoch。`context_meta_v1` 维护「来源会话 → 记忆」（每个修订的每个来源都登记，清除其中任一会话就清除这条记忆）与按类别、最新修订在前的列表；知识记忆的最新修订登记在词项索引里。召回只有 `ContextCoordinator::memory_prefix` 一个入口（`src/runtime/context/memory_prefix.rs`），只读不写；
  - **词项索引（`lexical.rs` / `search_index.rs`）**：知识记忆最新修订的词项（英文按词、中文按单字与双字切分），按 owner 与作用域分流，查询预算只花在可见的记录上；
  - 记录类型只有历史（History）、checkpoint 与记忆（Memory）三种。`mmdb-content-v5`（M3 第 5 步）删除了旧的记忆栈（断言、实体、关系、提案、导入产物及其 `memory_metadata_v1`、`artifact_snapshot_blobs_v1` 分区）与通用本体记录 Type/Object/Relation/Action（及 `context_adjacency_v1`），v4 的存储需要 `miumiu reset`。`mmdb-content-v6`（2026-12-26）没有改记录，只随 fjall 3 换了磁盘布局。
- **`store_format`（`crates/mmdb/src/store_format.rs`）**：管理存储格式标识校验与进程级独占租约（租约文件在存储根目录旁边，防止多进程并发打开同一目录）。格式不符时唯一的出路是 `miumiu reset`（`src/runtime/state_reset.rs`）：持有两个存储的租约，把整个状态目录移到一旁。

## 核心领域运行时

### 1. 会话与对话调度（`src/runtime/`）

- **`Runtime`（`src/runtime/chat_runtime.rs`）**：daemon 持有的运行时入口，聚合已装配服务并对缺失的可选能力显式返回 `feature_unavailable`；它目前同时承担会话轮次编排、会话构建与配置重载（收窄见 `docs/plans/2026-12-roadmap.md`）。
- **Agent 调用**。聊天和 `delegate` 子调用都经过 `SessionRuntime::run_agent_call`（`src/runtime/agent_call.rs`）进入 `AttemptCoordinator::execute`。聊天使用会话的历史窗口，子调用在自己的子会话里执行。父调用持有子调用的引用、预算和效果回执。
- **默认会话（`SessionRuntime::default_session`）**：daemon 的默认聊天会话（`/v1/bootstrap` 的 `defaultSessionId`）与其它会话一样放在 `SessionPool` 里，计入 `maxSessions`，闲置时也可能被换出、下次打开时恢复。它的 id 只由 `SessionRuntime` 持有，存在 StateStore 的 `runtime.default_session_v1/current`；每次取默认会话时（启动时与 `/v1/bootstrap`）在一把锁下核对 MMDB 里这个会话仍是 Active，否则新建 `chat-<ulid>` 会话、写入它的会话记录后再记下新 id。清除与过期都不碰这个 id，所以清除中途崩溃也不会让结束的会话重新成为默认会话。
- **`SessionPool`（`src/runtime/session_pool.rs`）**：管理会话容量与空闲清理；`conversation.rs` 负责对话投影。`Steer`/`Followup` 输入队列在 `src/harness/inbox.rs`，重启后的队列恢复由 `Runtime::recover_chat_inputs` 在 daemon 启动时执行：补写已投影的步输入，退回没有建立 run 的认领，再撤回所有尚未开始的输入并给相应会话写一条提示，不自动执行。
- **`RunEngine`（`src/runtime/run/`）**：管理 `Run` 持久身份、输入、预算预留与结算以及中止/终止原因。一个 run 的工具调用与结果不在这里，读 MMDB 中该 run 轮次的调用索引（`context::turn_receipts`）。

### 2. 会话项目和工作区

- `RuntimeStore::session_project_sync` 按会话绑定查项目。每轮从同一次读取中取得项目说明和工作目录，工具与提示词共用该快照。项目未设置目录时，使用 daemon 配置的工作区或数据根下的 `workspace/`。

### 3. 上下文协调与工作上下文（`src/runtime/context/`）

- **`ContextCoordinator`（`mod.rs`, `window.rs`, `turn.rs`, `read.rs`, `recovery.rs`）**：
  - 负责用户原文与工具调用/结果先落盘再曝光给模型；
  - 按会话和可用性版本恢复历史窗口（`restore_turn_window_at_epoch`），在模型预算内保留检查点和最近的完整记录组。
  - 按会话压缩上下文，保留可检索的原文。子调用使用自己的检查点。
  - `begin_turn` 与 `begin_child_turn` 分别打开聊天和子调用的轮次。直接工具调用由 `begin_direct_tool` 开启，`DirectToolTurn::end` 写入结果并关闭轮次。会话已有未结束轮次时，聊天排队，直接工具调用返回 409。
  - 启动恢复（`recovery.rs::recover_interrupted`）只遍历未结束的轮次，不读已关闭的轮次。重启后内存里没有任何执行：每个未结束的轮次都从开轮次的记录读到会话末尾，给没有终止的 assistant 消息补 Interrupted，不管轮次之后由谁关闭；只有还欠着的投影自己写的回答消息留给投影（`RunAttempt::Unprojected` 带上它的 id）：重试写完它，放弃时补成 Interrupted。「在世主人」只剩 harness 尝试：结果尚未决定的（等待核对或交接）由决定它的人投影结果并关闭轮次；已决定、启动重放却没能投影的（`RunAttempt::Unprojected`）由投影重试投影并关闭轮次（见 [执行与模型](execution-and-llm.md) 的投影重试）。恢复不关这两种轮次。其余未结束的轮次都被重启打断，现在关闭：状态取尝试已决定的结果，否则取 run 记录的终止状态，都没有时为 Interrupted（直接工具调用没有 run 记录）。之后账本重放若发现轮次已关闭，只投影 run 记录，不再写历史；
  - 清空会话与撤销会推进 `context.dialogue_revision`，保留原始记录。
  - 分叉（`recovery.rs::fork_session_history`，由 `RuntimeStore::fork_session` 调用）把源会话选中的可见轮次复制进新会话，一次复制一整轮：先读一遍源会话，按写入记录的 run 把要复制的记录分组（组按第一条记录的先后，组内按历史顺序），再逐组写入，第一条以 `Open` 开轮次，复制完就以源轮次的结果关闭，下一轮才开，所以分叉的会话里任何时候最多一个未结束的轮次。源会话里夹在一轮记录之间的别的记录（轮次进行中呈现的回执，轮次关闭后才由恢复写下的步输入）不打断这一轮，分叉里各归各的轮次，跨轮次的记录顺序因此可能与源会话不同。assistant 消息的片段随消息复制，按复制的先后重新编号（开头没复制的消息不复制片段）：不是模型草稿的消息（harness 尝试投影的回答）的文字只在片段里，会话视图只从片段读它，模型窗口读它的终止记录；
  - 读取会话（`session_index.rs`）只投影 MMDB 原文：轮次的状态、错误、完成时间与耗时取自它的关闭记录（自成一轮的回执取自那条记录），没有关闭记录的轮次一律显示为运行中；缓存按 MMDB 历史位置与可用性代次失效。`ConversationTurnRecord` 不带用量，用量只在关闭记录与实时 `TurnCompleted` 事件里。会话列表按 `runtime.chat_sessions` 的活跃时间排序，标题、预览、可见轮次数与最近一轮状态取自该会话的历史。
- **清除与过期会话（`src/runtime/session_purge.rs`）**：`SessionEndGuard` 通过 `ContextCoordinator::open_runs` 检查本会话和所有子会话。任一轮次尚未结束，清除和过期都会被阻止（`RuntimeStore::child_sessions_under` 按 `runtime.child_sessions_v1` 的登记列出各层子会话，最深的在前；存疑的子调用的轮次一直开着，MMDB 不结束有未结束轮次的会话）；默认会话也可以清除和过期（见上文的默认会话）。子会话随会话结束、先于它结束：`ContextCoordinator::expire_session` 与 `purge_session` 自己取子会话的列表，在同一次 MMDB 调用里逐个结束子会话，最后才结束会话本身，所以中途停下时会话仍是 Active，再做一次就接着做（已清除的子会话再清除什么也不做，过期时跳过已结束的子会话）。`SessionExpirer::expire`（由 `MemoryUpkeep` 调用）在会话的历史锁下检查阻碍，用 `RuntimeStore::freeze_chat_session` 把列表要显示的标题、预览、轮次数与状态固定到会话记录（不动 `updated_at_ts`），再调 `ContextCoordinator::expire_session`：在同一次 MMDB 调用里先核对会话的位置仍是提炼覆盖到的位置（不符时子会话也不动），再过期仍是 Active 的子会话与会话本身；成功后丢掉内存里的会话、唤醒 `SessionSweeper`，并通过 `ControlEvents` 推送会话列表。会话列表与 `get_chat_session_summary` 对 Expired 的会话不读历史，用固定下来的内容并带 `expired_at_ts`；快照接口不加载它，直接返回空内容与 `expiredAtTs`。`Runtime::purge_preview` 汇总 MMDB 的事实（位置、`memories_from_session`）与 `SessionEndGuard` 的阻碍，算出确认摘要（位置与记忆只取会话本身：记忆只由提炼器与主人写，提炼器只读聊天会话，子会话没有记忆）；`Runtime::purge_session` 在会话历史锁下重算预览、核对摘要，再调 `ContextCoordinator::purge_session`（先子会话、后会话），然后对它清除的每个会话由 `SessionCopies::forget` 让各模块删自己的行：`harness::inbox::forget_session`（输入与步投影，否则重启会重放进已清除的会话）、`AttemptLedger::forget_session`（先记下标记行 `forgotten/{会话摘要}`，再删回答 blob：blob 按正文摘要共享，尚未忘记的会话的尝试仍引用的保留，等那个会话也忘记时再删，与忘记的先后无关；尝试记录保留；待投影的结果；`last_success`）、`memory::distill_state::forget_session`（提炼计划与水位）、`RunEngine::forget_session`（运行、步骤与进度）与 `RuntimeStore::forget_chat_session`（会话记录）。`runtime.child_sessions_v1` 的登记行保留，这个 id 不会被别人占用，过期之后再清除时也找得到子会话；没有正文的 `runtime.chat_requests_v1`、`miumiu.working-context.v1`、`context.compact`、`context.dialogue_revision`、`runtime.session_harness_v1`、`daemon.tool_operations` 不删。`SessionSweeper` 在后台按 MMDB 的 `pending_sweeps` 清扫，清除的会话先补删副本；组合根在账本恢复与重放之前先补删上次没删完的副本，启动的输入队列恢复也跳过已清除的会话。会话列表与 `get_chat_session_summary` 不返回已清除的会话；分叉的会话记录带 `forked_from`。
- **`WorkingContext`（`working.rs`）**：为每次 `Run` 保留最多 8 个修订，记录输入、授权目标、来源 pin、检查点与 token 差值遥测；`shadowPlannerEnabled`（默认关闭）只做 token 遥测对比。

### 4. 记忆（`src/memory/`）

- **提炼与维护（`distill.rs`, `upkeep.rs`，`knowledge/memory`）**：
  - `MemoryDistiller` 是提炼器的接口：给它一个窗口（编号的记录与带编号的记忆），它提出变更。`LlmDistiller` 调一次模型（`distill_task`：有 `memory` 路由用它，否则 `general`，路由不可信时返回 `DistillError::Untrusted`）；测试用脚本化的替身。`validate` 是纯函数，按窗口把提议解析成 `DistilledChange`（来源 pin、目标记忆与期望修订号），不合规的丢弃。
  - `MemoryUpkeep` 是唯一的后台任务，由组合根在默认 profile 授予 `knowledge/memory` 时启动（提炼关掉时也启动，负责过期）、停机时最先停下：启动后先写完遗留的计划，之后每 60 秒一个 tick（`run_once(now)`），按会话单飞。每个会话的状态机：会话不是 Active 就跳过；有遗留计划先写完；提炼开着、不在等待重试、水位之后有已稳定的记录，并且闲置满 `idleMinutes`、关闭轮次满 `turns` 或已到过期天数，就跑至多 4 轮赶上；闲置满 `decayAfterDays` 时交给 `SessionExpirer`，提炼开着时要求水位不低于会话位置（并把这个位置交给它复核）。一轮：`ContextCoordinator::distill_activity`（只读记录头：位置、稳定到哪、关闭的聊天轮次、最后一条的时间）与 `distill_window`（读正文、按格式取文本，格式只在 `src/runtime/context/distill.rs`）→ 提炼器 → 校验 → 计划写入 `memory.distill_v1` → `write_distilled` 逐条写（操作 id = 计划摘要与序号）→ 一次 CAS 批量提交删计划、推进水位。没有变更时只推进水位。每次写计划或水位之后都复查会话是否已被清除，是就删掉这两行，所以与清除竞争也不会留下行。
