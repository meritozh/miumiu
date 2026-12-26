# MiuMiu 精简与演进计划（2026-12）

状态：已确认（2026-12-17），从 Phase 0 开工。基线 `main` @ `f934105`。遵循[项目开发准则](../../CONTRIBUTING.md)。

标注：【实测】本机运行观察；【代码】读代码得出；【文档】外部文档、源码或 crates.io 注册表数据，本地未构建验证；【推断】推理得出。

## 0. 依据

### 0.1 基线（2026-12-17 实测）

- `bash tools/verify-architecture.sh`（mmdb、workspace、minimal、research）全部通过；主库 265 个测试。
- `bash tools/verify-architecture.sh desktop` 全部通过，其中 `desktop_mvp` 4 个测试。
- `bundle-minimal` 的 lib test 构建有 39 条 unused/dead-code 警告。
- `nsh check` 失败：mise 安装的 nsh CLI 是 0.9.0（`latest`，未固定），它把原生 crate 的 nsh-core 改写为 `=0.9.0`，而该版本把 `set_clipboard` 改名为 `set_clipboard_text`。
- `tools/verify-architecture.sh` 没有执行权限（100644）。

### 0.2 Owner 决定（2026-12-17）

1. MMDB 持有一切需要持久化的东西：会话历史、中间状态、从历史提炼的记忆。
2. 记忆不存一切，只存「知识」和「个人信息」。
3. 内置一个自定义、高扩展性的 harness，用来对接和定义以后的各种工作流。
4. 通过 ACP 驱动外部 harness，例如 Codex、Claude Code、Antigravity。
5. 除界面外全部用 Rust 实现；积极复用社区库和成熟方案。
6. 目前没有具体工作流，真正用起来后再探索和扩展。
7. 清除会话时，从中提炼的记忆跟着失效。
8. 导入的记忆产物（collection/snapshot/passage）不需要。
9. 外部 agent 的权限管理参考 T3 Code。
10. 「高扩展性」指架构上的接口扩展点清晰且丰富，不要求运行时动态扩展。
11. 可以大胆删除现有代码，只要判断不再需要。

### 0.3 Owner 对 §9 的答复（2026-12-17）

12. §6 中标为「可否决」的删除项全部同意删除；动态工作流之后再设计和实现。
13. Codex 用 Rust 原生实现 app-server 协议驱动，不走 Node 的 `codex-acp`。
14. 同意 M2 轮次方案：在 `crates/mmdb` 历史中加入「轮次」作为轮次状态的唯一主人；「步骤」不单独建记录，一个步骤就是一条带类型化序号的 assistant 消息（这改变了 2026-11-25 记录的设计）。
15. 同意默认模式：聊天中的内置 harness 为 `full-access`；外部 agent 和无人值守 Work 为 `auto-accept-edits`。
16. 高质量的 Rust 社区 LLM 协议库也可以用（§7 的 LLM 一行据此重新评估）。

## 进度（2026-12-18）

- Phase 0 完成（本地）：NSH 0.9.0 与 mise 固定 CLI、CI 工作流、dependabot 调整、README 与文档修正。CI 尚未在 GitHub 上运行。
- Phase 1 完成，除第 0 项的一半：
  - 1a 删除：TUI 遗留的会话命令与通知路由、Rhai 运行时与事件源、图模板、单独的 plan-run 与约束更新。
  - 修复：StateStore 墓碑 CAS、重启打乱会话顺序与复活已删会话、取消与失败按文本判断、MCP/skill 工具名、jsonschema 外部 `$ref`、流空闲超时、熔断计数、重启后内置执行占租约、Work 预留不结算（Resume 可解除）、agent 节点失败一律判效果未知、证据检查出错判运行失败、文件工具读到数据目录与凭据、skill 脚本进程残留、`chat --session` 404 与 GET 凭空建会话、轮次结束不推送会话列表、桌面端草稿丢失与流事件字段、话题加载顺序、文件搜索截断。
  - 第 0 项：`tests/desktop_mvp.rs` 已移入 `crates/miumiu-native`。原生客户端对真实路由的契约测试推迟到 3e：`DaemonHttpClient` 是 crate 私有，`MiuMiuNative` 返回的 `Later` 只能在 NSH 引擎里等待；3e 把 wire 类型移进 contracts 后再做。目前由 `desktop/src/streamEvents.test.ts`（按 daemon 的载荷）与 daemon 侧测试分别固定两端。
- Phase 2 完成（FeatureInstance 层与 `orchestration/workflow` 改名按下文推迟到格式升级）：
  - 导入产物的 operator 命令、`/memory/artifacts/*` 路由、客户端上传下载与 `miumiu memory artifacts`。
  - Dream/Lawyer 管线（`pipeline.rs`、`inference.rs`）、outbox 与死信、提案列表与裁决、memory worker，以及 `miumiu memory proposals|jobs`。启动时显式执行 era 对账；`sources.rs` 只保留读取一侧，生产中不再写入原文 pin。
  - `TaskType::MemoryDream/MemoryLawyer` 与路由信任同步。旧 config 中的 `memory_dream`、`memory_lawyer` 路由键在读取时丢弃，其它未知键仍报错。`llm.memoryInference.trustedProviders` 仍被话题路由的信任检查使用，暂留原名。
  - 召回、记录与修正、撤回、清除、召回反馈、原文导出与 `memory reset` 保留到 M3；MMDB 一侧与磁盘格式未动。
  - Agent Plugins 加载器（`src/plugins/`）、`/v1/plugins` 与 `miumiu plugins`、`plugins` 配置节（旧 config 中的该节读取时忽略），以及 skills 和 MCP 客户端里只为插件服务的部分。`mcp.servers` 按字段区分 stdio（`command`）与 Streamable HTTP（`url`，可选 `headers`），加载配置时校验 URL 与请求头。
  - §6 模型层一行：`ModelCompletion`、`Bundle::agent_loop` 钩子，以及 `ProviderModel`/`LlmAdapter` 两层包装。Provider 描述表每行直接给出构造 `ModelClient` 的连接函数，`LlmRouter` 自己在其上做单次请求与 agent 运行，3 个 `LlmAdapter` 测试替身改为 `ModelClient` 替身。`AgentLoop`/`LoopTurn` 有 2 个测试替身，按 §2 留到 H1 再定。
  - 旧 profile 迁移代码（`legacy_profile` 与冻结的 v1 授权）：没有 `agents` 节的 config 直接使用 bundle 当前的 profile。FeatureInstance 层和 `orchestration/workflow`（以及 Cargo 特性 `feature-workflow`）改名推迟到 M2/M3 的格式升级：Work 的 `Mandate` 持久化了以 `FeatureInstanceId` 为键的 `FeatureSnapshot`，改形状或改 id 都会改变旧记录的解码和含义。
  - context 工具不再提供 `define_action`、`revise_action`、`find_action`、`actions_for`，工具描述里也不再提 Action；MMDB 中的 Action 存储随 M3 一起删。
  - TUI 一行的客户端部分：删掉只为 CLI 配置向导服务的 `connect_for_setup`/`apply_setup`；`miumiu chat` 的 Ctrl-C 调用 `cancel_chat` 取消正在运行的轮次，交互模式回到提示符。
  - 顺带修正：默认工作区移到数据目录内的 `workspace/`、文件工具保护尚未创建的受保护目录、`.gitignore` 的 `miumiu-*` 不再遮住 `crates/miumiu-*`、`mcp.servers` 接受 `.mcp.json` 的 `type` 键、daemon 进入 setup 模式时记录原因、删除 `tower`/`tower-http` 依赖。
- M2.1 轮次信封与写入一侧（`mmdb-content-v3`，需 `miumiu reset`）：历史记录带 `TurnMark`，mmdb 维护未结束轮次、关闭摘要与每轮工具调用索引并强制写入规则；所有写入者给出标记，`close_turn` 把最终状态写进 mmdb；delegate 子图以发起它的 run 为历史父 run，启动恢复取消发起轮次已关闭的子图。读取仍用 `runtime.conversation_turns`，启动恢复仍按会话扫描，这两项和删除运行时命名空间留给后续步骤。
- M2.2 读取一侧改用 MMDB：会话视图的轮次状态、错误、完成时间与耗时取自关闭记录，未关闭的轮次显示为运行中，取消与启动中断的轮次重开后仍分别显示 Cancelled 与 Interrupted；删除 `runtime.conversation_turns` 叠加层与 `runtime.session_view_revision` 读取；会话列表改为 `runtime.chat_sessions` 加各会话历史，不再全量扫描；撤销、截断、账本重放与 `commit_terminal_turn` 不再读缓存。证据 pin 的会话条目解析（`RuntimeStore::resolve_source`）仍读该命名空间：pin 绑定的是 StateStore 修订号，MMDB 表达不了，生产路径也不再写 pin，随 M3 删除。写入该命名空间的代码留给删除命名空间的那一步。
- M2.3 启动恢复只遍历未结束的轮次：唯一的在世主人是结果未决定的 harness 尝试（等待核对或交接），其余未结束的轮次由恢复补齐 assistant 消息后关闭，状态取尝试已决定的结果、run 记录的终止状态或 Interrupted；c5a8bf0 留下的缺口（重放失败后 Work 对账直接确认投影，轮次要到下次重启才关）随之消失，之后的重放见轮次已关闭只投影 run 记录。`close_turn` 关闭前给没有结果的调用写 `EffectUnknown` 结果；MMDB 允许空正文的 `EffectUnknown` 结果不依赖调用，所以不可用或依赖链过深的调用也在 MMDB 里有结果。清空与撤销先推进对话修订号再写记录，启动不再扫描历史。
- M2.4 工具调用状态改从 MMDB 读：Work 结算回合、判断子图能否解释未知效果时，按回合所在会话读该 run 轮次的调用索引（`context::turn_receipts`），`RunEngine::tool_receipts` 与 `ToolReceiptFact` 删除。直接调用工具的 API 只按 MMDB 历史处理重试：没有调用记录就执行；轮次已结束就原样回放结果，被重启或重试截断的操作返回 `effectUnknown`（200）；`daemon.tool_operations` 只保留请求摘要。由此修掉两个崩溃窗口：调用写入前崩溃后重试永久 500，调用写入后崩溃后重试永久 409。`/v1/tools/calls/{id}`、`/v1/logs` 的工具列表与 `miumiu log tools` 删除，不改成全量扫描。证据 pin 的原文解析一律以「no longer resolvable」拒绝，`RuntimeStore::resolve_source` 等删除。
- M2.5 删除运行时缓存（`miumiu-runtime-v3`，需 `miumiu reset`）：`runtime.conversation_turns`、`runtime.tool_calls`、`runtime.tool_calls_by_turn`、只写不读的 `runtime.session_view_revision` 及其全部写入者删除（`upsert_conversation_turn`、`cache_conversation_turn`、`record_tool_call_start/end`、启动恢复的工具调用重建、era 切换时的清洗、分叉与清空里的缓存维护），`ToolCallEntry` 随之删除；实时事件照常广播。生产中从未用到的运行中非聊天轮次快照（`record_presentation`）一并删除。随后清掉只为 v2 执行态数据存在的兼容代码（见 §4「格式」）。M2 完成，「每会话一个打开轮次」按 §8 等 H3 的子会话。
- M 线开始（2026-12-18 确认先做 M 线，可直接重置数据）：`miumiu reset` 把整个 `state-v2/` 移到 `retired/`，格式不符时启动报错会指名这个命令；修正准入的两个问题：认领后在开始运行前失败的请求不再堵住会话队列，排队等锁时被撤回的请求立即结束。
- M2 收尾：`miumiu service start|stop` 失败时退出码非 0（已在运行时再 start、未运行时再 stop 仍算成功）。桌面端拉起 daemon 时，如果存储格式不符，错误页显示的 daemon 日志末尾就是同一条指名 `miumiu reset` 的提示（已实测）。
- daemon 重启后，排队但尚未开始的输入不再自动执行：启动时撤回，并在所在会话留一条提示请你重发（2026-12-18 决定）。
- M3 第 1 步，mmdb 会话状态（`mmdb-content-v4`，需 `miumiu reset`）：数据库 era 与摘要键移到 `context_meta_v1`；会话头带 `Active`/`Expired`/`Purged`，`expire_session`、`purge_session` 写墓碑批次（没有未结束轮次才行，位置加一，清除另推进 epoch），`sweep_session` 分批删正文与 checkpoint 正文；结束的会话拒绝写入，Expired 的正文读出 `ContextError::Expired`，读正文的探测把它当作没有内容，`search_history` 跳过结束的会话。应用还没有调用它们，留给第 3、4 步。与设计初稿的出入记在 [M3 设计](2026-12-m3-memory.md) §2。
- M3 第 2 步，mmdb 记忆记录：`RecordKind::Memory`（类别、文本、出处）、只以历史记录为来源的浅来源边、`RecordState::Retired`；新增、修订（可带期望修订号）、遗忘、清除都不推进 epoch；「来源会话 → 记忆」与列表索引，知识记忆的词项索引；查询有列表、单条（含来源状态）、知识词项匹配（字节预算）与「某会话来源的记忆」；清除会话时在墓碑批次里清除相关记忆。所有写入路径拒绝以记忆为来源，旧召回跳过记忆。应用仍用旧的召回，第 3 步接入。
- M3 第 3 步，召回：`ContextCoordinator::memory_prefix` 取代旧的召回前缀，原生聊天、图的受限 agent 节点与持久 agent 轮次都走它；注入的文本不写历史与通知，也不进轮次来源。个人记忆的信任规则与话题路由共用 `Registry::route_trusted`；持久 agent 轮次没有执行句柄，实际走 `chat` 路由，按 `chat` 路由检查（设计里写的是 `general`）。旧的 `recall_prefix_with_sources` 与 `ContextCoordinator::recall` 删除，从这里到第 4 步之间召回为空。
- M3 第 3 步，context 工具只读：删除 `define_type`、`find_type`、`list_types`、`save`、`revise`、`relate`、`revise_relation`、`relations`、`recall`、`save_note`，保留 `search_history`、`history`、`inspect`、`read`，效果契约改为只读。`inspect`/`read` 拒绝记忆的 pin（直接调用也拒绝），过期会话的原文返回「原文已过期」。pin 的 schema 只列 `history` 与 `checkpoint`，Work 的 context 工具共用同一个 schema；Work 授权分类删掉不再存在的命令。工具描述与 `CONTEXT_PROMPT_GUIDANCE` 不再要求模型保存目标与状态。
- M3 第 3 步，披露（`miumiu-runtime-v4`，需 `miumiu reset`）：删除 `preference_sources` 与 CLI 的 `--preference-source`（把记忆 pin 发给外部 agent 的路径）；`disclose_preferences` 改名为 `disclose_standing_orders`（CLI `--disclose-standing-orders`），只管 standing orders，Work 照旧拒绝。`HarnessSelection` 拒绝未知字段，并存在输入队列与 Work 规格里，所以执行态格式升一版。
- M3 第 3 步，你的控制：`/v1/memories`（列出、查看含来源摘录或「原文已过期」、手写、改写为你的新修订、遗忘、清除提炼出的记忆）与 `miumiu memory list|show|add|edit|forget|clear`，wire 类型在 `miumiu-contracts::memory`，客户端方法在 `DaemonClient`。旧的 `memory search|…|reset` 与 `/memory/operator` 保留到第 5 步；`memory forget` 以前是已退役的命令名，现在归新命令。
- M3 第 3 步，清除会话：`GET/POST /v1/sessions/{id}/purge`（预览：要失效的记忆、分叉、阻止清除的轮次/Work/图运行/默认会话，以及位置加记忆集合的确认摘要；确认：摘要不符或有阻碍 409，未知或已清除 404）与 `miumiu session purge <id>`。清除后 MMDB 之外的副本按模块删除（输入队列、账本的回答与待投影结果、话题、Work 前台受理、已结束的图运行、运行记录、会话记录），`SessionSweeper` 在后台清扫并在重启后接着做，启动时先补删上次没删完的副本。会话列表与快照不返回已清除的会话；默认会话不能清除。`DELETE /v1/sessions/{id}` 留到第 6 步。
- M3 第 4 步，提炼器：原生聊天按这一轮实际所走的路由判断能否带个人记忆（harness profile 可以把模型钉在别的 provider 上）。工具注册带 `distillable`，只有 `web_search`、`web_fetch` 打开。新增可选路由 `memory`（缺省走 `general`）与 `memory` 配置节。`MemoryDistiller`（LLM 实现与测试替身）在后台任务 `MemoryUpkeep` 里每分钟检查聊天会话，闲置满 10 分钟或关闭轮次满 32 个时提炼：读水位之后已稳定的用户消息、assistant 回答（只作上下文）与可提炼工具的结果，每条至多 8 KiB、一轮至多 32 KiB，调一次可信路由上的模型，校验后的变更先存为 `memory.distill_v1` 里的计划，按幂等操作 id 写入，再推进水位；启动先写完遗留的计划，清除会话时删掉这两行。与设计的出入记在 [M3 设计](2026-12-m3-memory.md) §4。
- M3 第 4 步，过期：同一个后台任务让闲置满 `memory.decayAfterDays`（默认 90 天）的聊天会话过期：提炼开着时先提炼到最后一条记录（失败或没有可信路由就不过期），关着时直接过期；阻碍与清除相同（`SessionEndGuard`，默认会话暂不过期）。过期前把列表显示的标题、预览与轮次数固定到会话记录；之后会话照常列出并带 `expired_at_ts`，快照为空并带 `expiredAtTs`，发消息与分叉返回 409，记忆照常可用。与设计的出入记在 [M3 设计](2026-12-m3-memory.md) §5。
- M3 第 5 步，删除旧栈（`mmdb-content-v5`，需 `miumiu reset`）：`src/` 一侧删去 `/memory/operator`、原文下载路由及其响应头、`miumiu memory search|remember|inspect|correct|retract|purge|feedback|source-export|reset`、`AssistantMemory` 与 `assistant_memory.era.v1` 栅栏，以及清空会话前的旧 pin 检查；`MemoryExposureContract` 删除，工具只用 `distillable` 声明能否提炼。MMDB 一侧删去 `memory.rs` 与 `memory/`（断言、实体、关系、提案、导入产物、本体 Type/Object/Relation/Action 及 operator 召回）、`memory_metadata_v1`、`artifact_snapshot_blobs_v1`、`context_adjacency_v1` 分区、记录表的旧家族与 operator 检索受众，以及 `store_format` 的重置计划与日志（`StoreLease` 保留，`miumiu reset` 用它）。执行态格式仍是 `miumiu-runtime-v4`：没有哪一行改了含义，遗留的 `assistant_memory.*` 命名空间随 `miumiu reset` 移走。由此「直接调用工具在 `miumiu memory reset` 之后重试会再执行」的问题随命令一起消失：唯一的重置同时移走历史与请求摘要。与设计的出入记在 [M3 设计](2026-12-m3-memory.md) §7。
- M3 第 6 步，默认会话轮换：默认会话不再是固定在会话池外的 `default`，它的 id 存在 `runtime.default_session_v1`，由 `SessionRuntime` 持有；它过期或被清除后，下一次取默认会话时新建 `chat-<ulid>` 会话代替它，结束的会话不再被当作默认会话。清除与过期不再因默认会话而被阻止（`PurgeBlocker::DefaultSession` 删除）。与设计的出入记在 [M3 设计](2026-12-m3-memory.md) §6。
- M3 第 6 步，删除 `DELETE /v1/sessions/{id}` 与 `RuntimeStore::delete_session`：它只删会话记录、留下历史与记忆，没有客户端调用它；去掉一个会话只能清除。
- M3 第 6 步，会话列表事件：过期后也推送 `sessions_changed`（清除本来就推送）；事件通道改由组合根创建的 `ControlEvents` 持有，HTTP 处理器与 `SessionExpirer` 共用。
- M3 第 6 步，桌面端过期标记：会话列表项与快照的过期时间进了 TS 类型（原生客户端把快照的 `expiredAtTs` 带给前端）；过期的会话在侧边栏标为「已过期」，打开后显示说明、输入框禁用；会话列表事件实时更新这些标记。
- M3 第 6 步，桌面端清除会话：顶栏的「清除会话」取预览，列出将失效的记忆原文、分叉与阻碍（有阻碍时不能确认），带摘要确认；409 时重新取预览并提示；清除后打开 daemon 当前的默认会话。
- M3 第 6 步，桌面端记忆视图：侧边栏的「记忆」打开主区面板，列出个人与知识记忆（文本、提炼或手写、修订时间），可以手写、就地编辑、遗忘、按需查看来源（摘录、「原文已过期」或「已清除」）与「清除全部提炼的记忆」（手写的保留）。主区改由一个 `mainPanel` 信号决定显示聊天、设置还是记忆。M3 完成：主人在升级后运行一次 `miumiu reset`（见第 5 步）。
- M3 真实模型冒烟（2026-12-18，主人同意，codex provider、`gpt-5.6-luna`、独立数据根、合成文本）：一轮聊天正常作答；约 75 秒后提炼器写出 3 条个人记忆（过敏、城市、名字）；新会话里的回答用上了它们；daemon 日志无 ERROR/WARN。桌面端在 0.10.0、双语和新界面之后还没在真实窗口里打开过，只跑了无头测试。
- H 线前的决定（2026-12-18）：主人在 H 线完成后一次重置数据、改用新版；H 线所有改格式的变更合并成一次执行态格式升级，FeatureInstance 层与 `orchestration/workflow` 改名也放进这一次。Claude 暂缓：以后研究如何在 Rust 生态里用 ACP 驱动 Claude，现有 Claude 驱动先保留，H4 先做 `agy acp`。
- H1 第 1 步，git checkout broker 移到 `tools/pinned_checkout.rs`，带着它自己的有界 git 运行器；Work、内置的固定检出审阅、路由与两个外部驱动改从 `tools` 引用它，行为不变，并补了读固定修订的测试。驱动进程的 `command` 与 `Connection` 留在 `drivers/process.rs`（见 [H 线设计](2026-12-h-line.md) §2.5）。
- H1 第 1 步补正：broker 测试建仓库用的 git 也像运行器一样用 `/usr/bin/git`、清空环境、不读全局与系统配置。以前它继承调用者的 `GIT_DIR`、`GIT_INDEX_FILE`，在 Git 钩子里跑测试时会把夹具写进正在提交的仓库。
- H1 第 2 步，账本端口：组合根只构造一个 `AttemptLedger`，交给 coordinator、启动的轮次巡检、会话清除与 `WorkDriver`；账本对 Work 的四处调用改走 harness 定义的 `RoundGuards`（Work 的 `WorkGuards` 实现，构造账本时交入），`project_control` 与交接计量改走 `Rounds`（`WorkRuntime` 实现，回合结算从 `WorkDriver` 移到 `work/rounds.rs`），`src/harness/ledger` 不再有 `feature-work`；`FakeGuards`、`FakeRounds` 测试经账本的公开入口。`meter` 暂返回 `WorkUsage`、`reconcile` 收账本参数、`reopen` 留到第 4 步，见 [H 线设计](2026-12-h-line.md) §2.6。
- H1 第 2 步补测：Work 回合的尝试在运行中进入 `NeedsReconciliation` 后，经 coordinator 的 `control` 对账，测试确认回合由 `Rounds` 结算、投影确认、轮次关闭。以前只有账本层的 `FakeRounds` 测试，没有测试走这条线上路径。
- H1 第 3 步，聊天前缀交给调用方：活跃话题板（带本会话展示过的 Work 版本）与 `PromptRuntime` 的 Ephemeral 片段由会话拼好放进 `TurnRequest.prefixes`，要不要召回记忆由会话按自己的特性算好放进 `recall_memory`，召回仍由内置路径按所选 profile 的模型做；coordinator 不再持有 `prompts`、会话特性与 `work_intake`。前缀改在路由之前渲染一次，交接到内置驱动时沿用（不再在派发后重新渲染），其余行为不变：先提交的测试经会话入口固定了前缀的内容、顺序、不进历史与 Work 回合没有前缀，重构时断言没动。见 [H 线设计](2026-12-h-line.md) §2.4。
- H1 第 3 步补正：Work 回合不带聊天前缀、不召回记忆改由 coordinator 守，`execute` 拒绝带 `prefixes` 或 `recall_memory` 的 Work 回合请求。第 3 步把前缀拆成平铺字段后，这条规则只靠会话这唯一的调用方算对条件；第 4、5 步分组时改用类型表达。
- H1 第 3 步补测：内置转内置的交接经会话入口测试，第二个尝试的模型请求只带一块话题板、一份记忆，话题板是路由之前渲染的那份（第一个尝试期间新开的话题不在上面）。以前没有测试把交接送进内置路径。§2.4 补上：内置转内置也沿用这份渲染，第一个尝试自己的工具调用改了的状态也看不到。
- H1 第 4 步前补测：只读的研究 Work 指定一个 Git 检出时，回合经 `WorkDriver` 跑在内置 harness 上，尝试记下准入时的修订，模型读到的是那个修订的文件，不是改过的工作副本。以前没有测试走到内置路径给 Work 换上固定修订读取的那一支，第 4 步要改它。
- H1 第 4 步，回合主人：`TurnRequest` 的 `review`、`work`、`lease` 合成 `round`（回合主人、`ExecutionInput`、租约）；coordinator 里 Work 的披露、固定修订读取、外部回答的报告与提交改问 harness 定义的 `RoundOwner`（`WorkReview` 实现，`claim_execution` 认领时建好），重启后观察到的外部回答由 `Rounds::reopen` 重建主人。`src/harness` 不再有 `feature-work`，`tools/verify-architecture.sh` 每次运行先检查这一点。行为不变；新测试经 Work 的公开入口确认回合主人的限额进了尝试，`reopen` 重建的主人与回合跑时的那个限额、披露相同。`disclose` 只返回文本、`settle_answer` 收打开的检出等出入见 [H 线设计](2026-12-h-line.md) §2.6。
- H1 第 4 步补测：只读的研究 Work 指定一个 Git 检出时，外部驱动的回答经回合主人的 `settle_answer` 与 `submit` 成为回合的报告，引用的文件按准入时的提交读，不读改过的工作副本；`reopen` 为该尝试重建的主人仍授权尝试所在的检出、不排除外部驱动（重启后 `observe` 结算前查的正是这两项），把同一回答结算成同一份报告，再次提交是幂等的。以前没有测试调用 `settle_answer` 与 `submit`。coordinator 里「检出仍是派发时的修订」的比对与 `observe` 的守卫要有驱动才走得到，已列进第 5b 步 `FakeDriver` 的测试（[H 线设计](2026-12-h-line.md) §2.8）。
- H1 第 5a 步，驱动接口：`HarnessDriver`（`harness/driver.rs`）有三个实现，`BuiltinDriver`（原来的 native 路径）、`CodexDriver` 与 `ClaudeSdkDriver`（两个外部审阅驱动共用固定检出与修订绑定），`ExternalDriver` 枚举删除。coordinator、路由、交接与账本不再按驱动名或「是不是内置」分支，改读驱动声明的 `DriverTraits`。注册表 `Drivers` 在组合根构造，关掉的驱动 id 仍保留。行为不变：先提交的测试固定了路由记下的每个候选、排除原因与保留 id，重构时断言没动；新测试把声明了同样性质的驱动注册在新 id 下，路由照性质对待它。出入见 [H 线设计](2026-12-h-line.md) §2.3。
- H1 第 5a 步补测：上一条说的先提交的测试只经 `candidates` 走过非 Git 目录上的聊天轮次，准入的其余分支没人固定。新测试直接调 `evaluate`，固定 Work 回合（编码 Work 只给内置；只读回合不要求审阅者给显式检出，回合的排除或更早的硬预算在探测之前挡住它们）、解析不到的工作区、更窄的可写聊天检出、非文本输入与没有工作区读取授权的 bundle。它们对 5a 之前的 `candidate_exclusion` 原样通过；把外部排除挪到固定检出的提前返回之后、去掉 Work 回合免显式检出的条件或去掉更窄检出的规则，都会让它们失败。
- H1 第 5a 步补正：不在进程内的驱动只在只读授权下准入，交接收窄也要求只读，规则在 `DriverTraits::needs_read_only`。5a 把这条只挂在 `PinnedCheckout` 上，不在进程内、又不要固定检出的驱动在可写的聊天轮次也会准入，交接给它也不要求只读，而以前的 `candidate_exclusion` 对每个外部驱动都要只读授权。两个审阅驱动与内置驱动的准入不变，上一条的测试没动；这样的驱动今天没有，外部驱动能不能写留给第 8 步的模式（[H 线设计](2026-12-h-line.md) §2.3）。
- H1 第 5a 步补正：`Drivers::new` 拒绝性质互相矛盾的驱动，内置驱动与关掉的驱动也查：在进程内与读会话窗口必须同真同假，在进程内的不续用原生线程，不在进程内的不计量模型调用。coordinator 按 `input` 打包、按 `in_process` 派发，矛盾的性质会让进程外的驱动收到空提示词，或让进程内的驱动丢掉交接说明，没有任何报错。今天的三个驱动都满足这几条；第 5b 步只剩一条路径之后再看能否合成一个类型（[H 线设计](2026-12-h-line.md) §2.3）。
- H1 第 5b 步前补测：脚本化的 `FakeDriver`（`harness/fake.rs`，只在测试里编译）是 `HarnessDriver` 的第四个适配器，经会话入口固定外部路径今天的行为：回答连同用量投影进轮次；`NotStarted` 记 `Failed` 并标 `not_started`；`NeedsReconciliation` 保留会话租约；停止会取消驱动的 `stop`；披露 epoch 变了，回答结算为 `Cancelled`；重启后观察到的回答，来源已撤回时判 `Cancelled`；从它交接给内置驱动，内置尝试的模型看到交接记录。Work 的集成测试里，回合的检出在派发后有了新提交时，外部回答判 `Failed`、回合没有报告；重启后 `reopen` 重建的主人不以尝试所在目录为根时，观察到的回答不结算，以它为根时结算成回合的报告。以前这些路径只有真实的 Codex、Claude 进程走得到（[H 线设计](2026-12-h-line.md) §2.8）。
- H1 第 5b 步，先改两个类型，行为不变：尝试报告的 `projection` 从字符串改为枚举 `OutcomeProjection { Live, Answer }`，持久化的值仍是 `"builtin"`、`"external"`（新测试固定）；驱动运行时报告的事件改名为 `DriverEvent`，从 contracts 移进 `harness::driver`，`Progress` 改叫 `Draft`，contracts 不再依赖 tokio。`Evidence` 保留名字、不加 `Activity` 的理由见 [H 线设计](2026-12-h-line.md) §2.2。
- H1 第 5b 步，一个泵、一个结算、一个投影：coordinator 不再分内置与外部两条执行路径。每个驱动都由同一个事件泵看守（账本通知或每 100 ms 检查停止，读披露文本的驱动还看披露 epoch，停了就取消 `DriverTurn.stop`），由同一个 `settle` 把结果变成阶段与报告（保留 epoch 与来源授权两道检查，都判 `Cancelled`），再由与启动重放相同的 `project` 按 `OutcomeProjection` 写进轮次；内置驱动不再自己看守停止，模型开始之前仍同步问一次。行为不变：第 5b 步前补测的 `FakeDriver` 测试与原有测试的断言没动。与设计的出入（`observe` 仍单独结算、run 记录仍由会话收尾、实时只在结算后投影回答等）见 [H 线设计](2026-12-h-line.md) §2.2。
- H1 第 5b 步补测：泵只对读披露文本的驱动看守披露 epoch。别处有来源撤回时，宿主取消 fake 的 `stop`（它等着停，没有回答），而内置尝试照常跑完、结算出回答。以前去掉这个条件或把它反过来都没有测试失败。
- H1 第 5b 步补正：结算前的来源授权检查改看驱动拿到的输入，不看结果的变体。5b 把它放进了 `Answered` 的分支，读披露文本的驱动给出 `Settled` 的 `Finished` 时，来源撤回之后也照样结算、把回答写进轮次，以前的 `external()` 会判 `Cancelled`。今天的 Codex、Claude 不给 `Finished`，问题是潜在的；新的 `FakeDriver` 测试固定它（[H 线设计](2026-12-h-line.md) §2.2）。
- H1 第 5b 步补测：`FakeDriver` 加了 `Draft` 与 `Evidence` 两步，固定泵收下这两种报告的方式。一页证据先存下再放行给驱动；提交不对、宿主已要停、披露已失效或存不下的一页被拒绝，尝试待对账，不留这页；草稿成为轮次的实时预览，`current_draft` 读到同一份。以前去掉这几道检查或这条预览都没有测试失败（[H 线设计](2026-12-h-line.md) §2.2）。
- H1 第 5c 步前的整理，行为不变：Codex 驱动在构造时从组合根拿到找可执行文件的办法与登录文件（`CodexInstall`），不再自己读 `plugin_config`；它要求的 `-c` 只读覆盖集中在一处；Claude 驱动把「找 SDK、Node 与密钥」与拉起进程分开。这样第 5c 步的修订号不必拉起进程，测试也能换上假的 app-server。
- H1 第 5c 步，profile 修订不含可执行文件报告的东西：Codex 的修订改由驱动 id、MiuMiu 要求的只读配置、登录代次与固定检出算出，不再含钉住的版本与握手里报告的生效配置（它随 Codex 版本变）；Claude 的修订逐字不变（D3）。修订不再需要进程，派发与观察不再先拉起探测进程。新测试用假的 app-server 走真实握手，两个报告不同配置的「版本」探出同一修订。本步之前存下的 Codex 修订不再相等，格式号不变（[H 线设计](2026-12-h-line.md) §2.1）。
- H1 第 5c 步，便宜的探针：两个审阅驱动按可执行文件（规范路径、inode、mtime 与 ctime；Claude 是 Node 与 SDK 的清单）记住它上次的回答，通过了握手或报告了不支持的版本，之后的探测只开检出、读登录或密钥，不再拉起进程，直到可执行文件变了；版本以外的失败不记，下一轮再试。本机的 Codex 0.178.0 因此只握手一次，候选的原因写明它报告的版本。新测试用假的 app-server 数启动次数：两次探测一次启动，可执行文件变了再一次，不兼容的版本也一样，起不来的下一次照样握手。版本闸门仍是正好 0.167.2，改成下限在第 27 步（[H 线设计](2026-12-h-line.md) §2.1）。
- H1 第 5c 步评审后的修正：记下的握手通过只担保可执行文件与当时看到的宿主配置，配置层、挂载与权限 profile 可以在可执行文件不变时改变。审阅进程在派发时没起来尝试、或重启后观察时读不了线程，驱动就忘掉记下的回答，下一次探测重新握手，路由不再一直选中一个每次都起不来的 Codex；私有原生状态目录每次探测照查。新测试让假的 app-server 报告一个宿主配置层：缓存挡住了它，派发失败之后探测重新握手、给出拒绝的原因，去掉这一层又可用；观察失败也一样。包装脚本背后换了的可执行文件仍看不出来（[H 线设计](2026-12-h-line.md) §2.1）。
- H1 第 5c 步评审后的修正，Claude 的 SDK 版本：起会话之前先读 SDK 清单里的版本，不是钉住的 0.3.322 就报出它的版本，探测记下这个回答，不再每次都拉起一个马上退出的 Node。以前适配器在 Node 里才发现、退出时什么都不回，探测每次只得到「harness connection closed」。新测试按清单判版本；一次临时的端到端探测（假 SDK 清单写 0.3.346、记录启动次数的 node）两次探测零次启动，以前是两次（[H 线设计](2026-12-h-line.md) §2.1）。
- Claude 适配器的清单改回驱动钉住的 SDK 0.3.322：dependabot 把 `package.json` 一路升到了 0.3.346（之后它的 npm 条目已经去掉），驱动、适配器与 SDK 自带的 Claude Code 2.1.322 却只认 0.3.322，照清单装出来的 SDK 探测时不可用；功能与架构文档写的 0.3.337 也改成 0.3.322。要用更新的 SDK，须先在装好它、配好密钥的机器上跑通真实握手，再一起改驱动的 `VERSION`、适配器的两道版本检查与清单，这会改变 Claude 的修订号（D3）。
- H1 第 6 步，删除 `AgentLoop`、`LoopTurn`：contracts 的 `agent_loop` 模块（连同 `TurnPhase`）删掉，`BuiltinLoop` 的循环并进内置执行循环 `BoundTurn`，`LlmRouter` 不再带可替换的循环。行为不变：两个测试替身测的边界先改由直接驱动 `BoundTurn` 的测试固定（没有冻结的批次不执行工具、批次待执行时不开新的模型步、没走到终态就没有输出、失败的模型步不再派发），删除时断言没动；OpenAI 的线上测试改跑生产的循环（[H 线设计](2026-12-h-line.md) §2.7）。
- H1 第 6 步评审后的补测：内置执行循环的步骤边界改经公开入口 `run_agent_with_model` 测（工具批次落在两次模型步之间，第二次模型请求才带着工具结果；失败的模型步结束轮次，模型只被请求一次），不再乱序调 `BoundTurn` 的私有方法、断言私有状态；「没走到终态就没有输出」从公开入口触发不了，删掉（[H 线设计](2026-12-h-line.md) §2.7）。
- H1 第 6 步评审后的整理，行为不变：`BoundTurn::run` 改成按值推进的状态机，状态从 `BoundTurn` 的字段变成 `run` 的局部变量，每一步拿走它推进的状态、交回下一个；`request_model`、`execute_tools` 的守卫与 `into_output` 删掉，连同 `run` 与这几个方法里在生产中走不到的四个报错分支，`execute_tools` 改名 `tool_step`。失败的一步不会再派发由所有权担保，上一条的测试没动（[H 线设计](2026-12-h-line.md) §2.7）。
- H2 第 7a 步之一，执行态格式升到 `miumiu-runtime-v5`（需 `miumiu reset`；v5 到 H 线结束前仍会改形状、不再升号）：harness 不再引用 `crate::work` 的类型。尝试授权里的回合预算改叫 `owner_budget`（contracts 的 `WorkBudget`），派发时的回合读数改为 `owner_meter_at_dispatch: Option<Spend>`；`Rounds::meter` 交回 `RoundMeter`（已结算的调用与 token、有没有调用在途、按尝试记下的预算是否已用完或说不清），交接的归属与「预算已用完」的检查照旧。尝试报告里的 Work 提案改为回合主人的不透明值 `owner_report`，由 Work 自己编码、读回。`tools/verify-architecture.sh` 加上 `src/harness` 不得出现 `crate::work` 的闸门（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7a 步之二，运行模式与交互模式取代两个布尔值（v5 之内）：`HarnessSelection`、`HarnessProfile`、尝试授权与工作区租约的 `read_only`、`approve_writes` 改为 `runtime_mode`/`interaction_mode`（授权里是 `EffectiveMode`，租约里是 `shares_workspace`），类型在 contracts 的 `permission.rs`。按机械映射保持行为：`plan` 即原来的只读，`approval-required` 即原来的写审批，其余模式与不指定一样。`DriverTraits` 移进 contracts、加上 `modes`（内置驱动不跑 `auto`，审阅驱动只跑 `plan`），候选记下驱动 id、性质与它会跑的模式，取代 `capabilities`；授权另记 `restart: RestartPolicy` 与 `unmetered`，取代 `external_driver`。会话偏好改存 `runtime.session_harness_v1` 的 `SessionHarness`。CLI 的 `--checkout`、`--approve-writes` 照旧（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7a 步之三，工具的审批类别（v5 之内）：`ToolEffectContract` 加上 `approval: ApprovalClass`（`workspaceEdit`、`child`、`internal`，默认最保守的 `command`），在注册处声明：`write`、`edit` 与 Work 的 `ProjectWrite` 是编辑，聊天的 `delegate` 与 Work 的 `Graph`、`Delegate` 是子调用，Work 的证据、产物、报告、提问、按命令授权的 `context` 与前台的 `work_intake` 是内部记录，shell、skill 脚本与 MCP 照默认。Work 授权的类别与 `WorkToolRole` 在同一个 match 里定下。还没有谁读它（第 8 步的闸门才读），它进了图工具契约的摘要（[H 线设计](2026-12-h-line.md) §3.3、§7.5）。
- H2 第 7a 步之四，审批的形状（v5 之内）：尝试的审批记下请求的类别（`command`、`file-change`、`permission`）、对象（工具名加实际输入的摘要）与回答；控制命令 `approve`、`deny` 合成 `decide { approval_id, action_digest, decision }`，回答取 `accept`、`acceptForSession`、`decline`、`cancel`。行为照旧：只接受 `accept` 与 `decline`，另两个要第 8 步的会话授权与取消，现在报错、不改变什么；CLI 的 `approve`、`deny` 照旧（[H 线设计](2026-12-h-line.md) §3.4、§7.5）。
- H2 第 7a 步之五，`RunKind` 删去只在测试里出现的 `Workflow`、`Memory`（v5 之内），测试改用 `Task`。第 7a 步至此完成：H2 的持久化形状、`RestartPolicy`、`ApprovalClass` 与 `RunKind` 都已在 v5 里，行为按机械映射不变，`src/harness` 不再引用 `crate::work`（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7a 步补测：回合尝试交接时的花费归属经按测试设定读数的回合计量测（账本计数与回合读数之差取大、调用在途时 token 未知、不计量尝试的调用次数未知、预算用完或没有基线时拒绝），两个经会话入口的交接测试另断言派发写下的重启策略、`unmetered` 与模式（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7a 步评审后的修正：`src/harness` 不得引用 `crate::work` 的闸门改为按整条路径匹配整个文件，补上按行匹配漏掉的写法（分组导入里跟在别的项后面的 `work::`、`super::super::work`），不再误中 `miumiu_contracts` 的分组导入（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7a 步评审后补测：内置的审批路径经会话入口测，`approval-required` 的聊天轮次调 `write`，主人回答前不写，审批记下 `file-change` 与工具名加摘要的对象，`decide accept` 之后写成并记下回答（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7a 步评审后的修正：`auto-accept-edits` 与 `auto` 不再按 `full-access` 悄悄运行。内置驱动在第 8 步之前只声明 `approval-required` 与 `full-access`；准入拒绝驱动不跑的运行模式（`mode_unsupported`），保存 profile 时上限不受支持也报错（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7a 步评审后改测：回合交接的花费归属不再直接测私有的 `AttemptScope::after`，改经 Work 的 `run_work` 与 `control(Handoff)` 测（派发写下的基线、预算用完时拒绝、后继从账本计数与回合读数逐项取大的花费起步、回合有调用在途时 token 未知），不计量尝试交接的花费在外部驱动交给内置的测试里测（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7b 步之一，删除 FeatureInstance 层（v5 之内）：profile 的 `features` 每项改为 `{ feature, config }`，`FeatureSnapshot.grants` 以 `FeatureId` 为键，Work 规格里的授权快照随之改形状；删去 `FeatureInstanceId`、`contains_instance`，`attenuate` 按特性名裁剪，摘要域名升为 `miumiu.feature-profile.v2`（子快照 `miumiu.feature-snapshot.v2`）。`config.json` 里带 `id` 的旧条目在读取时处理：与 `feature` 相同就丢掉 `id`，不同就报错（[H 线设计](2026-12-h-line.md) §7.5、§7.6）。
- H2 第 7b 步之二，`orchestration/workflow` 改名为 `orchestration/work-graph`，Cargo 特性 `feature-workflow` 改名为 `feature-work-graph`（依赖 `feature-work`）。`config.json` 里的旧名读作新名，daemon 启动时按条记一行警告；Work 规格里持久化的旧名不迁移（v5 之内）。第 7b 步至此完成（[H 线设计](2026-12-h-line.md) §7.5、§7.6）。
- H2 第 7b 步评审后的修正：`config.json` 里只把 `feature` 改成 `orchestration/work-graph`、留着旧 `id` `orchestration/workflow` 的条目照常读取，不再因「实例 id 已删除」让 daemon 起不来；比较 `id` 与 `feature` 前两者都按改名表换成新名（[H 线设计](2026-12-h-line.md) §7.6）。
- H2 第 7b 步评审后补记：运行与存储架构文档里 v5 之内的形状变化补上第 7b 步的三项：Work 授权快照以特性为键、特性摘要的域名升为 v2、`orchestration/workflow` 改名且 Work 规格里的旧名不迁移（[H 线设计](2026-12-h-line.md) §7.5）。
- H2 第 7c 步前补测：图的 agent 节点今天的三条行为先由测试固定。delegate 的子 Agent 的模型请求带着 delegate 的系统提示与「focused sub-agent」附言；Work 图里的 agent 节点在 Work 会话里按子租约跑委派的一步，模型收到任务与 Work 的委派说明，节点交回回答文本；规划器产出的 agent 节点被拒。以前去掉系统提示、或 Work 执行器不再接这种节点，都没有测试失败（[H 线设计](2026-12-h-line.md) §7.1）。
- H2 第 7c 步之一，行为不变：delegate 的子 Agent 的系统提示不再写进图节点的 config，改由图执行器持有。组合根构造 `RuntimeGraphExecutor` 时交给它 delegate 的说明（主人的系统提示加「focused sub-agent」附言，文字不变），delegate 工具不再持有系统提示。补测的断言没动（[H 线设计](2026-12-h-line.md) §7.1）。
- H2 第 7c 步之二，有类型的 agent 节点（v5 之内）：图节点的 `opaqueLegacy { adapter, config }` 换成 `agent { prompt, selection }`（`selection` 是 contracts 里新加的 `CallSelection`），delegate 与 Work 的委派都建这种节点，执行器不再按 adapter 字符串分派；两个执行器仍走原来的子轮次路径。校验沿用旧规则（任务非空、`NonIdempotentWrite`），并暂时拒绝非默认的选择，免得写了却不照做；规划器照旧拒绝 agent 节点。完整的校验在第 28 步（[H 线设计](2026-12-h-line.md) §7.1）。
- H2 第 7c 步评审后改测：Work 图里 agent 节点的测试不再按字段直接构造 `WorkNodeExecutor`，改经 `run_work` 跑一个回合：模型调 Work 的 `delegate`，经建图、校验与 `drive_work` 跑完子图，回合拿回子轮次的文字。生产者写下非默认的选择时这个测试失败，以前不会（[H 线设计](2026-12-h-line.md) §7.1）。
- H2 第 7d 步，删除图里已无入口的约束（v5 之内）：图运行上下文的 `constraints`、`constraint_revision`、`constraint_sources`，交给规划器的上下文里的 `constraints`、`constraint_revision` 与图计划的 `constraint_revision` 删掉，规划提示词不再带约束；重规划时按约束版本丢弃提案的分支随之删除（版本没有写者，走不到），`ReplanDiscarded` 事件仍记被重启打断的证据检查。唯一的入口 `POST /graph/runs/{id}/constraints` 在 1a 已删；Work 自己的约束不受影响。第 7 步至此完成（[H 线设计](2026-12-h-line.md) §7.4）。
- H2 第 8 步之一，内置驱动的闸门：`harness/permission.rs` 的 `builtin_gate` 按工具的审批类别与尝试的模式决定放行、询问还是拒绝，取代「`approval-required` 时每个写操作都问」；内置驱动加上 `auto-accept-edits`（编辑直接执行、命令询问），`child` 与 `internal` 的工具在任何模式下都不问。`plan` 的尝试只看得到不会询问的工具。聊天轮次在会询问的模式下照常用会话的工具快照（以前只有文件工具），由闸门决定问什么；Work 回合在 `plan` 与会询问的模式下仍用 `for_controlled_work`（[H 线设计](2026-12-h-line.md) §3.3）。
- H2 第 8 步之二，Work 的长期同意（O1）：授权含 `ExecuteShell` 的 Work，回合在自己 worktree 里的 shell 不再询问（回合主人的 `limits` 报告 `standing_shell`，闸门按 Work 授权的分类认出这个 shell）。Work 回合藏不藏图叶子与委派子轮次改由闸门决定：闸门会对回合的某个工具询问时仍用 `for_controlled_work`，都放行时（`auto-accept-edits` 下的编码 Work）回合看到全部工具（[H 线设计](2026-12-h-line.md) §3.3、§3.7）。
- H2 第 8 步之三，审批的另两个回答：`acceptForSession` 放行并在同一次提交里写下会话授权（`grant/{会话}/{对象}`，对象是工具名加实际输入的摘要），之后本会话同一对象不再询问、仍按固定的目标执行，清除会话时删掉；`cancel` 拒绝并停下提问的尝试。两者以前报「not supported yet」（[H 线设计](2026-12-h-line.md) §3.3、§3.4）。
- H2 第 8 步之四，审批的过期：取代固定的 300 秒，聊天 15 分钟；Work 回合等到回合租约报告的剩余活跃时间用完（`ExecutionAuthority::active_left`，Work 的活跃时间预算判停也改读它），至多 24 小时；都不超过尝试的截止时间，过期等于拒绝（[H 线设计](2026-12-h-line.md) §3.4）。
- H2 第 8 步之五，硬预算只算 token 与模型调用次数：截止时间（`agents.runBudget.maxDurationSecs`）与 Work 的活跃时间不再把外部驱动挡在路由之外，交接收窄也不再因它们拒绝。内置驱动照旧由执行循环守截止时间；其余驱动由宿主在截止时间过了时记下停止、取消它的 `stop`，之后交来的回答判 `Cancelled`；Work 的活跃时间照旧由回合租约停下任何驱动（[H 线设计](2026-12-h-line.md) §3.2）。
- H2 第 8 步之六，模式的解析：`permission::resolve` 取代「不指定就是 `full-access`」。请求先取调用自己的，聊天再取会话设置；默认值按调用方与驱动定（聊天里内置 `full-access`、外部 `auto-accept-edits`，Work 回合一律 `auto-accept-edits`）；新的 config 键 `maxRuntimeMode`（默认 `full-access`）是界限，显式请求高于它就拒绝（`mode_refused`），默认值降到它；profile 上限照旧收窄。驱动跑不了时回退并记 `fallback`：审阅驱动把任何轮次放在 `plan`（有显式检出的非 `plan` 聊天轮次也准入，但回退的候选只在被选中时才跑，不按「eligible_profile」自动接手），内置驱动的 `auto` 回退到 `approval-required`，`mode_unsupported` 与保存 profile 时对上限的报错删掉。交接的后继按前任实际跑的模式显式收窄、两档都不得更宽。更窄的聊天检出改为要求 `plan` 或会询问命令的模式（以前要求只读或写审批）（[H 线设计](2026-12-h-line.md) §3.2）。
- H2 第 8 步之七，删除聊天的固定检出审阅：聊天的 `plan` 轮次不再要求 Git 检出、不再钉提交，内置驱动用牢笼里的 `read`、`glob`、`grep` 读指定目录现在的样子；`Agent::pinned_review_tools`、`pinned_checkout::snapshot`（只含 `list_files`、`read_file` 的快照）与 profile 可以点名这两个工具的特例删掉，交接给审阅驱动时也不再把工具强制成这两个。Work 的研究回合与外部审阅驱动照旧读固定提交；从审阅驱动交接给聊天里的内置驱动时，后继不钉提交，聊天的交接只在后继钉了提交时才比对，Work 回合的后继仍必须钉前任的提交（[H 线设计](2026-12-h-line.md) §3.7）。`for_controlled_work` 留到第 9 步。
- H2 第 8 步之八，聊天里建的 Work 不比建它的那一轮宽：工具调用带上派发它的内置尝试的模式，`work_intake` 建 Work 时，尝试比 Work 的默认值 `auto-accept-edits` 严就冻结进规格（`plan` 的轮次建的 Work 为 `plan`，`approval-required` 的为 `approval-required`）。闸门让 `work_intake` 在 `plan` 与会询问的聊天轮次里可见、不询问之后，没有这条规则这样的轮次就能建出无人值守地改东西的 Work。第 8 步至此完成（[H 线设计](2026-12-h-line.md) §3.2）。
- H2 第 8 步补正：Work 的活跃时间用完、回合租约停下时，宿主对进程外的驱动也记下停止（与截止时间相同），之后交来的回答判 `Cancelled`、回合没有报告。之五只取消了驱动的 `stop`，不理会 `stop` 的驱动给出的回答会照常结算成回合报告；补上的测试经 `run_work` 让一个外部驱动跑完 300 ms 的活跃时间（[H 线设计](2026-12-h-line.md) §3.2）。
- H2 第 8 步评审后的修正之一：聊天里建的 Work 只有跑命令不询问的轮次（`full-access`）才能带 shell。O1 让授权含 `ExecuteShell` 的回合不问自己的 shell，冻结的模式管不住它，所以以前 `auto-accept-edits` 的聊天轮次（自己跑命令要问）能建出 shell 不问就跑的 Work；现在 `work_intake` 拒绝这样的创建，与后续修订改 shell 授权一样要经 Work 表单或 CLI（[H 线设计](2026-12-h-line.md) §3.2、§3.7）。
- H2 第 8 步评审后的修正之二：回退的候选（例如只会 `plan` 的审阅驱动接手要求改东西的轮次）也不再因会话的近期成功或 `harnessAdvisor` 的建议被选上，只在这一轮固定它或会话偏好它时才跑。以前主人固定过一次审阅者，同一检出上下一个要求改东西的轮次就会按近期成功交给它审阅，消息也披露给它。顾问只拿到不回退的候选与路由已选中的那一个；`auto` 的轮次里近期成功的自定义内置 profile 因此落到 `builtin` 默认（[H 线设计](2026-12-h-line.md) §3.7）。
- H2 第 9 步之一，Work 图的工具叶子过闸门：派发 `work_graph` 的内置尝试与它的轮次随工具调用交给图的执行器（`DispatchAttempt`，取代 `attempt_mode`），每个工具叶子先过回合尝试的 `before_effect`，审批、动作意图与回执记在回合尝试上，获准的叶子按固定的目标执行；效果不明的叶子由图挂起、交 Work 核对，回合尝试照常结算，丢下的叶子记为效果不明。以前叶子直接 `tools.execute`，回合尝试上没有它的记录。委派出的子轮次与 `for_controlled_work` 下一步再处理（[H 线设计](2026-12-h-line.md) §3.3）。
- H2 第 9 步之二，删除 `for_controlled_work` 与 `bounded_tools`（`Agent::execution_tools`）：Work 回合在任何模式下都看到授权里的全部工具（`plan` 仍只看到不会询问的），由闸门决定问什么，`approval-required` 的回合因此也能跑 `work_graph`，它的编辑步骤在回合尝试上等审批，拒绝后这一步失败、不执行。Work 的 `delegate` 委派的一步在没有闸门的子轮次里跑，第 18 步之前只在回合的模式对它子租约里的每个工具都不询问时才跑（按子租约判断：profile 的工具清单从回合里拿掉的工具，回合仍能委派出去），否则节点在问子轮次的模型之前失败；以前它与 `work_graph` 一起被藏起来（[H 线设计](2026-12-h-line.md) §3.7）。
- H2 第 9 步评审后的核对：评审说规划图的 `timeoutMs` 会让一条审批变成几条，这在今天走不到。会询问的项目编辑进不了规划图（`ToolLeaf::check` 在闸门之前拒绝不支持幂等键的 `idempotentWrite` 节点），显式步骤的图又不设节点超时；§3.3 写明了哪天它会成真、那时先改什么。另一条照旧，记为已知限度：daemon 在 Work 图的叶子等审批时重启，节点判为效果不明、请主人核对（[H 线设计](2026-12-h-line.md) §3.3、§4.7）。
- H2 第 10 步之一，进程约束的 profile：受保护列表的每一项带上它装的是什么（daemon 自己的数据、主人的凭据、shell 可读的 `~/.ssh`），列表加上 `~/.gemini`、`~/.claude`、`~/.claude.json` 与 `~/.netrc`，文件工具也拒绝它们。`Sandbox` 由这份列表生成 `sandbox-exec` 的 profile：按 R2 的顺序先拒绝、只放行落在受保护路径里的目录（带祖先目录的元数据）、再对放行目录里的受保护路径拒绝一次；shell 与 skill 脚本按项拒绝，外部 agent 只拒绝 daemon 的数据。测试在临时目录里用真的 `sandbox-exec` 跑子进程：凭据经符号链接与孙进程都读不到，`~/.ssh` 可读不可写，数据目录里放行的 worktree 能 `cd`、`git status`、读写，兄弟目录不能列出；放行目录里的受保护路径照样拒绝（去掉第二次拒绝或祖先元数据，测试就失败）。还没有调用方，下一步接入（[H 线设计](2026-12-h-line.md) §3.8）。
- H2 第 10 步之二，shell 与 skill 脚本受约束地运行：`shell` 工具、编码 Work 的 shell（放行自己在数据目录里的 worktree）与 skill 脚本（只读放行自己的包目录）都在 `sandbox-exec` 下启动，`tools::process::Program` 带着必填的约束。shell 的环境改为白名单加新的 config 键 `shellEnv`，skill 脚本照旧是空环境。daemon 启动时试跑一次 `sandbox-exec`，不能用时不注册 `shell`，skill 脚本与编码 Work 的 shell 以 `process confinement unavailable` 拒绝、效果为无（`FailedNoEffect`），不退回不受约束的执行。外部 agent 的约束（只拒绝 daemon 的数据）第 24、27 步接入。第 10 步至此完成（[H 线设计](2026-12-h-line.md) §3.8）。
- H2 第 10 步评审后的修正：受约束的进程不能再改名或删除受保护路径的祖先目录。规则按路径匹配，`mv ~/.miumiu ~/.mm` 之后 `~/.mm/config.json` 不受任何规则拦截，`~/.config` 里的 gcloud 凭据同理；profile 最后对每个祖先目录拒绝 `file-write-unlink`（只管目录本身），外部 agent 的 profile 也一样。补上编码 Work 的 shell 在 `sandbox-exec` 不可用时的测试：它在标记外部写之前就拒绝（[H 线设计](2026-12-h-line.md) §3.8）。
- H2 第 10 步第二轮评审的修正之一：数据根目录整体受保护，默认工作区是唯一的例外。原来按九个已知条目保护，列表外的文件 shell 读得到：保存设置时改名前暂存的配置（含 API key）、旧版本留下的配置备份、桌面端的日志与数据。牢笼与 `sandbox-exec` 的 profile 都按「最深的一项说了算」处理例外目录；放行的目录按名字写，换成符号链接也打不开数据目录，默认工作区本身不能改名或删除（[H 线设计](2026-12-h-line.md) §3.8）。
- H2 第 10 步第二轮评审的修正之二：MiuMiu 自己在编码 Work 的仓库与 worktree 上跑的 Git 也在 `sandbox-exec` 下运行，与 shell 同样的 profile 放行 worktree，环境只有 `PATH` 与 `HOME`。原来它不受约束，shell 在 worktree 里建一个带 clean filter 的嵌套仓库，效果之后的扫描就以 daemon 的身份执行它，读得到 `config.json` 与环境里的密钥。没有能用的 `sandbox-exec` 时编码 Work 建不起来（[H 线设计](2026-12-h-line.md) §3.8）。
- H2 第 11 步之一，待处理的审批有了入口：`GET /v1/approvals` 列出运行中尝试未答、未过期的审批与停在审批节点上、不归 Work 的图运行，每项带唯一的 `id`、回答它的根会话与来源；`miumiu approvals` 列出，`miumiu approve <id> [--for-session|--decline|--cancel]` 按来源回答（尝试的审批用 `decide` 控制，图的用 `/graph/runs/{id}/approval`，只取同意或拒绝）。以前回答一条审批要先查到尝试的键、控制修订号与动作摘要，再用 `miumiu harness control` 发（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步之二，会话的模式有了写入口：`POST /v1/sessions/{id}/harness` 改为补丁，只改给出的设置（偏好的 profile、运行模式、交互模式，`null` 清除），视图带上全部设置，`harness_changed` 随模式变化推送；`miumiu session mode <id> <mode> [--plan]` 设置模式、不动偏好，`miumiu harness prefer` 只改偏好、不动模式。以前写入口只收 `{profile}`，会话的模式只有测试能设（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步之三，审批事件与 `miumiu chat` 的就地提示：账本在提交之后广播开始与停止等待主人的审批，会话的 `/v1/events` 流与 `/chat` 流按根会话收到 `approval_requested`、`approval_resolved`，所有流都收到 `approvals_changed`（图的审批步骤经 daemon 的图操作改变时也推）；`miumiu chat` 的轮次等审批时提示 `[y]es / [s]ession / [n]o / [c]ancel` 并按回答决定，在别处回答了就不再问，输入不是终端或用 `--message` 时提示用 `miumiu approve`。以前轮次等审批时终端上什么都不显示，只能另开 `miumiu harness` 查。第 11 步至此完成（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步评审后的修正之一：会话设置的补丁只检查它给出的 profile。以前合并之后再查，偏好的驱动被 `disabledHarnesses` 停用后，`miumiu session mode` 以「不认识的 profile」失败，要先清掉偏好才能收紧模式（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步评审后的修正之二：会话设置只写给已有的聊天会话，不认识的 id 返回 404。以前打错 id 的 `miumiu session mode` 也回报成功，设置存在一个没有会话的 id 下，真正的会话照旧按原来的模式跑；清除过的会话也会重新有一行设置（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步评审后的修正之三：审批按 id 在 daemon 里回答，`POST /v1/approvals/{id}` 带 `{decision}`，回应它的结果。以前找来源、带控制修订号发 `decide`、遇到 `scope_changed` 重读重发、图的审批换成 `{approved}`，这些都写在 `DaemonClient::decide` 里，线上类型又不在 contracts，第 12 步的桌面端得再写一份；列表的视图因此不再带控制修订号与动作摘要（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步评审后的修正之四：`/chat` 的流先发已经排着的审批事件，再发轮次自己的事件与结束。以前轮次在审批刚被回答后就结束时，`approval_resolved` 可能排在 `done` 之后，客户端读到 `done` 就停，看不到它；原来的测试在两者之间等了 300 毫秒，去掉之后三次里约两次失败（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步评审后的修正之五：经 daemon 自己的 `/chat` 跑一轮要审批的会话的测试，流上收到请求、按 id 回答、收到回答，命令在回答之后才执行；以前审批的测试都直接往账本里写请求，没有一个经过轮次的闸门与 `/chat` 的审批订阅。这个测试在带桌面端依赖的调试构建里让工作线程栈溢出：跑工具调用的轮次的 future 按值移进流的 future，在 2 MiB 的栈上复制，与审批无关；`chat_handler` 现在先把它装箱（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步评审后补的测试：Work 回合的审批在账本的待处理列表里带着它的回合，列表的视图带 `work_id`，在回合自己的会话里回答。以前列表的测试只有聊天的尝试（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 11 步评审后的修正之六：`miumiu chat` 每提出一条审批，先丢掉之前打的字（终端里没读的，和读输入那一边已经读进来的），只有问题出现之后打的行才算回答。以前轮次流式输出时打的回复（例如 `yes`）留在终端里，下一条审批一出现就把它当作同意，批准一条主人还没看到的命令（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 12 步之一，主人按尝试的键对账：`POST /v1/harness/attempts/reconcile` 收 contracts 的 `ReconcileRequest`（尝试的键、`settled`/`failed`/`cancelled`、一段说明），daemon 以此刻的控制修订号发 `reconcile` 控制、actor 记为 `owner`，修订号被抢先推进时重读再发；不再待对账 404，`settled` 却没有可留下的回答 409、照旧待对账。以前对账要自己读控制修订号、手写控制命令，桌面端的原生客户端只依赖 contracts，写不出它（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 12 步之二，桌面端的审批卡片与待处理数：轮次等主人回答时，对话末尾显示审批卡片（要做什么、描述、等到几点，「同意 / 本会话内同意 / 拒绝 / 取消本轮」，图的审批步骤只有同意与拒绝），按 `/v1/approvals` 的 `id` 回答，已不再等待的回答时提示并消失；侧边栏底部的「待处理」数出所有会话的请求、点它打开有请求的对话，会话行标出个数。列表启动时读一次，之后按两条流上的审批事件增减，`approvals_changed` 与 `resync_required` 时重读。原生客户端用 contracts 的类型收发审批；新的无头测试经真的原生模块从 `/v1/events` 与 `/chat` 两条流收到请求、按 id 回答。以前桌面端看不到任何审批，只能用 CLI 回答（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 12 步之三，桌面端的模式与 harness 选择：输入框旁的「模式」写会话的运行模式（「默认」清除设置、交给各 harness 的默认，另有四档）与「计划」开关，「Harness」列出 `/v1/harness/candidates` 按会话设置给出的每个 harness（可用、改按哪一档运行、不可用的原因），写会话的偏好；路由选中的 harness 跑不了要的模式时，输入框下方说明原因。会话流以 `harness=true` 订阅，在别处改了设置也跟着变。原生客户端用 contracts 的类型收发设置与候选。以前会话的模式与偏好只能用 CLI 设，agy 与 Codex 在桌面端选不上（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 12 步之四，桌面端的对账卡片：会话最新一轮的尝试待对账时，对话末尾显示「这一轮最后怎样了？」，主人写下核对了什么、选「已完成 / 已失败 / 已取消」，按尝试的键发给 `POST /v1/harness/attempts/reconcile`；没写说明时不能发，没有回答的一轮被拒绝记为已完成时卡片留着并写明原因。卡片随会话的 harness 视图与 `harness_changed` 出现与消失。第 12 步至此完成：以前写入型的外部尝试被重启打断后，会话一直等着，桌面端看不出来，只能用 `miumiu harness control … reconcile` 手写控制命令（[H 线设计](2026-12-h-line.md) §3.9、§9）。
- H2 第 12 步评审后的修正之一：对账的入口在控制提交之后、投影失败时也回应成功。控制先记下对账、再把结果投影进轮次，以前投影失败就回 409，桌面端说「没能记下这个结果」，再试得到「已不再等待」，其实结果已经记下；现在回应它记下的阶段，投影照旧留待下次启动。新测试用一个没有 run 记录的尝试造出投影失败（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 12 步评审后的修正之二：对账卡片跟着占着会话的那个待对账尝试，不跟最新一轮。会话的 harness 视图加上 `awaiting_reconciliation`（会话里占着租约、待对账的尝试的键），桌面端读它。以前卡片读 `latest` 的阶段：主人不对账而再发一条消息，新的一轮被 `session_busy` 挡下成了 `latest`，卡片消失、重开也找不回来，会话却一直被占着。新的 daemon 测试在后来的一轮被挡之后，视图仍指向待对账的尝试，对账之后清空（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 12 步评审后的修正之三：会话的 `/v1/events` 流读不了 harness 视图时跳过这一秒、不再结束，同一个错误只记一条警告。第 12 步之后桌面端的会话流都读这个视图，视图的 `awaiting_reconciliation` 又要解开所有会话开着的租约，任一条解不出来就让桌面端停收这个会话的一切事件、直到换个会话。新的 daemon 测试放进一条解不出来的租约，流照旧，去掉之后推来这期间改的设置（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 12 步评审后补测：只有 `awaiting_reconciliation` 变了时会话流也推 `harness_changed`。在别处对账、`latest` 是之后被挡的那一轮时，它的游标不动，只有这个字段变；以前只有经 `GET` 读视图的测试，从流的比较里去掉它没有测试失败，桌面端的对账卡片却会留到重读。daemon 测试改为先订阅会话流，收到指向待对账尝试的视图之后再对账，再收到它清空、`latest` 不变的视图（[H 线设计](2026-12-h-line.md) §3.9）。
- H2 第 12 步评审后的修正之四：会话偏好的 harness 跑不了、路由改选了别的时，输入框下方说明原因与改选的 harness 按哪一档运行（停用的驱动写「已停用或不存在」）。以前说明只看选中的候选会不会回退：偏好的 Codex 登录过期或被停用，轮次改由内置 harness 按完全访问运行（主人留着「默认」，它比 Codex 的默认少问），选择器的按钮仍写着 codex，什么都不说。说明在重读候选时更新（改设置、打开会话或 harness 选择器）（[H 线设计](2026-12-h-line.md) §3.9）。
- H3 第 13 步，agent 调用入口：聊天轮次与 Work 回合都经 `SessionRuntime::run_agent_call`（`src/runtime/agent_call.rs`，`CallSession::Owned`）进入 harness，它是 `AttemptCoordinator::execute` 唯一的调用方；会话持有运行时的弱引用、不再持有 coordinator。纯重构，行为不变，由已有的经会话入口的测试固定；子会话与调用的键、父级、来源和结果随第 15、16 步加入（[H 线设计](2026-12-h-line.md) §4.1）。
- H3 第 13 步评审后的修正：会话不再持有会话之间共用的存储、上下文、话题、话题路由、run 引擎、指标与 `WorkIntake`，都经建它的 `SessionRuntime` 读，会话只由 `SessionRuntime::session_agent` 建。第 13 步之后一轮的开始（开始 run、记下开始失败、话题与指标）读会话持有的那几份，收尾、关闭轮次与聊天前缀读运行时的；生产里是同一份，测试里直接建的会话拿的是另一份 run 引擎、话题路由与空的 `WorkIntake`，没有断言看得出。运行时没了时，排队的输入在认领之前就报错、留在队列里（[H 线设计](2026-12-h-line.md) §4.1）。
- H3 第 14 步之一，启动时收尾观察决定的尝试：`restore()` 观察上次留下的未决尝试，观察得到结果的与对账一样投影进轮次、交回合主人结算并关闭轮次，在同一次启动里结束；以前它只重放投影，轮次要到下次重启才关。新测试经组合根的启动恢复（`recover_executions`，第 14 步前从组合根里提出来）重启，外部尝试的回答写进轮次，轮次与 run 以完成结束、没有待投影（[H 线设计](2026-12-h-line.md) §5.9）。
- H3 第 14 步之二，投影重试：已决定的尝试的结果没能投影进轮次时，轮次保持打开（巡检把「已决定、未投影、不属于 Work」当作在世主人），由 `ProjectionRetry` 从 30 秒起成倍等待、最长 10 分钟、最多 12 次地重试，成功后关闭轮次并经会话的事件流推 `TurnCompleted`；原轮次已撤回或重试用完，就在轮次里写「回答无法显示」的通知，run 记录写成失败，再确认投影、关闭轮次。启动重放、对账与观察的投影失败与实时收尾不了的轮次都交给它，Work 绑定的尝试仍归 Work。巡检顺带给每个未结束轮次的未终止消息补 Interrupted。以前投影失败只记日志，轮次要到下次重启才按尝试的结果关闭，撤回的轮次每次重启都重放失败。新测试覆盖重试成功、用完、撤回与 Work 绑定的尝试不被重试；先写 run 记录再确认等出入见 [H 线设计](2026-12-h-line.md) §5.9。
- H3 第 14 步评审后的修正：投影重试一直持有交给它的尝试，直到轮次关闭，不在投影确认时就放下。轮次在确认之后才关闭，关闭失败时以前没人再关它，要等下次重启；现在 `project_control` 在投影已确认时也关闭轮次，`project_reconciliation` 失败时不问投影是否还欠着就交给重试。新测试造出「已投影、已确认、轮次未关」的尝试，主人要求观察或重试都关闭它并推送结束事件（[H 线设计](2026-12-h-line.md) §5.9）。
- H3 第 14 步第二次评审后的修正之一：启动巡检不再给还欠着的投影自己的回答消息补 Interrupted。回答投影写到一半中断、启动重放又失败时，巡检补的终止与重试要写的完成终止共用一个事件 id，mmdb 判为幂等冲突，回答明明存着却永远写不完，约 85 分钟后轮次以失败结束。现在巡检把这条消息留给投影：重试写完它，放弃时先补成 Interrupted。新测试造出写到一半的回答，重启后重试写完、轮次完成；重试用完的测试确认这条消息以 Interrupted 结束（[H 线设计](2026-12-h-line.md) §5.9）。
- H3 第 14 步第二次评审后的修正之二：「回答无法显示」的通知只写第一次。它的事件 id 固定，内容却带着原因；写了通知、收尾在之后中断时，下次启动可能以另一段报错文字再次放弃，同一个 id 换内容被 mmdb 判为幂等冲突，收尾每 10 分钟失败一次，轮次永远不关。现在 `append_first` 见这个 id 已写过就跳过，run 记录仍取最后一次的原因。新测试先留下一条原因不同的通知，再撤回轮次、重启，重试放弃后轮次以失败关闭、只有一条通知（[H 线设计](2026-12-h-line.md) §5.9）。
- H3 第 14 步第二次评审后的修正之三：投影重试的 12 次跨重启累计。次数以前只在内存里，每次启动从零数，永远投影不了的结果（例如回答正文丢了）只要 daemon 重启得比 85 分钟勤，就永远不会放弃，轮次一直开着。现在账本把失败次数记在投影行里，启动重放的失败也算；投影确认遇到修订冲突时重读再删。新测试让同一个结果在六次启动里每次失败两次，第 12 次失败后轮次以失败关闭；旧格式的投影行仍能读出（[H 线设计](2026-12-h-line.md) §5.9）。
- H3 第 15 步之一，子会话与 delegate 重写：`delegate` 改为子调用（`run_agent_call` 的 `CallSession::Child`），不再建图。子 Agent 在为这次工具调用新建的子会话里跑，子会话与子 run 的 id 由父 run 与调用的键算出（`ChildCall::of`），同一个键再调用时返回已有的结局、不再跑；子会话不进会话列表、不计入 `maxSessions`，审批推到根会话；模式不宽于父尝试（要求更宽的被拒绝），能力去掉委派，工作区与父尝试相同，任务以父级对这次调用的记录为来源；存疑的子调用让父尝试待对账。聊天里 delegate 仍关闭（第 20 步），预算、取消与嵌套租约在第 16 步；没有尝试的调用方（直接调用工具、图的工具步骤）不再能用 delegate，`label` 删掉（[H 线设计](2026-12-h-line.md) §4.2）。
- H3 第 15 步之二，父调用的记录里写下子调用：内置尝试放行 `delegate` 的调用时，在记下动作意图的同一次提交里把子会话与子 run 的 id 写进动作行（`Action.child`），由工具在处理器上声明它发起 agent 调用（`ToolHandler::calls_child`），不按工具名或审批类别，Work 的 `delegate` 与 `work_graph` 不记。子调用开始之前父级就知道它是谁，第 19 步的恢复由此从待对账的父调用找到子调用（[H 线设计](2026-12-h-line.md) §4.3）。
- H3 第 15 步评审后的修正之一：同一个键的两次子调用抢着开子 run 时，输了 CAS 的那次读赢的那次的结局（还在跑就报错，按效果不明算），不再报 `CallNotStarted`。以前它被 delegate 记成 `FailedNoEffect`，赢的那次的子调用却正在跑；今天 delegate 走不到（账本不让同一个尝试记两个同 id 的动作），第 18 步重派的图节点与第 19 步的第二遍要信「没开始就是什么也没跑」。新测试在 `RunEngine` 一层：同一个子 run 开第二次得到 `None`，记录不变（[H 线设计](2026-12-h-line.md) §4.2）。
- H3 第 15 步评审后的修正之二：存疑的子尝试在根会话的视图里等主人对账，排在会话自己的尝试之前。以前视图只认租约记在本会话上的尝试，子会话又打不开，子尝试永远等着：它的租约一直占着写过的工作区，之后在那里要写的尝试都以 `workspace_busy` 被挡，子轮次也一直开着，只能从 delegate 的报错里找出子 run 手写对账请求。新的 daemon 测试经对账入口处理子尝试，子 run 与子轮次结束、工作区放开、视图换成父尝试；harness 测试在重启之后对账存疑的子调用（[H 线设计](2026-12-h-line.md) §4.7）。
- H3 第 16 步之一，嵌套租约：子调用的尝试记下发起它的父尝试（`AttemptScope.parent`，租约带一份 `Lease.parent`），派发时跳过调用链上祖先的租约：父级在等子调用，两者不会同时写，所以会写的子 Agent 能在会写的父级的工作区里跑，不再以 `workspace_busy` 失败；别的会话与存疑的兄弟子调用照旧挡住它（[H 线设计](2026-12-h-line.md) §4.5）。
- H3 第 16 步之二，本会话同意记在根会话上：子尝试的 `acceptForSession` 写在调用链最上面那个尝试的会话上，查找时也按它查（`AttemptLedger::consent_session`），所以主人在会话里给的本会话同意对它委派出的子 Agent 同样有效。以前账本不知道子尝试的父尝试，同意只在子会话里有效（[H 线设计](2026-12-h-line.md) §4.5）。
- H3 第 16 步之三，子调用的预算与回记：`delegate` 的子 Agent 只能用父轮次执行循环里剩下的额度（`AgentRunControl::child_budget`：调用次数、token 与截止时间扣掉父轮次自己与先前子调用用掉的，再与 `agents.runBudget` 取小），用完了就不派出；返回后它的调用次数与 token 计回父轮次（`charge_child`，未知就当用完），账本把它记在父尝试的动作与 `child_spend` 上，交接的后继随之继承。以前子 Agent 只受 `agents.runBudget` 约束，花费也不算进父级（[H 线设计](2026-12-h-line.md) §4.5）。
- H3 第 16 步之四，取消传递：父尝试停下时它的子调用随之停下。子调用拿父尝试停止令牌的子令牌（`CallParent.stop`，来自 `NativeAttempt.stop`），令牌取消时子轮次中止，宿主对子尝试下 `Cancel`，外部子调用收到取消；调用方不再等子调用时它也取消。子调用以 `cancelled` 交回父级，父尝试以取消结束、没有存疑的动作。以前父级停下时子 Agent 照样跑完（[H 线设计](2026-12-h-line.md) §4.5）。
- H3 第 16 步评审后的修正之一：本会话同意记在审批显示的那个根会话上。子尝试的范围带着 `run_agent_call` 用 `RuntimeStore::root_session` 算出的根会话（`AttemptScope.root_session`），`Decide` 与闸门都按它记、按它查，账本的 `consent_session` 删除。以前账本沿父尝试链另找一个根，没有父尝试的子调用（第 18 步的图节点会是这样）的请求显示在根会话，同意却记在子会话上，根会话之后照样再问；每次询问还要读出各层祖先的尝试记录（[H 线设计](2026-12-h-line.md) §4.5）。
- H3 第 16 步评审后的修正之二：子调用的调用次数上限少一次，留给父轮次收尾（偏离设计的「上限是父级的剩余额度」，待主人确认）。以前子调用拿到父级剩下的全部调用次数，用完时即使完成了，父级下一步也被拒绝，聊天轮次以 `model iteration budget exhausted` 失败，子调用的回答留在打不开的子会话里；现在父级总能交回子调用的结果，只剩收尾那一次时 delegate 不派出。token 与截止时间不留预留：收尾要多少在派出时算不出（[H 线设计](2026-12-h-line.md) §4.5）。
- H3 第 17 步，清除与过期的级联：子会话随发起它的会话结束。清除预览与过期的阻碍包括每个子会话的（存疑的子调用的轮次一直开着，MMDB 不结束有未结束轮次的会话），执行时先结束子会话、最后结束会话本身，子会话的 run 记录与账本副本一并删除；中途停下时会话仍在、预览不变，再确认一次就接着做，过期跳过已结束的子会话，会话的位置变了时子会话也不动。以前清除或过期只结束会话本身，子会话的原文与副本一直留着（[H 线设计](2026-12-h-line.md) §4.2）。
- H3 第 17 步评审后的修正：账本里几个会话共用的回答正文随最后一个清除的会话删除。以前尝试记录在忘记之后仍算作引用，父会话与子调用回答一字不差时，级联清除之后这份正文仍在，先后清除的两个会话也一样；现在忘记一个会话先记下标记，已忘记的会话不再保住正文，与清除的先后无关（[H 线设计](2026-12-h-line.md) §4.2）。
- H3 第 18 步之一，不归 Work 的图里的 Agent 节点改走子调用：节点以图的 run 为父、以执行 id 为键发起子调用，在图的会话之下的子会话里跑，任务以图对这次调用的记录为来源，模式不宽于 `auto-accept-edits`，图被取消或节点超时时随之取消；节点开始时在执行记录里记下子调用（`NodeExecution.child`）。子调用失败时节点失败、不再判效果不明，存疑时节点效果不明。以前节点在图的会话里另开一轮子轮次（[H 线设计](2026-12-h-line.md) §4.4）。
- H3 第 18 步之二，Work 委派的一步改走子调用：它是驱动这个图的回合尝试的子调用，在 Work 会话之下的子会话里跑，模式不宽于回合，跑在图的租约下（`ExecutionHandle::for_node_call` 换成子 run 的身份），模型调用照常算进 Work 的预算；会询问的工具在这一步自己的尝试上等主人审批（在 Work 会话里回答），授权里的 shell 照样不问。图的主人记下驱动它的回合尝试与模式（`WorkGraphOwner.round`），后来的回合续跑时换成新回合的尝试、模式取较窄的。以前这一步在 Work 会话里另开不经闸门的子轮次，所以会询问的回合不能委派会写的一步；`run_durable_subagent_turn` 与 `begin_work_child` 删除。已知限度（第 19 步前）：存疑的一步的子尝试占着 worktree，只回答 Work 的问题时下一个回合以 `workspace_busy` 失败，要再对账子尝试（[H 线设计](2026-12-h-line.md) §4.4）。
- H3 第 18 步评审后的修正之一：Work 委派的一步随回合尝试停下。子调用的停止令牌改为回合尝试的（与 delegate 相同），主人取消回合尝试或暂停 Work 时子尝试以取消结束、审批作废，回合不再被占着。以前它接引擎给节点执行的令牌，而回合停下时引擎仍在等工具调用、不丢下它，等审批的子尝试最多等到审批过期（至多 24 小时），主人之后同意的话还会在回合取消之后写（[H 线设计](2026-12-h-line.md) §4.4）。
- H3 第 18 步评审后的修正之二：图的 Agent 节点的子调用在完成过效果之后失败、被取消或被打断时，节点判效果不明，图挂起等主人核对，Work 照旧问「这一步有没有发生」。子调用的结局带上它的尝试完成过的效果数（`AgentCallOutcome.completed_effects`，沿交接的前任求和）。以前这样的节点按没有效果失败，图的效果回执记为未提交，Work 不问主人，回合多半再委派一次，不幂等的效果跑两遍；非 Work 的图把跑过的调用记成「派发之前被拒」（[H 线设计](2026-12-h-line.md) §4.4）。
- H3 第 19 步之一，恢复的第二遍（父尝试）：只因发起的子调用而待对账的尝试，子调用已经结束或根本没开始时，启动恢复不再留给主人核对。组合根在账本自己的恢复之后看每个子调用（子 run 没有尝试或唯一的尝试没开始算没有效果，已决定的按结局，其余存疑），都不存疑时把子调用的花费记到父尝试、把结果写进父轮次（没开始的记为没有效果，结束的是 delegate 会交回的回答与 id），再以 actor `recovery` 自动对账，父尝试以 Interrupted 结束、轮次随之关闭；子调用存疑的父尝试照旧等主人，主人核对子调用之后下次启动时跟着结束。以前这样的父尝试一律等主人对账（[H 线设计](2026-12-h-line.md) §4.7）。
- H3 第 19 步之二，恢复的第二遍（图节点）：重启时跑着的写节点不再一律判效果不明、等主人核对。Agent 节点按它的子调用结束（完成取回答，没开始或没完成过效果的失败，存疑的照旧效果不明）；Work 图的工具叶子若驱动它的回合尝试上没有它的意图（例如它在等主人审批），就没过闸门，以没有效果失败，图随之失败。回合尝试的外层 `work_graph` 调用照旧由主人对账（[H 线设计](2026-12-h-line.md) §4.7）。
- H3 第 19 步评审后的修正之一：主人对账过的子调用不再被第二遍当作没开始。进程外的子调用在驱动受理之前被重启打断时，账本把它交给主人对账，同时在报告里标 `not_started`；主人对账之后标记还在，第二遍就把它读成没开始：父轮次把这次调用记成没有效果、花费记零，与主人的说明和同一个键再调用读到的 `failed` 相悖。现在 `not_started` 只在没有对账说明时作数（`AttemptReport::never_started`），第二遍与尝试的花费都按它，父轮次得到对账的结局，花费为未知（[H 线设计](2026-12-h-line.md) §4.7）。
- H3 第 19 步评审后的修正之二：Work 图的写叶子在等审批时重启的已知问题重新列回。第 19 步只了结了图这一层（叶子以没有效果失败、图失败），回合尝试的外层 `work_graph` 调用仍等主人对账，对账之后 Work 照旧停在 `UnknownEffects`，没有可回答的问题，第 19 步却把这条已知问题删了。测试补上恢复与重试都清不掉 `UnknownEffects` 的断言；设计 §3.3 与 §4.7 改正两处与代码不符的说法：重启之后 Work 并不会请主人核对这一步，改规格也清不掉 `UnknownEffects`（[H 线设计](2026-12-h-line.md) §3.3、§4.7）。
- H3 第 20 步之一，对账卡片一张只对一个尝试：视图换成另一个待对账的尝试时（子 Agent 对过之后轮到发起它的那一轮），卡片换成新的一张、说明框清空，对账发卡片自己的键。以前卡片在键换键时不重建，为子 Agent 写的说明留在父级的输入框里，再按一次就成了对父级的核对；新的桌面端测试对改动前的卡片失败（[H 线设计](2026-12-h-line.md) §4.7）。
- H3 第 20 步之二，对账卡片写明它对的是子调用：会话的 harness 视图的 `awaiting_reconciliation` 改为 `{ key, child }`，委派的子 Agent 的尝试 `child` 为真，卡片标题换成「委派的子 Agent 最后怎样了？」，说明这只是对子 Agent 的核对、委派它的那一轮可能随后再问。以前子尝试与父尝试的卡片都问「这一轮最后怎样了？」，主人分不出核对的是哪一个。Work 的回答不代替对委派一步的子尝试的核对，照旧分开（理由见设计），列进已知问题（[H 线设计](2026-12-h-line.md) §4.7）。
- H3 第 20 步之三，聊天里重新开放 delegate：内置执行循环不再从没有执行租约的尝试里拿掉 `delegate`，聊天轮次（profile 授予 `orchestration/delegate` 时）能把一件事交给子 Agent，子 Agent 去掉委派的特性，不能再委派。子调用的恢复、预算、取消、清除与对账卡片在第 15 到 19 步与本步之前两条里已经就位。新的 daemon 测试经组合根装配的运行时跑一轮聊天，模型调用组合根注册的 `delegate`，子 Agent 在子会话里按委派说明跑、看不到 `delegate`，这一轮拿到它的回答（[H 线设计](2026-12-h-line.md) §4.4）。
- H3 第 20 步评审后的修正：会话里 delegate 调用那一行写出它的任务。以前工具摘要读第 15 步删掉的 `label`，总写「Delegated task」，桌面端运行时的那一行只写「delegate」，委派两次之后重启，主人分不出对账卡片问的是哪一个子 Agent。现在摘要取 `task`（截到 64 个字符），运行时的那一行也写它；设计 §4.7 说卡片不必写任务的理由由此成立（[H 线设计](2026-12-h-line.md) §4.7）。
- H3 第 21 步之一，不归 Work 的图的每次节点执行在图的会话里自成一轮：节点的调用开轮次、结果关轮次，图被取消或节点超时丢下的执行以 Interrupted 关闭、调用记为效果不明，被重启打断的由启动巡检关闭，图续跑时节点在新的轮次里跑。以前图的记录接在调用它的那一轮（`invoking_run_id`）里，没有它就写不进去，发起的轮次关了图就被取消（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 21 步之二，删除 `invoking_run_id`：图运行、建图请求与节点执行请求里的这个字段，以及恢复时「调用它的轮次已关闭就取消图」，都随 delegate 图删掉；旧记录里的这个键读取时被忽略（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 21 步之三，图运行时的启动条件去掉 `orchestration/delegate`：`delegate` 自己发起子调用，组合根只为 Work 的图与 MCP 启动 `GraphEngine`。三个 bundle 的行为不变（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 21 步评审后的修正之一：直接工具调用不再认领节点执行的轮次。两者的轮次都是工具的种类，以前 `operationId` 撞上不归 Work 的图的一次节点执行时，跑着的节点被关成 Interrupted、结束的节点被读成未配对的调用；现在只有没有父 run 的工具轮次算操作自己的，撞上节点执行返回 409、节点的轮次不动（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 21 步评审后的修正之二：节点执行在开轮次途中被丢下（图被取消、节点超时）不再留下开着的轮次。开轮次的写入在阻塞线程上，丢下执行时它照样落下，以前却还没有关它的守卫，轮次开到下次启动、挡住会话的清除与过期；现在开轮次在自己的任务上跑完，开出的轮次随即以 Interrupted 关闭（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 22 步，分叉逐轮复制：分叉按轮次复制源会话，一轮复制完、关闭之后才开下一轮，分叉的会话里任何时候最多一个未结束的轮次，第 23 步的「每会话一个打开轮次」对分叉由此成立。以前它先打开所有轮次、复制完才统一关闭。源会话里夹在一轮记录之间的回执与轮次关闭后才写下的步输入不打断这一轮，各归各的轮次；照设计字面「遇到下一轮的记录就关上一轮」会让这两种分叉失败，所以先按轮次分组再复制（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 22 步评审后的修正：分叉保留外部 harness 回答的文字。回答投影只把回答写成 assistant 消息的片段，分叉以前不复制片段，由 Codex 等外部 harness 回答的一轮分叉之后看起来没有回答，模型窗口里却有；现在片段随消息复制，按复制的先后重新编号（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 23 步之一，会话的队列在会话有未结束的轮次时不认领输入：等对账或等投影重试的一轮开着时，新消息留在队列里等，不开始 run，那一轮关闭（对账、重试写进去）之后自己开始，等的时候撤回立即结束。以前上一轮待对账时新消息被记下、随即因 `session_busy` 失败；上一轮只等投影重试时新消息照常开始（评审后改正：这一行原先说两种都失败，见下面的已知问题）（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 23 步之二，每会话一个打开轮次：MMDB 的 `Open` 遇到同一会话里别的 run 的未结束轮次返回 `TurnViolation::SessionBusy { open_run }`，`Once` 与已提交事件的精确重试不受影响，格式不变；会话忙时直接调用工具的 API 返回 409，调用不写入、工具不执行，那一轮结束后用同一个 `operationId` 重发照常执行。开轮次的各处逐个核对过：聊天、子调用、Work 回合与分叉在生产里已按会话串行；不归 Work 的图的节点执行会撞上会话里的别的轮次，今天没有生产者，留给以后（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 23 步评审后的修正之一：直接调用工具的一轮不再挡住会话直到重启。请求在执行中被丢下（客户端断开）或结果写不进去时，这一轮以前一直开着，会话里之后的消息都在队列里等，重试关掉它也叫不醒已经在等的消息；现在这一轮随即自己以 Interrupted 关闭（调用效果不明），在调用之外关闭时告诉会话，等着的消息随即开始（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 23 步评审后的修正之二：Work 的下一个回合不再因上一个回合的轮次还开着而失败。回合的结果在核对、观察或重试之后才定下时，回合先结算、轮次后关闭，调度器可能抢在关闭之前开下一个回合，撞上忙的会话，Work 进入待恢复；现在调度器在会话还开着轮次时不派发，先关闭已结束的那一轮（[H 线设计](2026-12-h-line.md) §4.6）。
- H3 第 23 步评审后的修正之三：等着的消息不再占 daemon 的并发名额。以前 `/chat` 受理时就取 20 个名额之一、持有到这条消息结束，在待对账的会话里等的消息一直占着，20 条就让所有会话的 `/chat` 返回 503；现在名额由会话的队列在轮次开始之前取、结束时放回，等着的消息不占，名额用完时轮到的消息等名额，`/chat` 不再因此返回 503（[H 线设计](2026-12-h-line.md) §4.6）。
- H4 第 24 步，ACP 骨架：config 的 `acpAgents` 每个条目注册一个以 Agent Client Protocol 驱动的 harness（`agent-client-protocol` =5.9.0、`process-wrap` 11.1.0）。每个尝试一个进程，在只拒绝数据根目录的 `sandbox-exec` profile 下、只带它要的环境运行，连接结束后 3 秒内不退出就连同它起的子进程一起杀掉；`initialize`、新建或加载会话（加载时重放的历史不进回答）、计划模式、prompt，回答写进轮次，文字边生成边显示。现在只在 agent 的计划模式下运行，它请求的权限一律拒绝，离开计划模式的尝试待对账；不用于 Work（[H 线设计](2026-12-h-line.md) §5 第 24 步的出入）。
- H4 第 24 步评审后的修正之一：只以配置选项提供模式的 agent，自己离开计划模式时同样被取消、尝试待对账。这种 agent 以 `config_option_update` 报告模式变化，以前只看 `current_mode_update`，它切到 `auto` 改了文件、照常结束，尝试仍以回答结束（[H 线设计](2026-12-h-line.md) §5.13）。
- H4 第 24 步评审后的修正之二：agent 拒绝加载的会话（例如被 `agy conversations clean` 清掉）不再让之后公开历史的轮次一直失败。以前这样的一轮以未开始失败，不替换上一次成功的尝试，下一轮又拿同一个会话去加载，直到有一轮不公开历史；现在同一个尝试改开新会话，回答绑定到新会话，之后的轮次续用它，披露包本来就带着历史（[H 线设计](2026-12-h-line.md) §5.13）。
- H4 第 25 步，ACP 的权限与生命周期：尝试按 D1 的表在 agent 对应的会话模式下运行，agent 请求的每个权限按尝试的模式放行、拒绝一次或进审批队列（工作区包含检查、按 tool call 合并、本会话同意、取消时回答 `Cancelled`），只回答「允许一次」；agent 的工具调用与上下文大小记在尝试上；自行变宽的尝试在同一次写入里待对账并标为可能写过；重启时计划模式的 ACP 尝试结束为中断。真实验收只做了计划模式那一轮，agy 随后失去登录，工作区外编辑与取消的验收待补（[H 线设计](2026-12-h-line.md) §5.14）。
- H4 第 25 步之二：研究 Work 可以交给 ACP agent，回合总在计划模式下读 Work 指定的 Git 检出，回答在路由固定的提交上结算成回合报告（[H 线设计](2026-12-h-line.md) §5.14）。
- H4 第 25 步评审后的修正之一：ACP agent 请求的操作只要路径落在受保护目录（数据目录、`~/.ssh`、`~/.aws` 等），不论哪种、什么模式一律拒绝。以前只对读这样判，`full-access` 下删 `~/.ssh` 里的私钥、改 `~/.aws/credentials` 不问就放行，而 agent 的进程约束只挡数据目录；有解析不了的路径时，本该放行的现在改为询问（[H 线设计](2026-12-h-line.md) §5.14）。
- H4 第 25 步评审后的修正之二：ACP agent 的请求没说它做什么时（没有输入，读与文件改动也没有路径），主人的本会话同意只算这一次。以前它的对象只剩工作区与标题，agent 若对每条命令都发同一个「Run command」，同意一次 `ls` 就放行之后的任何命令（[H 线设计](2026-12-h-line.md) §5.14）。
- H4 第 25 步评审后的修正之三：调用的特性缺 `process/shell` 或 `network/web` 时（例如 minimal bundle），ACP agent 最高在 `auto-accept-edits` 下运行，尝试记下回退。以前会话设成 `auto` 或 `full-access`，agy 在它的 `auto` 模式下不问就跑命令、联网，判定里「缺特性就拒绝」根本不会被问到（[H 线设计](2026-12-h-line.md) §3.2、§5.14）。
- H4 第 25 步评审后的修正之四：比会话根目录更窄的聊天检出不再准入 `auto` 的 ACP agent。准入以前只排除 `full-access`（内置驱动在 `auto` 以下都先问命令），agy 在 `auto` 下却不问就改文件、跑命令，可以越出那个检出（[H 线设计](2026-12-h-line.md) §5.14）。
- H4 第 25 步评审后的修正之五：从会改东西的模式下的 ACP agent 交接时，交接记录写明前任的效果未知，并列出主人放行过的请求与 agent 报告的、可能改了东西的工具调用。以前这样的尝试没有宿主确认的效果，记录里两张表都是空的，后继读到的是前任什么也没做，可能重做或推翻它看不见的编辑（[H 线设计](2026-12-h-line.md) §5.14）。
- H4 第 25 步评审后的修正之六：功能文档写明研究 Work 在 agy 上目前用不了。第 25 步之二只说研究 Work 可以交给 ACP agent，没有说验收看到的限度：agy 的 `plan` 模式先交计划、等确认，交不出回合报告（[H 线设计](2026-12-h-line.md) §5.14）。
- H4 第 25 步评审后：第 25 步的真实验收仍未完成，列入已知问题，并写明补做时要记下什么；功能文档写明权限的回答只对照脚本化的 agent 测过（[H 线设计](2026-12-h-line.md) §5.14、§8）。
- H4b 第 26 步，Codex 协议层：`codex app-server` 稳定 v2 协议里驱动要用的消息手写成类型（`src/harness/drivers/codex/protocol.rs`），一行先按键分出请求、通知与回应，再按方法名分派，未知的方法、枚举值与字段都不打断解析，读不了的请求照样能拒绝。夹具是 Codex 生成的稳定 schema 的一部分与一次真实的 app-server 对话，驱动发出的每条消息只许用稳定定义列出的键。§3.6 的表对照 T3 核对过，`plan` 与 `full-access` 两行改为写明审阅者 `user`。驱动要到第 27 步才用它；本机的 Codex 已自更新到 0.179.0，夹具按它生成（[H 线设计](2026-12-h-line.md) §3.6、§6.8）。
- H4b 第 26 步评审后的修正之一：解出的 Codex 回合带上 `itemsView`，说明它的 `items` 载入了多少。`turn/start` 的回执与 `turn/completed` 一项也不带，`thread/turns/list` 默认只给摘要；以前解出来的完成回合分不出是没载入还是没有回答，第 27 步恢复时会把有回答的回合当作没有回答。恢复改为只从载入全部项的回合取回答（[H 线设计](2026-12-h-line.md) §6.5、§6.8）。
- H4b 第 26 步评审后的修正之二：Codex 的命令审批解出 `kind`（运行命令、写进正在运行的命令的 stdin）与网络上下文（要访问的主机与协议）。以前只解出命令与目录，同意运行一次 `npm install` 之后，同一条命令的 stdin 输入与访问某个主机的请求解出来一模一样，第 27 步的会话授权会不问就放行它们；`kind` 或协议认不出时只算一次同意，读不了时拒绝请求（[H 线设计](2026-12-h-line.md) §6.4、§6.8）。
- H4b 第 26 步评审后的修正之三：解出 Codex 的 `item/started` 与 `fileChange` 项（改动的路径与种类）。文件改动审批本身只带 item id，以前项是 `Unknown`、开始的通知也不解，第 27 步的审批卡片说不出要改哪些文件，会话授权也没有可依据的对象；现在驱动可以按 item id 记下改动，等审批来时用。项先于审批到来是读上游源码得出的，第 27 步的真实验收核实（[H 线设计](2026-12-h-line.md) §6.4、§6.7、§6.8）。
- H4b 第 26 步评审后的修正之四：Codex 的版本下限由 0.178.0 提到 0.179.0。夹具与实测只用过本机自更新后的 0.179.0，丢了回执时找回回合要靠 `clientUserMessageId` 回到用户消息的 `clientId`，这只在 0.179.0 上看到；对照上游两个 tag 的 schema，驱动用到的定义只差一段说明。主人 2026-12-25 确认采用 0.179.0（[H 线设计](2026-12-h-line.md) §6.1、§6.8、§11）。
- H4b 第 26 步评审后的修正之五：Codex 同一个 item 之后的命令审批（带 `approvalId`：在沙箱外重跑失败的命令、子命令、写 stdin）只算一次同意。在沙箱外重跑与第一次运行的命令、目录、`kind` 都一样，修正之二的会话授权对象分不出它，主人对 `npm install` 的本会话同意会不问就放行它在沙箱外的重跑；网络审批不带命令与目录，对象改为主机与协议（[H 线设计](2026-12-h-line.md) §6.4、§6.8）。
- H4b 第 27 步之一，可观察的重启一行（R11）：进程外、可观察的尝试重启后观察不到结果时，按派发时的重启策略结束：计划模式下跑的结束为中断、轮次在这次启动里关闭，可能写过的照旧待主人对账。以前一律待对账，计划模式的审阅尝试也要主人核对（[H 线设计](2026-12-h-line.md) §5.8、§6.9）。
- H4b 第 27 步之二，Codex 驱动重写：只说 `codex app-server` 的稳定协议，要求 Codex 0.179.0 或更新（探针按可执行文件问一次版本），用主人的 `~/.codex`，进程在外部 agent 的沙箱下运行。每一轮按模式带上审批策略、审阅者与沙箱；Codex 问的命令、文件改动与权限按进程外 agent 的判定回答或交给主人，会话内的同意由 MiuMiu 持有；MCP 的提问与要输入的请求得到类型正确的婉拒。调用的特性没有 `process/shell` 时 Codex 不可用。线程打开后就记下绑定，回执丢了重启后也能用 `clientUserMessageId` 从线程里找回回合（[H 线设计](2026-12-h-line.md) §6、§6.9）。
- H4b 第 27 步之三，外部驱动的开关：config 的 `codexAppServer` 打开 Codex（可写 `command`），没有这一项 Codex 不参加路由；`claudeCode.enabled: false` 关掉 Claude Code，默认照旧开着。`disabledHarnesses` 不再读：写了名字就在加载配置时报错并指明替代写法，空列表照常加载、启动时记一条警告（[H 线设计](2026-12-h-line.md) §5.11、§6.9）。
- H4b 第 27 步之四，真实验收（主人的 Codex 0.179.0、独立数据根，一个计划模式的回合，之后用 Codex 的 `thread/delete` 删掉这次建的唯一一个线程）：探针、受理、回合与结算走通，`thread/tokenUsage/updated` 的 `last` 是一次模型调用、本回合用量是它们之和（已核实），`clientUserMessageId` 回到用户消息的 `clientId`。但 Codex 的命令沙箱在 D2 的 `sandbox-exec` 里起不来，回合里的命令都被拒绝；计划模式的 Codex 还调用了主人的 MCP 工具。第 27 步因此不算完成（[H 线设计](2026-12-h-line.md) §6.9、§11）。
- H4b 第 27b 步之一，计划模式的 Codex 线程关掉 MCP（主人 2026-12-25 的决定）：打开线程前用 Codex 自己的 `config/read` 读出主人配置的 MCP server，`thread/start` 与 `thread/resume` 的 `config` 覆盖按名字关掉它们，连同插件与连接器带的；打开后列出线程的 server，有一个没关掉就不开始这一轮。覆盖的写法先在独立的 Codex 环境里实测过：空的 `mcp_servers` 关不掉任何东西，插件的 server 只随插件一起关。其余模式照旧用主人的 MCP server，按可能改过东西对待（[H 线设计](2026-12-h-line.md) §0.4、§6.10）。
- H4b 第 27b 步之二，Codex 不再包在 MiuMiu 的 `sandbox-exec` 里（主人 2026-12-25 的决定）：Codex 自己的命令沙箱嵌套不进去，第 27 步里它在 `full-access` 以外跑不了任何命令。现在 Codex 进程照旧是自己的进程组、只拿到它要的环境，但只由每个回合按模式的 `sandboxPolicy` 约束；主人知情接受 Codex 读得到数据根目录（`config.json` 的密钥、daemon 的能力文件）；由此也能调控制 API，`full-access` 下命令还写得到，计划模式以外 Codex 不问就调用的主人 MCP 工具（同样不在任何沙箱里）也写得到，这几项主人没有确认过（见第 27b 步评审后的修正之二）。agy 仍在 `sandbox-exec` 之下。没有能用的 `sandbox-exec` 时 Codex 照常可用（[H 线设计](2026-12-h-line.md) §0.4、§1.9、§3.8、§6.10、§9）。
- H4b 第 27b 步之三，重做 Codex 的真实验收（主人的 Codex 0.179.0、独立数据根）：计划模式的一轮用 shell 命令读出了文件（命令在 Codex 自己的只读沙箱里照常跑），没有调用任何 MCP 工具；`auto-accept-edits` 的一轮里工作区内的编辑不问就写了，工作区外的编辑进了 MiuMiu 的审批队列、拒绝后没有写；`thread/tokenUsage/updated` 的用量照旧是各次 `last` 之和。之后用 Codex 的 `thread/delete` 删掉这两轮建的两个线程。真实的命令与权限审批、重启后的读回与中断仍没有观察到。第 27 步由此完成，版本下限 0.179.0 经主人确认（[H 线设计](2026-12-h-line.md) §6.10、§8、§11）。
- H4b 第 27b 步评审后的修正之一：计划模式的 Codex 线程打开后，覆盖按名字关掉的每个 MCP server 都要在 `mcpServerStatus/list` 里列为关着。以前只拒绝列出来却开着的，空的或缺了几个的列表照样开始这一轮，漏掉的 server 可以不问就被调用、重启时这一轮却按只读算。第 27b 步验收那一轮因此只证明了列出的 server 没有开着的，设计里的推断已更正；更严的核对还没在真实的 Codex 上跑过，不成立时计划尝试以没开始结束（[H 线设计](2026-12-h-line.md) §6.10、§9）。
- H4b 第 27b 步评审后的修正之二：文档把 Codex 的写与调控制 API 记成了主人知情接受的代价，但 O5 记下的只有读得到数据根目录。设计 §0.4、§6.10、§9、§11 与功能文档改为只把读记为已接受，写与调控制 API 列为待主人决定的第 9 条；代码不变（[H 线设计](2026-12-h-line.md) §0.4、§9、§11）。
- H4b 第 27b 步之后，主人 2026-12-25 确认接受第 9 条（甲）：Codex 在 MiuMiu 的沙箱之外，计划模式以外经主人 MCP server、`full-access` 下经它自己的命令写得到数据根目录，读得到能力文件就能调控制 API；计划模式以外照旧保留主人的 MCP server。O5 与功能文档已改成一致，代码不变（[H 线设计](2026-12-h-line.md) §0.4、§11）。
- H5 第 28 步之一，Agent 节点的完整校验：任务不超过 32 KiB（按字节）；节点声明会写，要求计划模式的节点也可以声明只读；选择里的 harness 只查写法（与保存 profile、`acpAgents` 的 id 共用 contracts 的 `harness::is_profile_id`），有没有在执行时查。Work 委派的任务超过 32 KiB 时 `delegate` 以没有效果失败、回合照常结算，以前建图的校验错误被当作效果不明，回合待对账（[H 线设计](2026-12-h-line.md) §7.2）。
- H5 第 28 步之二，Agent 节点在执行时被拒的码：指名的 harness 不存在时节点以 `unknown_harness` 失败，要求的模式高于界限时以 `mode_refused` 失败，以前两者都是 `child_failed`，图的失败边分不出来。路由什么都不跑时，所有候选因同一个原因被拒就以那个原因作决定的原因，不固定 harness 的轮次被模式上限挡下时报错因此写 `mode_refused`，不再只是 `no_eligible_profile`（[H 线设计](2026-12-h-line.md) §7.2）。
- H5 第 28 步评审后的修正：Work 图里声明只读的 agent 节点判效果不明时（子调用失败前完成过效果），主人回答 Work 的问题以前因这一步没有效果回执被一律拒绝，Work 只能取消；现在回答照样关闭这一步、图失败，只是没有回执要定。今天没有生产者写这种节点（[H 线设计](2026-12-h-line.md) §7.2）。
- H4 第 25b 步，补做第 25 步的真实验收（主人的 agy 1.6.4、独立数据根，三个 `auto-accept-edits` 回合）：第 25 步要的那一轮（工作区内外各一处编辑）没有照原样成立：agy 的 `default` 模式对临时目录下的这两处编辑都没有请求权限，工作区外的那个文件不经 MiuMiu 就写了，列入已知问题、待主人决定。之后把工作区外的目标改到家目录重跑的一轮里，那处编辑进了 MiuMiu 的审批队列、拒绝后没有写（这一轮工作区里的编辑没有跑）；取消一轮时，等着的命令请求先被回答「已取消」，尝试结束为已取消。真实的请求没有一个被放行过。agy 只提供「允许一次」「拒绝一次」，请求本身带全工具调用，真实的请求做成了测试夹具，驱动不用改。agy 报告的 token 用量还没有记下。之后用 `agy conversations clean` 按 id 删掉这三轮与 2026-12-18 探针留下的五个对话。第 25 步照簿记关闭（[H 线设计](2026-12-h-line.md) §5.15、§8、§11）。
- H4 第 25b 步评审后的修正之一：第 25b 步的记录把验收写成了成立、第 25 步「由此完成」，但第 25 步要的那一轮里工作区外的编辑没请求权限就写了，进审批队列的是之后改到家目录重跑的第三个回合，真实的请求也没有一个被放行过。设计 §5.15 按回合实际的先后重写（编辑、取消、改到家目录的编辑），§5.15 的结论、§8、功能文档与上一条改为验收没有照原样成立、第 25 步照簿记关闭（没成立的部分是 §11 第 10 条，待主人决定）；代码不变（[H 线设计](2026-12-h-line.md) §5.15、§8）。
- H4 第 25b 步评审后的修正之二：文档把 agy 不问的编辑写成了「`$TMPDIR` 下的编辑不问」，但验收只看到三处：工作区里与工作区上一级目录里的编辑（都在 `$TMPDIR` 下）没问，家目录里的问了，只看临时目录还是看工作区附近的目录都说得通。设计 §0.3、§3.5、§5.15、§8、§9、§11 第 10 条、功能文档与已知问题改为写明这三次观察，`$TMPDIR` 这条规则标为推断，并写明没有观察到的（工作区不在临时目录下时工作区里与旁边的编辑，`approval-required` 下的 agy）；§11 第 10 条另记下桌面端两种模式的提示对 agy 不成立，文案等主人决定；代码不变（[H 线设计](2026-12-h-line.md) §5.15、§11）。
- H4 第 25b 步评审后的修正之三：§11 第 10 条的选项漏了在已经包住 agy 的 `sandbox-exec` 里按模式限写：今天的 profile 只拒绝数据根目录，agy 写得到别处，`auto-accept-edits` 的包含全靠它自己来问。补上为（戊）：`approval-required` 与 `auto-accept-edits` 的尝试只放行工作区、`~/.gemini` 与临时目录的写；代价是主人放行的工作区外编辑与命令的写在系统层面失败，agy 还要写哪里要先实测，放行整个 `$TMPDIR` 就挡不住第 25b 步那种编辑，`approval-required` 下工作区里的编辑仍然不问；代码不变（[H 线设计](2026-12-h-line.md) §11）。
- H4 第 25b 步评审后的修正之四：agy 的夹具测试只发出了 16 行里的一部分（请求前的 `pending`、回答后的 `in_progress`→`failed` 与取消回合的回应都没有发出），拒绝家目录里的编辑之后还断言这一轮有回答，与验收里 agy 不给回答就结束、尝试失败相反。现在一个测试把每一行按驱动读它的 SDK 类型解出；请求前后的报告随请求发出；拒绝之后，脚本化的 agent 照验收的记录不给回答就结束，断言尝试以「the agent ended its turn without an answer」失败。夹具里没有第三个回合空的 `end_turn` 与 `touch` 失败的报告，完整的记录已随临时目录删掉，设计里写明夹具是一部分（[H 线设计](2026-12-h-line.md) §5.15）。
- H4 第 25b 步评审后的修正之五：拒绝 agy 的一个请求之后它不给回答就结束，这一轮以「the agent ended its turn without an answer」失败，看不出是主人的拒绝结束了它，`miumiu approve --decline` 的说明还写着这一轮接着做。现在这一轮里有请求被拒绝过（主人拒绝、审批过期或按模式拒绝）时，回答为空的失败原因写明「after one of its requests was refused」；`--decline` 的说明加上外部 agent 可能就此结束这一轮（agy 就是这样）。尝试照旧以失败结束（[H 线设计](2026-12-h-line.md) §5.7、§5.15）。
- H 线完成（2026-12-25，第 29 步）：[H 线设计](2026-12-h-line.md) §8 的第 1 到 28 步都已提交，连同补做的 25b 与 27b；各步的做法、与设计的出入和评审后的修正见上面的条目与设计各节。
  - H1 驱动接口（第 1 到 6 步，不改格式）：git checkout broker 移到 `tools/pinned_checkout.rs`；harness 与 Work 只经 harness 定义的 `RoundGuards`、`Rounds`、`RoundOwner` 相连，`src/harness` 里没有 `feature-work`、不引用 `crate::work`（`tools/verify-architecture.sh` 每次运行都查）；驱动实现 `HarnessDriver`，coordinator、路由、交接与账本按驱动声明的 `DriverTraits` 对待它，不按名字分支；所有驱动走同一个事件泵、`settle` 与 `project`；探针按可执行文件记下握手的结果，Codex 的 profile 修订不再随版本变；`AgentLoop`、`LoopTurn` 删除。
  - H2 权限模型（第 7 到 12 步）：四档运行模式与 `plan`/`default` 交互模式取代 `read_only`、`approve_writes`；`permission::resolve` 定默认（聊天里内置 harness 为 `full-access`，外部 agent 与 Work 回合为 `auto-accept-edits`），`maxRuntimeMode` 是上限；内置驱动按工具的审批类别过闸门，Work 图的工具叶子也过，授权含 `ExecuteShell` 的 Work 的 shell 不再逐条问（O1）；审批的回答有 `accept`、`acceptForSession`、`decline`、`cancel`，聊天里 15 分钟过期，Work 回合至多 24 小时；硬预算只算 token 与调用次数；数据根目录整体受保护，shell（含编码 Work 的 shell 与 MiuMiu 在 worktree 上跑的 Git）与 skill 脚本在 `sandbox-exec` 下运行，`~/.ssh` 只读（O2），环境是白名单加 `shellEnv`；`/v1/approvals`、会话模式的写入口、审批事件、`miumiu approvals`、`miumiu approve` 与 `miumiu chat` 的就地提示；桌面端的审批卡片、待处理数、模式与 harness 选择、对账卡片。
  - H3 统一的 agent 调用入口（第 13 到 23 步）：聊天轮次、Work 回合、`delegate` 与图的 Agent 节点都经 `run_agent_call`；子调用在由父 run 与调用的键定下的子会话里跑，开始之前写进父调用的记录，带嵌套租约、父级剩下的预算与取消传递，清除与过期随发起它的会话级联，恢复的第二遍按子调用的结局了结父尝试与图节点；聊天里重新开放 `delegate`；启动时收尾观察决定的尝试，没能投影进轮次的结果由 `ProjectionRetry` 重试；`invoking_run_id` 删除；分叉逐轮复制；一个会话一次只开一轮（MMDB 的 `SessionBusy`）。
  - H4 ACP 驱动（第 24、25、25b 步）：config 的 `acpAgents` 注册以 ACP 驱动的 agent（`agent-client-protocol` =5.9.0），第一个是 `agy acp`；每个尝试一个进程，在只拒绝数据根目录的 `sandbox-exec` 下运行（D2）；按 D1 的表选 agy 的会话模式，它请求的权限按尝试的模式放行、拒绝或进审批队列；研究 Work 可以交给 ACP agent（在 agy 上多半结算不了），H 线之后由 F1 停用（O9，见下面的已知问题）。第 25 步照簿记关闭：第 25b 步的真实验收没有照原样成立（agy 的 `default` 对工作区里与工作区上一级目录里的两处编辑没有请求权限，家目录里的编辑它问了），真实的请求没有一个被放行过，`approval-required` 没在真实的 agy 上跑过。
  - H4b Codex 原生驱动（第 26、27、27b 步）：手写 `codex app-server` 稳定协议的类型，只用稳定接口；用主人的 `~/.codex`（O3），每一轮按模式带上审批策略、审阅者与沙箱，Codex 的审批按 MiuMiu 的判定回答或交给主人，回执丢了也能用 `clientUserMessageId` 找回回合；`codexAppServer` 打开 Codex，`claudeCode.enabled` 管 Claude Code，写了名字的 `disabledHarnesses` 报错。主人 2026-12-25 的决定由第 27b 步落实：Codex 不在 MiuMiu 的 `sandbox-exec` 下、用它自己的命令沙箱，主人知情接受它读得到数据根目录（O5）；计划模式的线程关掉主人的 MCP server，其余模式保留、按可能写过算（O6）；版本下限 0.179.0（O7）；主人同日接受更宽的暴露：计划模式以外 Codex 不问就调用的主人 MCP server 与 `full-access` 下它的命令写得到数据根目录，读得到能力文件就能调 daemon 的控制 API（设计 §11 第 9 条的甲）。第 27b 步重做的真实验收通过（计划模式与 `auto-accept-edits` 各一轮）。
  - H5 有类型的图节点（第 7c、7d、28 步）：图节点 `agent { prompt, selection }` 取代按字符串分派的 `opaqueLegacy`，校验任务大小（32 KiB）、计划模式的节点可以声明只读、harness 只查写法，执行时被拒的节点以 `unknown_harness` 或 `mode_refused` 失败；图里没有入口的约束字段删除。
  - 推迟：Claude 照旧走 Node SDK 的只读审阅驱动，改走 ACP、`acceptAlways`、动态工作流、外部 agent 做编码 Work 等见设计 §10。
  - 格式：执行态 `miumiu-runtime-v5` 在第 7a 步从 v4 升上来，是整条线唯一的一次，FeatureInstance 层删除与 `orchestration/work-graph` 改名（第 7b 步）也在里面；v5 的形状到这一步冻结，以后再改形状要升号。MMDB 的 `mmdb-content-v5`（M3 第 5 步）整条线没变，第 23 步只加了一条写入规则（`SessionBusy`）。
  - 切换：主人改用这一版之前一次重置数据：先 `miumiu service stop` 停下 daemon，再运行 `miumiu reset`（照提示输入 `reset`），整个 `state-v2/` 移到 `retired/`，不写迁移。第 7a 步之后的中途构建写的也是 `miumiu-runtime-v5`，daemon 不会因格式号拒绝启动，但 v5 的形状中途改过，所以不论 daemon 报不报错都要重置。`config.json`、skills 与默认工作区不动，config 的变化在读取时处理：写了名字的 `disabledHarnesses` 让加载失败并指明替代写法，profile 特性条目里与特性同名的 `id` 被丢掉，`orchestration/workflow` 读作新名并记警告；Codex 要在 config 里有 `codexAppServer` 才参加路由（要求 0.179.0 或更新）。
  - 待主人决定：研究 Work 走 ACP agent 时计划一行对到 `plan` 还是 `default`（设计 §11 第 11 条；主人 2026-12-25 已决定先停用研究 Work 交给 agy，见下面的已知问题）；第 16 步评审后子调用的调用次数上限少一次、留给父轮次收尾，偏离设计 §4.5 的「上限是父级的剩余额度」；§11 第 1 到 5 条照协调者的默认值运行（清除会话不删 agy、Codex 里的副本，research bundle 里没有 Codex，聊天审批 15 分钟过期，`claudeCode.enabled` 默认 `true`，shell 保留 `-l`），主人可以推翻。
  - 真实环境里没有观察到的：agy 的请求被放行、`approval-required` 下的 agy；Codex 真实的命令与权限审批、重启后的读回与中断，以及计划线程按名字关掉的每个 MCP server 都要列为关着的核对（不成立时计划尝试以没开始结束）；桌面端在 M3 冒烟时还没在真实窗口里打开过，第 12 步的卡片与选择只有无头测试，记录里没有在真实窗口里跑过；H 线的记录里没有用真实模型跑过内置 harness（最近的一次是 H 线开工之前的 M3 冒烟），H2、H3 改过的这些路径只在测试里跑过，没有接过真实模型：聊天默认 `full-access` 的轮次、模式调低之后 `miumiu chat` 的就地审批与 15 分钟过期、`auto-accept-edits` 下的 Work 回合与 O1 不逐条问的 shell、聊天里重新开放的 `delegate`（子会话与给父轮次留的一次调用）；受约束的 shell 与 skill 脚本在测试里跑在真实的 `sandbox-exec` 下，但没有经真实模型的工具调用跑过。
  - 下面的已知问题里另有 H3 留下的三条，经 H 线之后的修正（F2 到 F6）与 F7 之后的终审（G1、G3）收窄，只剩各自的残余情形，另有 F5 实施时找到的一条与 G2 留下的一条限度（2026-12-26 改，G4 照 G1 到 G3 再改；见「H 线之后的修正做完」与 G1 到 G4 各条）。等投影重试的一轮后面的消息（第 23 步）：等待已说明、会被催，主人可以现在重试、不等了或撤回消息，只有存储整体坏了时，重试用完之后的放弃与「不等了」同样写不进去（每 10 分钟再试），消息一直等到存储恢复，除非撤回它（等着的时候读不出会话也不会丢下它，G1）；「放弃中」只在内存里，存储恢复之前 daemon 重启、放弃已过确认只差关轮次的，启动巡检按尝试自己的结局关上那一轮，run 记录却是 Failed（G1 实施时找到）。Work 委派的一步存疑时，主人回答 Work 的问题会同时了结它的子尝试；没有问题在等、子尝试仍待对账时，调度器在开回合之前就问（G3：回合被暂停或 daemon 正常停下打断的，回答之前改了规格的），只有 Work 在回答之前被取消（之后在同一个环境上重开）时，子尝试照旧占着 worktree，出口只有 CLI；这一步的命令在被结束之前改过工作副本的，回答之后 Work 停在 `EnvironmentChanged`、只能取消（G3 实施时找到）。被重启打断的 Work 回合，Work 启动时按图了结，或主人对账之后按图解释其中的图调用；回合里有图解释不了的被打断调用（没有图承载的直接调用、对不上或说不清的图调用、记录已读不出的图调用）时，对账之后 Work 仍停在 `UnknownEffects`，只能取消；daemon 正常停下的，Work 先带着 `AwaitingResume`，启动时了结提出的问题在主人恢复之后才出现：问委派的一步的，调度器在开回合之前就问（G3），别的（审批步骤、图的工具叶子效果不明）要等下一个回合续跑图时才再提出。F5 实施时找到的一条：就绪的 Work 周期里有没结束的图、又没有续跑点时，daemon 重启让它停在 `EnvironmentChanged`，只能取消。G2 留下的限度：按消息 id 撤回排队的消息时，一行与文件占位行一模一样的输入会当作附件放回。
  - 设计 §9 与 §5.15 里仍在、下面的已知问题没有列的风险与限度：
    - agy 加载主人的用户级 skills 与 MCP，能力超出 FeatureProfile，只靠它的权限请求拦截，`auto` 与 `full-access` 下它不问的操作 MiuMiu 看不到；它的模式 id 来自探针，会话开始时按它通告的模式校验，不符就回退或拒绝。
    - ACP 的尝试不记 token 用量：agy 1.6.4 报告本回合的 token，MiuMiu 不读，尝试只记上下文大小（设计 §5.15）。
    - Codex 的 `auto-accept-edits` 里沙箱内的命令不问就执行（写限于工作区与 `/tmp`、`$TMPDIR`，没有网络），与内置 harness「命令要问」不同；计划模式靠关掉 MCP 才是只读的，主人的 Codex 钩子多半照样运行【推断】。
    - 内置 shell 的缺口：`gh`、`docker`、`kube` 的令牌不在受保护列表里；`-l` 读主人 profile 导出的变量，环境白名单管不到；`~/.ssh` 可读即私钥可读（O2）。
    - `sandbox-exec` 已被苹果标为弃用：去掉之后 shell、skill 脚本、编码 Work 与 ACP agent 拒绝执行，不会失去约束；MiuMiu 不再为 Codex 要求它，但 Codex 自己的命令沙箱也是它，去掉之后 `full-access` 以外 Codex 自己拒绝命令。
    - 写入型外部尝试被重启打断后待对账，会话等主人在桌面端的对账卡片或 CLI 里处理。
    - 子会话：提炼器读不到 `delegate` 内部的工具结果，会话视图只显示调用与结果。
    - ACP SDK 锁在 =5.9.0，agent 报出新的停止原因会解码失败、按协议错误处理；MiuMiu 从不选「总是允许」，本会话内同意只在 agent、kind、工作区、路径、`rawInput` 与标题都相同时命中，而 agy 的命令请求带模型写的 `toolSummary` 与等待时长，同一条命令下一次多半不再命中，主人会被再问：多问，不放宽（这是读请求得出的，真实的 agy 只发过一个命令请求，设计 §5.15）。
- 第 29 步评审后的修正之一：「H 线完成」一条的风险与设计 §9 写着 agy 重复询问同样的操作时由会话授权自动回答、只多一次往返，与 §5.15 的结论相反：`subject` 含整个 `rawInput`，agy 的命令请求带模型写的 `toolSummary` 与等待时长，本会话内同意对同一条命令多半不再命中。两处改为多问、不放宽，功能文档里 agy 的「同样请求之后直接放行」补上这一点；代码不变（[H 线设计](2026-12-h-line.md) §5.15、§9）。
- 第 29 步评审后的修正之二：「H 线完成」一条里真实环境没有观察到的只列了 agy、Codex 与桌面端窗口，漏了内置 harness：H 线里记下的真实运行都是 agy 或 Codex 的验收，最近一次用真实模型跑内置 harness 是 H 线开工之前的 M3 冒烟。补上 H2、H3 改过、只在测试里跑过的路径；代码不变。
- H 线之后，F0（2026-12-25）：记下主人的答复与修正计划。主人接受 agy 的 `default` 不是每个编辑都问（设计 §11 第 10 条的甲，O8）；研究 Work 先停用 agy，计划一行对到哪个模式成了 §11 第 11 条、待定（O9）；不用真实模型跑，流空闲超时与真实模型下的内置 harness 照旧列为没有观察到的（O10）；回答 Work 关于存疑的委派步骤的问题时同时了结这一步的子尝试，推翻第 20 步的「两者分开」（O11）。各条已知问题的根因、取舍与后续的步骤 F1 到 F7 记在 [修正计划](2026-12-h-followups.md)；设计 §0、§4.7、§5.14、§5.15、§8、§9、§11 与功能文档改成与决定一致，代码不变。
- F0 评审后的修正之一：计划 F5 修 `EnvironmentChanged` 的测试只要求「没有 `EnvironmentChanged`」，经测试的 `start_driver` 重启（`graph_recovered=false`）时未修的代码先给 `CheckpointUnproven`，测试照样过。现在要求经 `start_with_limits(1, true/false, …)` 重启、夹具真的走到那一支（有绑定、没有续跑点、没有外部写的标记），断言恢复为空、下一个回合排上，并在未修的代码上核对它失败；`CheckpointUnproven` 那一支一起只算未终止的图。F5 提交二「重试之后再重启」一段同样改写：跑着的调度器在重试后随即排上回合，停下它又加 `AwaitingResume`。代码不变（[修正计划](2026-12-h-followups.md) §4.4、§6）。
- F0 评审后的修正之二：计划 §4.4 让共享的对账辅助自己经账本发命令，F6 却要经 `AttemptCoordinator::control` 发出、让子轮次随即关上，而 `src/work` 够不到 coordinator 的投影。现在辅助只核对、写下结果、拼出命令（id `{actor}-{attempt_id}-{control_revision}`，证据只由持久的事实拼出），由调用方发出：启动时经 `ledger.control`，F6 经 coordinator；并写明 F6 交给它的 `ends`（子尝试的每个待处理动作都取这一步的观察，已有的结果保留）；空的 `ends` 只有 F6 传，启动时的两个调用方要求至少一个待处理动作。代码不变（[修正计划](2026-12-h-followups.md) §1、§4.4、§5.4、§6）。
- H 线之后，F1 之一（2026-12-25）：模式提示与 CLI 说明改准（O8）。各档的提示照旧说 MiuMiu 怎样回答（`modeHint.*` 与 `planHint` 不改），桌面端模式选择在计划开关下面加一句不点名 harness 的脚注 `harness.externalAgentsHint`（`testID` `mode-picker-agents`，中英两种文案，`App.test.tsx` 两种语言的模式选择用例都钉住它）：在任何模式下，外部 agent 都自己决定哪些操作要问，可能不问就改文件、跑命令，计划模式也一样，MiuMiu 只回答它问的、按选的模式，其余的不会到主人这里；对内置、Codex 与 agy 都成立，TSX 不按 harness 分支。`miumiu harness … --approve-writes` 的说明加上同样的意思（协调者的选择）。daemon 与持久形状不变（[修正计划](2026-12-h-followups.md) §2.4）。
- H 线之后，F1 之二（2026-12-25）：ACP agent 不跑 Work 回合（O9）。`AcpDriver::probe` 先拒绝每个 Work 目标（「an ACP agent runs no Work round」），回到第 24 步的规则；`ready` 去掉 `is_work`，候选不再记固定的提交。规则在驱动里，不按名字分支，持久形状不变（候选的字段照旧，只是值不同）；路由的 Work Git 探测留给 Codex。候选不可用，所以固定 ACP agent 的研究回合在路由被挡（`routing_blocked`，Work 以 `Interrupted` 待恢复），只是偏好它的回合由 builtin 默认跑，顾问、近期成功与交接也选不上它。测试：`a_research_round_runs_on_an_acp_agent_in_plan` 反转为 `a_research_round_pinned_to_an_acp_agent_is_blocked_before_dispatch`（没派发、agent 没被拉起、没有报告，结算后 `Interrupted`），新加 `a_research_round_preferring_an_acp_agent_runs_on_the_builtin`，ACP 探针的 Work 断言反转。计划一行对到哪个模式仍是设计 §11 第 11 条，待定（[H 线设计](2026-12-h-line.md) §5.10、§5.13、§5.14，[修正计划](2026-12-h-followups.md) §2.4）。
- H 线之后，F2 之一（2026-12-25）：等着的消息催投影重试（B1）。会话的队列在输入等着、会话还开着轮次时，为每个开着的 run 催一次重试（`hurry_projection(run, now)`）；交给重试时这个尝试的会话里已有等着开轮次的输入，也随即催一次，盖住消息先等着、保持后来才开始的情形（例如主人对账之后投影失败）。被催的保持立即一试，同一个保持两次被催的尝试至少隔 5 秒；时间表到点之前的尝试失败了不计入 12 次、不挪动时间表。一次尝试进行时条目留在表里、标为进行中，其间被催就在它结束之后再试；交给重试时从账本记的失败次数接着数。持久形状不变。测试：`a_hurried_projection_is_tried_at_once_and_counts_only_on_schedule`，`a_message_waiting_behind_an_unsaved_answer_hurries_its_retry`（保持先开始、消息先等着两种先后，去掉队列的催或交给时的催，测试都在 10 秒上超时），`a_projection_being_tried_stays_held_and_takes_a_hurry`（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F2 之二（2026-12-25）：daemon 说出每条排队的输入在等什么（B1）。会话视图的 `queued_request`（只指最近收下的一条）换成 `queued`：按队列顺序的每条等着开轮次的输入，带 daemon 算好的 `waits_for`（`earlier_input`、`reconciliation`、`projection`、`running_turn`、`turn_slot`），客户端只渲染；新加的 `awaiting_projection` 与 `awaiting_reconciliation` 并列，给出等投影的那一轮：按账本记的失败次数与上限、下次与最近一次尝试的时间、是否正在放弃、清洗过、有界的最近错误。视图照旧同步、不读 MMDB：保持从投影重试的内存里按会话最近开始的那一轮找，被催过（有输入在等它）才算，关轮次成功、确认失败的保持因此不显示为挡着队列。两者都加进 `/v1/events` 的变化令牌。只走 HTTP/SSE，持久形状不变；桌面端只改了测试里的假视图，卡片在 F3。测试：`a_sessions_view_names_the_unsaved_answer_a_message_waits_behind`（失败次数取账本的、被催的那次不算，错误里的路径换成 `<path>`，只有保持变了也推；去掉令牌里的保持就超时），`a_sessions_view_names_the_attempt_it_waits_on_while_a_message_queues` 改为断言 `queued` 与 `reconciliation`，`a_projection_being_tried_stays_held_and_takes_a_hurry` 加上尝试进行时保持照旧给出（[修正计划](2026-12-h-followups.md) §3.4 的「F2 实施时的出入」）。
- H 线之后，F2 之三（2026-12-25）：`miumiu chat` 说出排队的消息在等什么（B1）。提交的消息还没开始时，提交两秒之后起每十秒读一次会话视图，按 daemon 给的 `waits_for` 在 stderr 打一行 `[waiting: …]`（说法变了才打，轮次一开始、或视图不再列它就停），只渲染，客户端没有自己的规则；等投影时带失败次数与上限、下次重试的本地时间与终端安全、有界的最近错误，并提示 Ctrl-C 撤回这条消息。还没有的 `abandon-projection`、`withdraw` 命令不提（F3）。测试：`a_waiting_message_says_what_it_waits_for`（投影保持、对账保持、排在前面的消息，别的消息或没有排队时为空）（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F2 之四（2026-12-25，评审修正）：等着的消息撤回之后，会话视图不再给出 `awaiting_projection`。重试记下的「有输入等过它」不随输入撤回清除，视图原先只看这个标记，所以主人撤回了等着的消息（`miumiu chat` 里按 Ctrl-C），或 daemon 重启（启动时 `restore` 先把保持交给重试、看到重启前排队的输入就催，`recover_chat_queue` 随后撤回它们）之后，没有消息等着，视图仍说那一轮挡着队列，存储一直坏着时可达约 85 分钟。现在视图还要求会话的队列里有等着的输入，再有消息排进来又给出。测试：`a_sessions_view_names_the_unsaved_answer_a_message_waits_behind` 加上撤回两条消息之后不再给出（重试仍保持着）、再排一条又给出，去掉这条要求它就失败（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F2 之五（2026-12-25，评审修正）：等的是会话里别的开着的轮次时，`waits_for` 不再说是轮次名额。队列等的是会话所有开着的轮次（`open_runs`），其中有不是队列开的（客户端直接调用的工具、图的一步），视图只认队列最近开始的那一轮，那一轮不在跑时一律说 `turn_slot`，`miumiu chat` 于是在名额全空时也打「等一个空的轮次」。现在 `waits_for` 多一个 `open_turn`：名额都在用才是 `turn_slot`，否则是 `open_turn`（视图读 `SessionRuntime::turn_slot_free`，不读 MMDB，不指名是哪一轮）；名额都在用、会话里又开着这样一轮时仍说 `turn_slot`。`miumiu chat` 对 `open_turn` 打「another turn open in this session to end」。测试：`a_message_waiting_behind_a_direct_tool_turn_starts_once_it_closes` 加上等的时候视图说 `open_turn`（照原先的规则它读到 `turn_slot`，失败），新加 `a_sessions_view_names_the_turn_slot_a_message_waits_for`（名额都被拿走时说 `turn_slot`，放回之后消息开始），`a_waiting_message_says_what_it_waits_for` 加上两种说法（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F3 之一（2026-12-25）：投影重试放弃一个保持时，轮次已经关上的（实时收尾关了轮次、之后的确认失败）不再把 run 记成失败。轮次与 run 记录都已写明尝试的结果，`abandon_projection` 以前照样把 run 记录改成 Failed、写「the answer could not be shown」；现在按重放收完投影（run 记录取尝试的结果，再确认），不写通知，并告诉调用方没有放弃。12 次用完之后的自动放弃由此护住。持久形状不变。测试：`a_run_whose_turn_closed_is_not_failed_when_its_projection_is_given_up`（去掉这条守卫时 run 记录成了 Failed）（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F3 之二（2026-12-25）：daemon 给出主人等投影的那一轮的出口（B2）。`POST /v1/harness/attempts/retry-projection`（「现在重试」）按尝试的键催重试，与等着的消息催它一样不计次数；`POST /v1/harness/attempts/abandon-projection`（「不等了」）先不计次数地再试一次，写进去了回 `saved`，仍失败才以失败结束那一轮、不带回答，原因写「the owner stopped waiting for it」加经 `public_error` 清洗的最近错误，回 `given_up`；轮次已经带着回答关上时回 409，run 记录保持原样（F3 之一的守卫）。重试没有为这个确切的键保持投影时两者都回 404。重试的每一遍、「不等了」与 `project_reconciliation`（对账、观察、启动收尾）在同一把 pass 锁下互相排开，一遍进行时按下的「不等了」等它完了再动手。持久形状不变，`ControlAction` 不加变体。测试：`an_owner_who_stops_waiting_ends_the_turn_without_its_answer`、`an_owner_who_stops_waiting_keeps_an_answer_that_can_be_saved_now`、`stopping_the_wait_for_a_turn_that_closed_keeps_its_run_completed`、`stopping_the_wait_during_a_pass_ends_the_turn_once`（一遍进行时的「不等了」等它；去掉「不等了」取的锁就失败）、`the_owner_tries_now_or_stops_waiting_for_an_unsaved_answer_by_its_key`（过期或别的 run 的键 404，放弃之后等着的消息开始），`stopping_the_wait_for_a_turn_that_closed_is_refused_with_409`（经 HTTP：409，run 记录保持 Completed）（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F3 之三（2026-12-25）：排队的消息按主人看得到的消息 id 撤回（B2）。以前撤回按请求 id 匹配，请求 id 是 daemon 生成的，主人看不到；`miumiu harness submit` 打印的、视图 `queued[].receipt.messageId` 给出的是消息 id。新的 `POST /v1/sessions/{session}/receipts/{message}/withdraw` 按消息 id 读出回执（`inbox::sent`），还在等着时撤回它、叫醒它的等待，回应 `withdrawn` 与它带着的文字（桌面端据此放回输入框）；已经开始或已撤回的回应 `idle`，不取消跑着的轮次；没有这条消息时 404。持久形状不变。测试：`a_queued_message_is_withdrawn_by_the_id_it_was_sent_with`（排在待对账的一轮后面、按发送时的 id 撤回，回执为 `Withdrawn`，视图不再列它，再撤回为 `idle`，没发过的 id 为 404）（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F3 之四（2026-12-25）：桌面端给出等投影的那一轮的出口（B2）。对账卡片旁边一张卡片（`ProjectionCard`）：失败次数与上限、下次重试的本地时间、清洗过的最近错误、正在放弃时的说法、「现在重试」「不等了」与「不等了会结束那一轮，不带它的回答」的提示，按尝试的键经通用的 `api()` 发两个端点，404、409 照 `reconcileAttempt` 的写法映射成提示；进行中那一轮的标签跟着 daemon 给的 `waits_for`；桌面端发消息时自己定消息 id，视图据此认出这个窗口在发的那条；别处发的、重启之前发的排队消息显示为一行、可以按消息 id 撤回，撤回的文字放回输入框；这个窗口在发的消息排队时按停止撤回它，文字同样放回输入框、不弹错误提示。en、zh 的文案同时加，TSX 不写字面量、不写 harness 名，不加原生函数（`cancelTurn` 只是交回 daemon 的 `status`）。测试：`App.test.tsx` 的卡片与两个出口发出的键、409 的提示、重启后排队的一行与撤回放回文字；`streamEvents.test.ts` 的 `awaiting_projection`、`queued` 的解析与按消息 id 找到这个窗口的那条；`harnessLabels.test.ts` 的六种在等什么；`desktop_mvp.rs` 的假 daemon 加上视图字段与四个路由，`a_held_reply_and_the_messages_queued_behind_it_are_handled_through_the_native_client` 经原生客户端走一遍：发出的消息排在保持的一轮后面时标签说在等回答写进去、按停止撤回之后文字回到输入框且没有错误提示、重启前排队的一行撤回之后文字回来、「不等了」发出键之后卡片消失。`App.test.tsx` 测不了进行中的标签：桩的原生调用一直不返回时 `nsh test` 的步骤等不到应用安静下来，所以这一条在 `desktop_mvp.rs` 里测（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F3 之五（2026-12-25）：CLI 的出口（B2）。`miumiu harness retry-projection|abandon-projection <run> <attempt> --fence <n>` 发两个端点，`miumiu harness withdraw <session> <message_id>` 按消息 id 撤回排队的消息，回应不是「已撤回」（已经开始或已撤回）或找不到时以非零退出；`harness submit` 改为打印 `message_id=`（以前印 `request_id=`，值却是消息 id），选项 `--request-id` 改名 `--message-id`，`receipt` 的参数同样叫 `message_id`。`miumiu chat` 的等待行在等回答写进对话时给出那一轮的 `abandon-projection` 命令。测试：`held_reply_and_queued_message_commands_parse`（三个新命令、改名的选项与参数，旧的 `--request-id` 不再收），`a_waiting_message_says_what_it_waits_for` 加上 `abandon-projection` 的命令（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F3 之六（2026-12-26，评审修正）：桌面端撤回的消息不再在输入框有草稿时丢掉文字（B2）。以前撤回的文字只在输入框为空（也没有附件）时放回，否则什么都不放、也不提示，而按了停止的撤回又不弹错误提示，daemon 撤回时已清掉文字，那条消息就此没了；`Edit` 重提的消息排队后按停止，文字回到被编辑的那一轮的编辑框，那一轮已被截断，编辑框不再显示。现在停止撤回、重启后排队的一行撤回与 daemon 收下之前的失败都经 `restoreToComposer` 放回输入框：空的就替换，已有草稿就接在后面（空一行），附件按路径并进去；重提的消息在截断成功之后同样放回输入框，截断失败时才重新打开编辑框。测试：`App.test.tsx` 的 `a message withdrawn while a draft is in the composer comes back after the draft`；`desktop_mvp.rs` 的 `a_held_reply_and_the_messages_queued_behind_it_are_handled_through_the_native_client` 改为停止之前先写一段草稿、期望两段都在，并加上重提的消息排在保持的一轮后面、按停止之后文字回到输入框、编辑框不在；改动之前这三处都失败（[修正计划](2026-12-h-followups.md) §3.4）。
- H 线之后，F4 之一（2026-12-26，重构）：C、D 共用的对账辅助（[修正计划](2026-12-h-followups.md) §1 第 2 条、§4.4）。账本的 `AttemptLedger::reconcile_from_ends` 为不是主人的 actor 准备把一个待对账的尝试对账为 `Interrupted`：先核对尝试待对账、没有交接、给的结局正好覆盖它等着的每个动作（不符就报错、什么也不写），再把每个调用的结果写进轮次（已有的保留），证据截到账本的上限（截断从 `agent_call.rs` 移到 `MAX_EVIDENCE_BYTES` 旁边），交回命令、不发出；命令 id 统一为 `{actor}-{尝试 id}-{控制修订}`。第 19 步的父尝试第二遍（`CallRecords::reconcile_parent`）改用它，照旧经 `ledger.control` 发出，证据文字不变；它的命令 id 由 `recovery-{尝试 id}` 改为新写法：账本按命令 id 记回执，被接受的对账让尝试终止、第二遍不再为它发命令，所以不影响重放。行为与持久形状不变。测试：第 19 步第二遍的 `ParkedCall` 几例不改照过；新加 `reconcile_from_ends_refuses_ends_that_miss_an_awaited_action`（漏一个、重复一个、多一个动作都被拒，轮次里没有结果，尝试仍待对账；给全了才写结果、交回命令；去掉核对它就失败）。
- H 线之后，F4 之二（2026-12-26，重构）：Work 图调用的一个家（[修正计划](2026-12-h-followups.md) §4.4）。Work 图工具的名字（`work_graph`、`delegate`）只在 `src/work/graphs.rs` 的 `tool_name` 写一次：`tools()` 与 `graph_guidance`（两种说法的文字不变）用它，`settle_round` 与 `child_explains_unknown` 经 `is_graph_tool` 认出图调用；建图调用的图 id（`wg-{digest(run, call)}`）由 `child_graph_id` 给出；图调用交回什么（图在等决定时先把它提成回合的问题）从 `ChildTool::result` 移到 `WorkRuntime::graph_call_result`，建图与续跑都用它，F5 启动时的了结随后复用。行为与持久形状不变。测试：Work 图的现有测试不改照过。
- H 线之后，F5 之一（2026-12-26）：重启时只有没结束的图挡住就绪的 Work（[修正计划](2026-12-h-followups.md) §4.4）。`WorkDriver::reconcile_ready` 读周期里的图改用 `WorkRuntime::active_children`（不算完成、失败、取消的图）：没有续跑点时的 `EnvironmentChanged` 与图的恢复没跑时的 `CheckpointUnproven` 都只算没结束的图。以前周期里有任何图（即使已失败）又没有续跑点，重启就给 `EnvironmentChanged`，而没有东西去掉它，Work 只能取消：例如回合里的图失败、回合没交报告，主人重试之后，下一个回合排上之前 daemon 又重启。持久形状不变。测试：`a_ready_work_whose_only_graph_failed_runs_its_next_round_after_a_restart`（图在一次读上失败、回合没交报告、主人重试，经 `WorkDriver::start_with_limits` 重启，图的恢复跑过与没跑两支都排上下一个回合；未修的代码上分别停在 `EnvironmentChanged` 与 `CheckpointUnproven`）。
- H 线之后，F5 之二（2026-12-26，重构）：F5 启动时的了结要用的两样各留一个家。Work 图在等主人的哪个决定（`pending_decision`：批准它的审批步骤，或它效果不明的节点有没有发生）从 `src/work/graphs.rs` 移到图模块（`src/runtime/graph/engine/work_recovery.rs`），与 `reconcile_work_child` 放在一起，图模块随后判断图说不说得清、要不要问时用同一份；工具效果的回执（`{outcome, source}`）由账本的 `AttemptLedger::record_tool_receipt` 拼出，`NativeAttempt::record_receipt` 改用它，Work 随后给效果不明的叶子记回执时也用它。行为与持久形状不变。测试：harness 与 Work 图的现有测试不改照过。
- H 线之后，F5 之三（2026-12-26）：被重启打断的 Work 图调用由 Work 启动时按图了结（[修正计划](2026-12-h-followups.md) §4.4）。`WorkDriver::recover` 的第一步 `WorkRuntime::settle_graph_calls_at_restart` 看每个待对账、在 daemon 里跑的回合尝试，只按它待处理的动作决定（不论轮次里的调用有没有结果）：至少一个是回合轮次里的图调用；每个是轮次调用的都要是图调用，按记下的参数对到这件 Work 这个周期的图（续跑的按 `resume_child`，建图的按这一轮与这次调用算出的图 id，图不在就是没建成、没有效果）；每个别的动作都要是这些图承载的工具叶子。图说不说得清、要不要问由图模块的 `GraphStore::work_call_settlement` 判断（`Settled`、`Asks`、`CannotTell`，并给出它承载的叶子动作，由 `leaf_action` 拼出）。都成立时，图挂起所问的叶子先在回合尝试上记为效果不明，第一个要问的图把问题提成回合的问题（与实时同一个操作 id），每个调用的结果写进轮次，回合尝试经共享的辅助由 `recovery` 对账为 `Interrupted`、经 `ledger.control` 发出；随后的待投影循环照常结算回合：图已结论的待恢复（`Interrupted`，重试即可），提了问题的等主人回答，回答之后下一个回合运行（图还没结束的，下一个回合排上之前再重启的限度见已知问题）。了结的 Work 在组合根接上受理时（`WorkDriver::attach_intake`）告知它的话题，桌面端由此看到。别的照旧留给主人，见收窄后的已知问题。持久形状不变。测试：图引擎的 `a_work_graph_tells_what_became_of_the_round_call_that_drove_it`；`a_graph_step_waiting_for_approval_at_a_restart_made_no_effect` 反转为经 `WorkDriver::start_with_limits` 重启：没过闸门的由 `recovery` 了结、Work 只以 `Interrupted` 待恢复，重试之后、下一个回合排上之前再重启一次，下一个回合排上（去掉 F5 之一就超时），重启之前先写下调用结果的一支照样了结；过了闸门的问这一步有没有发生、叶子记为效果不明，回答「确认未发生」之后图失败、下一个回合开始；新加 `a_resumed_graph_call_cut_off_by_a_restart_settles_from_the_graph_it_resumed`、`a_round_attempt_awaiting_an_action_no_graph_carries_stays_with_its_owner` 与 `a_question_a_restart_settles_reaches_the_works_topic`（去掉告知就失败）。
- H 线之后，F5 之四（2026-12-26）：结算回合时按同一条规则解释图调用（[修正计划](2026-12-h-followups.md) §4.4）。`settle_round` 遇到没有结果或效果不明的调用时，若是 Work 图调用、它驱动的图说得清（与启动时的了结同一个 `graph_call_end`），就不算效果不明；这覆盖主人自己对账的回合（启动时没了结的、实时里图建成之后报错的、主人决定之后关轮次之前崩溃的）：图失败的回合只要重试，图在等决定的由下一个回合续跑时提问。原来只在主人回答带子决定的注意事项时用的 `child_explains_unknown` 删掉（那条路到不了：有效果不明的调用时回合从不判成功，注意事项也就不会出现，它又只认建图的调用）；`reconcile_work_child` 照旧在回答时应用。没有图承载的调用照旧粘着 `UnknownEffects`。持久形状不变。测试：`a_round_attempt_awaiting_an_action_no_graph_carries_stays_with_its_owner` 扩展为主人对账之后恢复原因只有 `Interrupted`、重试之后下一个回合运行（改动之前多出 `UnknownEffects`）；新加 `a_round_cut_off_in_a_direct_write_too_keeps_unknown_effects`（轮次里还有一个被打断的直接 `project_write`，主人对账之后仍有 `UnknownEffects`、重试清不掉）；`work::tests` 的 `UnknownEffects` 用例与 `driver_lifecycle_waiting_recovery_and_terminal_receipts` 不改照过。
- H 线之后，F5 之四的评审修正（2026-12-26）：轮次读不出图调用记下的参数时，`settle_round` 不再报错。根因：F5 之四让 `settle_round` 经 `graph_call_end` 读调用的 `ToolStart` 内容，而 `turn_call_arguments` 把 `read_payload` 的 `Unavailable`、`Expired`、`BudgetExceeded` 原样传上去（它的文档说读不全时给 none）；调用或它的来源被清除、会话过期之后，主人对账时 `reconcile_attempt` 失败、回合一直不结算，下一次启动 `WorkDriver::recover` 失败、daemon 起不来，实时里槽结束时调度停下。现在这三种给 none：调用不算由图解释，Work 照 F5 之前以 `UnknownEffects` 待恢复。持久形状不变。测试：新加 `a_graph_call_whose_record_cannot_be_read_keeps_unknown_effects`（回合等着图不承载的动作、启动时留给主人，清掉 `work_graph` 调用的来源；主人对账与对账之后重启两支都以 `UnknownEffects` 待恢复，未修的代码上分别在 `reconcile_attempt` 与 `WorkDriver::start_with_limits` 报错）与 `a_call_gives_its_arguments_only_while_its_start_can_be_read`（来源被清除、会话过期都给 none，未修的代码上报 `Unavailable`）。
- H 线之后，F6 之一（2026-12-26，准备）：组合根把 `AttemptCoordinator` 交给 `WorkDriver`（[修正计划](2026-12-h-followups.md) §5.4）。`WorkDriver::start_with_limits` 的账本参数换成协调器，调度器经 `AttemptCoordinator::ledger` 结算回合；F6 之三回答之后了结子尝试时要经它的 `control` 发出对账，让被接受的对账随即投影。只给测试用的 `SessionRuntime::harness()` 不解开，测试的 `start_driver`、`restart_driver` 用它把各自会话的协调器交给调度器。行为与持久形状不变。测试：Work 的现有测试不改照过。
- H 线之后，F6 之二（2026-12-26，重构）：主人对效果不明的一步的回答说了什么只有一个家（[修正计划](2026-12-h-followups.md) §5.4）。`Attention::step_observation` 把已回答、问的是效果不明的注意事项映射成观察（「确认已发生」为 `Occurred`，「确认未发生」为 `Absent`），代替 `WorkRuntime::command_work_locked` 里的内联映射；F6 之三了结子尝试时用同一份。行为与持久形状不变。测试：回答路径的现有测试不改照过。
- H 线之后，F6 之三（2026-12-26）：回答 Work 关于存疑的委派步骤的问题同时了结这一步的子尝试（O11，[修正计划](2026-12-h-followups.md) §5.4）。根因：回答只关图节点（`child_answer` 与 `reconcile_work_child` 的改动在 Work 的同一次提交里，不碰账本），子尝试由效果不明的回执结束为待对账、照旧占着租约，下一个回合与它没有父子链，`acquire_lease` 以 `workspace_busy` 拒绝。现在 `WorkDriver::select` 在 `session_free` 之后、开下一个回合之前调 `release_answered_steps`：按 Work 自己的注意事项找出已回答、问的是效果不明的步骤（`Attention::step_observation`），节点记下了子调用、子尝试仍待对账（没有交接）的，经共享的 `reconcile_from_ends` 由 actor `work` 对账为 `Interrupted`（每个待处理动作按回答结束：「确认未发生」为 `FailedNoEffect`，「确认已发生」为 `Succeeded`、结果为空；证据只写问题 id、回答记录的 id、这一步与图、观察，都读自持久的记录），经 `AttemptCoordinator::control` 发出并随即投影（子轮次关上、子 run 记为 `Interrupted`），租约放开。主人先对账了的保留主人的记录；只有读注意事项的错误往上传，`ScopeChanged` 让这件 Work 等下一遍，别的拒绝或失败重读子尝试、不再等着就继续，仍等着就记警告、回合照常派发并可见地失败，从不让调度停下。由持久的事实推出，所以崩溃之后与启动时同样覆盖。Work 的问题文字在这一步是委派的一步（节点记下了子调用）时写明这一步的尝试若还在等核对，回答也会了结它（子 Agent 完成过效果之后失败的一步也问，它的尝试已经结束）；工具叶子没有自己的尝试，不写。`CallStatus::Interrupted` 与 `AttemptPhase::Interrupted` 的说明扩到不是主人的 actor 带证据的对账。已知问题收窄到 Work 在回答之前被改规格或取消的情形。持久形状不变（`work` 只是新的 actor 值）。测试：`a_delegated_step_in_doubt_holds_its_checkout_until_reconciled` 反转为 `answering_a_delegated_step_in_doubt_releases_its_checkout`（调度器在 Work 等回答时启动，回答「确认未发生」「确认已发生」两支：子尝试由 `work` 对账为 `Interrupted`、证据含问题 id、回答记录 id 与观察，`resolved_actions` 是那次 shell 调用，子 run `Interrupted`、子会话没有开着的 run，下一个回合的尝试 Settled、Work 停在它的新问题、恢复为空；主人先对账为 Failed 的一支保留 actor `owner`、下一个回合照常；去掉 `select` 里的了结，前两支以 `Interrupted` 待恢复）；新加 `a_delegated_step_cut_off_by_a_restart_is_released_once_answered`（委派的一步的 shell 跑着时 daemon 停下，用单独的运行时关掉来模拟进程退出；重启时 F5 由 `recovery` 了结回合并问这一步，回答之后子尝试由 `work` 了结、下一个回合开始；去掉了结，下一个回合被拒、等不到它开始）。
- H 线之后的修正做完（2026-12-26，F7）：[修正计划](2026-12-h-followups.md) 的 F0 到 F7 都已提交（各步的提交列在计划 §6）；各步的做法、与计划的出入和评审后的修正见上面的 F 条目与计划各节。
  - 主人 2026-12-25 的决定（计划 §0.1）：O8，agy 的 `default` 不是每个编辑都问，接受为风险（H 线设计 §11 第 10 条的甲），只把模式的提示改准；O9，研究 Work 先停用 agy，计划一行对到 agy 的 `plan` 还是 `default` 仍待定（§11 第 11 条），哪天要对到 `default` 先问主人；O10，真实模型的运行都不跑；O11，主人回答 Work 关于存疑的委派步骤的问题，同时了结这一步的子尝试（actor `work`、结局 `Interrupted`），推翻第 20 步的「两者分开」（这一条照协调者的记录写，没有主人的原话）。主人的决定只有这四条，其余的做法与取舍都是协调者的裁决（计划 §0.2 与各轨道），下面标明的几处只是例子。
  - A（F1）：桌面端模式选择加一句不点名 harness 的脚注，CLI 的 `--approve-writes` 说明同样写明：外部 agent 自己决定哪些操作要问，可能不问就改文件、跑命令，MiuMiu 只回答它问的（O8；通用的脚注、CLI 一起改是协调者的选择）。ACP 驱动的探针对每个 Work 回合报不可用（O9；不只 agy、拒绝每个 ACP 条目是协调者的选择）：固定 ACP agent 的研究回合在路由被挡，偏好它的回合由别的 harness 跑。
  - B（F2、F3）：排在等投影重试的一轮后面的消息，会话视图的 `queued[].waits_for` 与 `awaiting_projection` 说出它在等什么，`miumiu chat` 打等待行，桌面端有标签、等投影的卡片与可撤回的排队行；等着的消息催重试（被催的尝试不计入 12 次，协调者的选择）；主人的出口是「现在重试」、「不等了」（再试一次，仍写不进去才以失败结束那一轮、不带回答，原因带清洗过的最近错误；G1 之后已在放弃的不再试、直接接着放弃）与按消息 id 撤回（撤回的文字放回输入框，协调者的选择；G2 之后附件也一起放回）；放弃时轮次已经关上的，不再把 run 记成失败。
  - C（F4、F5）：共享的对账辅助 `AttemptLedger::reconcile_from_ends`（不是主人的 actor 带证据把尝试对账为 `Interrupted`，命令 id `{actor}-{尝试 id}-{控制修订}`）；Work 图调用的名字、图 id 与交回什么各有一个家；重启时只有没结束的图挡住就绪的 Work；被重启打断的 Work 图调用由 Work 启动时按图了结（actor `recovery`），图在等决定的把问题提成回合的问题（daemon 正常停下的，问题要等主人恢复之后才出现，见下面「剩下的」）；结算回合时按同一条规则解释图调用，到不了的 `child_explains_unknown` 删掉；轮次读不出图调用记下的参数时照旧以 `UnknownEffects` 待恢复，不再报错。
  - D（F6）：组合根把 `AttemptCoordinator` 交给 `WorkDriver`；主人的回答说了什么只在 `Attention::step_observation` 映射一次；`WorkDriver::select` 开下一个回合之前，按 Work 的注意事项了结主人回答过的委派步骤的子尝试（actor `work`，经 `AttemptCoordinator::control` 发出并随即投影，工作副本放开），主人先对账了的保留主人的记录；Work 的问题在委派的一步上写明回答也会了结它的尝试（协调者的选择）。
  - 剩下的，列在下面的已知问题里：存储整体坏了时，「不等了」的放弃与下一轮同样失败，重试用完之后的放弃也写不进去、每 10 分钟再试，等投影的一轮后面的消息一直等到存储恢复，除非撤回它；放弃丢掉的回答，续用原生线程的外部驱动仍记得。Work 在主人回答之前被改规格或取消时，存疑的委派一步的子尝试照旧占着 worktree，出口只有 CLI（G3 之后只剩取消之后重开：改了规格的，与回合被暂停或正常停下打断的，调度器在开回合之前再问；G3 实施时另找到 `EnvironmentChanged` 的一条，见已知问题）。被重启打断的回合，Work 按图了结不了的仍要主人对账，回合里有图解释不了的被打断调用（没有图承载的直接调用、对不上或说不清的图调用、记录已读不出的图调用）的，对账之后 Work 仍停在 `UnknownEffects`、只能取消。daemon 正常停下（`WorkDriver::stop` 给有回合在跑的 Work 加 `AwaitingResume`）之后，启动时了结的回合提出的问题不应用，Work 以 `AwaitingResume` 待恢复，问题要等主人恢复、下一个回合照 `graph_guidance` 续跑图时才再出现（G3 之后：问委派的一步、它的子尝试仍待对账的，主人恢复之后调度器在开回合之前就问）。就绪的 Work 周期里有没结束的图、又没有续跑点时，daemon 重启让它停在 `EnvironmentChanged`、只能取消（F5 实施时找到；实时里图问审批、主人回答之后本来就会这样）。ACP agent 不跑 Work 回合，计划一行仍待定。（G2 之后另有一条限度：按消息 id 撤回排队的消息时，一行与文件占位行一模一样的输入当作附件放回。）推迟的：按类型把 MMDB 的确定拒绝当作永久（要主人同意）、内置 harness 的一轮放弃时的误导措辞、按账本回执了结图的叶子、建 Work 时拒绝跑不了 Work 的 harness；桌面端列出 Work 会话里的对账与审批另作主人的决定。
  - 没有观察到的（O10，本线也没起过真实的 agy 或 Codex 会话）：流空闲超时（300 秒）对长时间无输出的推理模型；真实模型下的内置 harness；桌面端在真实窗口里，本线加的模式脚注、等投影的卡片、排队的一行与撤回放回文字只在 `nsh test` 与 `desktop_mvp.rs` 的无头测试里跑过。本线别的新路径同样只在测试里跑过：CLI 的 `retry-projection`、`abandon-projection`、`withdraw`，Work 启动时按图了结回合，回答之后了结子尝试。
  - 格式：持久形状没变，`miumiu-runtime-v5` 与 `mmdb-content-v5` 照旧冻结，格式号没升。核对 `dd523b2` 到本条：`crates/mmdb`、`crates/miumiu-contracts`、`crates/miumiu-core` 没改；改过的 serde 类型只有 daemon 的会话视图（`SessionHarnessView` 的 `queued_request` 换成 `queued`、加 `awaiting_projection`，新的 `QueuedInputView`、`WaitsFor`、`AwaitingProjection`），它只经 HTTP 与 SSE 送出（`DaemonEventPayload::HarnessChanged` 走内存里的广播），不存；`AgentEvent`、`ControlAction` 没加变体，没有新的存储键。变的只是已有字段里的值：对账的 actor 多了 `work`（F6），不是主人的对账的命令 id 写成 `{actor}-{尝试 id}-{控制修订}`（F4，第 19 步第二遍以前写 `recovery-{尝试 id}`），ACP 的 Work 候选不再记固定的提交（F1），委派的一步效果不明时 Work 问题的文字（F6 加了「这一步的尝试若还在等核对，回答也会了结它」，今天出自 `WorkRuntime::child_question`；G4 补）。F5 在启动时以活着的图调用的操作 id（`tool/{run}/{调用}`）重发这个问题，Work 的内部转换按整个报告（含问题文字）做摘要，所以旧版本发过、不带这一句的问题重放时对不上（`IdempotencyConflict`），启动时记一条警告，这一轮不按图了结、留给主人对账；下面的重置让这种情形不会出现。
  - 切换：主人改用这一版之前一次重置数据（计划 §1 第 1 条：全部做完之后重置一次）：先 `miumiu service stop` 停下 daemon，再运行 `miumiu reset`（照提示输入 `reset`）。格式号没升，daemon 不会因格式号拒绝旧数据，但照「H 线完成」的切换，v5 的形状在 H 线中途改过，所以不论 daemon 报不报错都要重置；`config.json`、skills 与默认工作区不动。
- F7 评审后的修正之一（2026-12-26）：「H 线完成」的回顾、「H 线之后的修正做完」一条与第 23 步的已知问题都写着存储整体坏了时，等投影的一轮后面的消息「仍至多等约 85 分钟」，不对。12 次重试用完之后的自动放弃（`retry_once`）与主人的「不等了」（`end_held`）都经 `abandon_owed`（账本的 `abandon_projection`）写 run 记录、关轮次，存储坏着时同样失败，保持转为放弃中、每 10 分钟再收尾一次，没有别的东西关上那一轮，所以消息一直等到存储恢复，除非撤回它；存储恢复之后，已转为放弃的那一轮以失败结束、不带回答，只有还在投影的才写进回答。这三处与功能文档 `harnesses-and-models.md` 的队列一条（同样写「至多约 85 分钟，除非…不等了」）改正，计划 §3.5 补一句；进度里更早的历史条目照先例留着。代码不变（[H 线设计](2026-12-h-line.md) §5.9，[修正计划](2026-12-h-followups.md) §3.5）。
- F7 评审后的修正之二（2026-12-26）：计划 §4.5 列为剩下的一条没有进已知问题，F7 的收尾一条却说剩下的都列在那里：daemon 停下时 `WorkDriver::stop` 给每件有回合在跑的 Work（报告已封的除外）加 `AwaitingResume`，重启时 F5 了结被打断的回合、把图在等的决定提成回合的问题，回合结算时恢复原因不为空（`FinishRound` 只让 Work 就绪、不应用报告），问题不出现，要等主人恢复、下一个回合续跑图时才再提出。计划原写「强停」，`stop` 却是正常停下（`miumiu service stop`）走的路。已知问题加一条，「H 线完成」的回顾、收尾一条的 C 与「剩下的」、功能文档 `persistent-work.md` 的确定性恢复一条、`runtime-and-storage.md` 的 Work 一条与 H 线设计 §4.7 的 F5 说明写明这一点，计划 §4.5 改掉「强停」；这条路是读代码推出的，没有测试经 `driver.stop` 重启走过。代码不变（[H 线设计](2026-12-h-line.md) §4.7，[修正计划](2026-12-h-followups.md) §4.5）。
- G1 之一（2026-12-26，F7 之后的终审）：「不等了」照保持所在的阶段走。以前 `stop_waiting` 只读失败次数、总是先再试一次：已转为放弃的保持若放弃停在关轮次上，run 记录已是 Failed，那一试只关上轮次（以失败结束），daemon 却回 `saved`；若停在确认之前，那一试把回答写在「the answer could not be shown」的通知后面、把 run 改回 Completed；它自己那一试写进去、确认了、只是关轮次失败时，又经 `abandon_owed`（什么都不欠时一律当作放弃了）回 `given_up`，轮次却带着回答关上。现在放弃中的直接按存下的原因放弃（`given_up`）；在投影的那一试过了确认的再关一次轮次、回 `saved`，关不上时回 500、由重试接着关；重试第 12 次失败时过了确认的也不转为放弃（`known_owed`），所以「放弃中」一定是放弃本身失败过的。测试用只在测试里编译的一次性关轮次失败（`ContextCoordinator::fail_next_closes`：MMDB 没有能从本 crate 注入的写入故障，种坏数据也造不出「确认之后关轮次失败」）：`stopping_the_wait_for_an_answer_being_given_up_finishes_giving_it_up`、`an_owner_who_stops_waiting_keeps_an_answer_whose_close_failed`、`an_answer_saved_by_the_last_allowed_try_is_not_given_up`，在旧代码上都失败。计划 §3.5、已知问题与执行文档写明「放弃中」只在内存里，以及存储恢复之前重启时的两种结局；`daemon-and-clients.md` 的执行 Harness 一行改正：对账的投影失败之后交给投影重试（30 秒后再试，有消息在等时立即再试），不是留待下次启动（[修正计划](2026-12-h-followups.md) §3.5、§6）。
- G1 之二（2026-12-26，F7 之后的终审）：排队的消息等着的时候读会话失败不再被丢下。以前 `run_queued_inner` 在认领之前的读（`open_runs`、`claim_turn`，醒来时查撤回）经 `?` 返回，输入留在队首、`Pending`、没有等待者：存储恢复、那一轮关上之后它也不开始，之后的消息都以 `earlier_input` 等在它后面，直到重启或主人撤回它，与功能文档和已知问题说的「消息一直等到存储恢复」不符。现在读会话失败时等待者放开会话锁与名额、记一条警告，过一会儿再读（1 秒起成倍、最长 30 秒，队列变化、会话的一轮结束或停机提前叫醒），再读之前先查一次撤回，撤回了照旧立即结束；查撤回读不出时当作还在等；输入的行已不在（会话被清除）读作 `Claim::Lost`、结束等待；认领之后的错误照旧经 `abandon_start` 放回。先有一个不改行为的重构，把这几处读收进 `SessionAgent::claim_queued`。测试 `a_queued_message_outlives_a_failed_read_of_its_session`：输入的行读不出时对账关上那一轮，等待者仍在，行放回之后没有别的东西叫醒它，消息照样开始（在旧代码上失败）；`a_queued_message_withdrawn_while_its_session_cannot_be_read_ends_at_once`：会话的未结束轮次读不出时（只在测试里编译的 `ContextCoordinator::fail_next_open_runs`）撤回，等待 5 秒内以「cancelled」结束（不先查撤回时它一直退避）；`inbox_enqueue_replay_claim_withdraw_steps_and_recovery` 加上清除会话之后读作 `Claim::Lost`。执行文档的队列一条、功能文档与已知问题写明（[修正计划](2026-12-h-followups.md) §6）。
- G2 之一（2026-12-26，F7 之后的终审）：桌面端连按两次停止不再丢掉已撤回的消息。以前 `cancelActiveRun` 每按一次就用这一次取消的结果覆盖 `stopping`：第一次撤回了排队的消息（`withdrawn`），流的结束还没到时再按，daemon 对已撤回的输入回 `idle`，`stopping` 变成假，`runStreamingTurn` 于是不把文字与附件放回输入框（发送时已清空），还弹出「cancelled before queued input started」。现在每按一次照旧发一次取消，结果与之前的合起来，只要有一次撤回了就算撤回（不改成按过就不再发：第一次回 `idle` 或出错时，第二次仍要能取消）。测试 `a_second_stop_press_keeps_a_withdrawn_message`（`desktop_mvp.rs`，假 daemon 的流在撤回它的那次取消之后不结束，到下一次取消才结束）：文字回到输入框、没有错误提示、两次取消依次回 `withdrawn`、`idle`，在旧代码上失败。`daemon-and-clients.md` 的桌面端一条与功能文档写明（[修正计划](2026-12-h-followups.md) §6）。
- G2 之二（2026-12-26，F7 之后的终审）：撤回排队的消息只交回主人输入的文字。以前 `inbox::sent` 把入队的对话内容整个连成文字：带图片的消息交回「输入的文字」加一行 `[screenshot.png: /绝对路径]`，只有文件的消息交回 `[Attached file: 名字 (路径)]`，桌面端把它们放进输入框，`miumiu harness withdraw` 照样打印，再发出去就把占位行当文字发给模型、附件却没带上。入队的行与受理记录都没有单独存输入的文字（加字段要改冻结的 `InputEnvelope`，不改），所以 daemon 照 `/chat` 排列内容的规则读回：先一个不改行为的重构，`inbox::sent` 交回入队时的内容（`SentInput`），由 daemon 读出文字；再由 `server.rs` 的 `sent_message`（与排列内容、写文件占位行的代码在一处，占位行的写法与认法共用 `ATTACHED_FILE`）取对话内容里第一段不是文件占位行的文字，看给模型的内容有没有图片或文件占位行。回应多一个 `hadAttachments`（只走 HTTP，不存）；桌面端撤回带过附件的消息时提示附件没有放回、要重新添加（新键 `queued.attachmentsNotRestored`，中英文）。剩下的：一行与文件占位行一模一样的输入会读成附件（交回空文字、提示附件没放回）。测试：daemon 的 `a_withdrawn_message_gives_back_what_was_typed_without_its_attachments`（文字加图片、只有文件、文字加文件，三条都交回输入的文字与 `hadAttachments` 为真，在旧的读法上失败），`a_queued_message_is_withdrawn_by_the_id_it_was_sent_with` 加上纯文字时为假；`App.test.tsx` 的「只有附件的消息撤回之后没有文字、提示重新添加」（去掉提示时失败）。`daemon-and-clients.md` 的执行 Harness 一行与桌面端一条、功能文档的桌面端与 CLI 两条写明（[修正计划](2026-12-h-followups.md) §6）。
- G2 之三（2026-12-26，F7 之后的终审）：`miumiu session mode`（CLI 里设会话模式的入口，与桌面端的模式选择设的是同一个设置）的说明加上对外部 agent 的说明。以前模式一项只说「轮次在问之前做到哪一步」，`--plan` 说「只读与计划：什么都不改」，对外部 agent 不成立（agy 在计划模式下不问就写自己的计划文件，在 `default` 下有的编辑不问，H 线设计 §5.14、§5.15），与 F1 改过的桌面端脚注和 `--approve-writes` 的说明相反。现在模式一项加上与 `--approve-writes` 相同的一句（外部 agent 自己决定哪些操作要问，可能不问就改文件、跑命令，任何模式下都是；MiuMiu 只回答它问的，按这个模式），`--plan` 改为 MiuMiu 拒绝它被问到的每个改动，外部 agent 仍可能不问就改文件、跑命令，加了 `--plan` 也一样；不点名 harness。原来的「an outside agent」改为同一个说法「an external agent」。测试 `session_mode_help_says_an_external_agent_may_act_without_asking` 读两项的说明。功能文档的 `acpAgents` 一行、agy 的已知问题与 H 线设计 §11 第 10 条写明（[修正计划](2026-12-h-followups.md) §6）。
- G2 之二的评审修正（2026-12-26）：撤回排队的消息交回它的附件，不再只说带过附件。以前回应只有 `hadAttachments`，桌面端弹一条 5 秒就消失、不说是哪些文件的提示，排队的一行又从不显示消息的内容，主人记不得附了什么，附件就丢了；而 G2 之二之前放回的占位行至少写着文件名。附件一直都在给模型的内容里：`sent_message` 现在按发送的顺序读出它们（图片取路径与 `alt` 里的名字，文件由 `AttachedFile` 读回占位行，它也写出这一行，名字与路径带括号也读得对），回应的 `hadAttachments` 换成 `attachments`（`AttachmentRef`，只走 HTTP，不存），桌面端经 `restoreToComposer` 把文字与附件一起放回输入框，去掉 `queued.attachmentsNotRestored`（中英文）。剩下的：一行与占位行一模一样的输入作为附件放回，路径不在时再发得到 400。测试：`a_withdrawn_message_gives_back_what_was_typed_and_attached`（文字加图片、只有文件、文字加文件、文字加文件与图片，文件放在带括号的目录、名字带括号，交回解析过的路径、名字、类型与顺序），`an_attached_file_part_reads_back_to_its_name_and_path`；`App.test.tsx` 的「撤回把附件与文字一起放回」「只有附件的消息撤回之后放回附件、没有文字」（在旧的桌面端代码上失败）（[修正计划](2026-12-h-followups.md) §6）。
- G3（2026-12-26，F7 之后的终审）：回合被暂停或 daemon 正常停下打断、委派的一步存疑时，主人恢复之后 Work 在开回合之前问这一步。根因：暂停或 `WorkDriver::stop` 让回合的租约停下，委派的一步正在跑的 shell 被结束、以效果不明失败，这一步的子尝试待对账、占着工作副本，图挂在效果不明上；回合提出的问题存下了，但 `FinishRound` 只在没有暂停、恢复原因为空时应用报告，没有注意事项，F6 的了结（只看已回答的注意事项）无从发生；恢复之后每个回合在模型调用之前就以 `workspace_busy` 被拒，图续跑不了、问题再也提不出，出口只有 CLI，文档却说不会这样。现在 `WorkDriver::select` 在 `release_answered_steps` 之后调 `ask_steps_in_doubt`：周期里没结束的图在等的决定是委派的一步有没有发生（节点记下了子调用）、子尝试仍待对账（没有交接）时，内部转换 `AskChildDecision` 在 Work 就绪、没有问题时把这个决定提成 Work 的问题，告知话题，这一遍不派发；主人回答之后 F6 了结子尝试、下一个回合运行。按图与账本推出、不依赖回合存下的报告，所以回答之前改了规格（问题被替换）的也再问一次，Work 委派的一步存疑的已知问题只剩取消之后重开。读图、读账本或提问失败只记警告，回合照常派发并可见地失败。先有一个不改行为的重构：问题文字（`WorkRuntime::child_question`）与注意事项的写法（`transition::ask`）各有一个家。持久形状不变：`InternalAction` 只做摘要、不存，事件沿用 `ReportProposed`（事件的种类是存下的，不加）。测试：`a_delegated_step_cut_off_by_a_pause_or_stop_is_asked_about_once_resumed`（暂停一支，`driver.stop` 之后照启动恢复存储、重启调度器一支：恢复之后不调模型就问、子尝试仍待对账，回答「确认未发生」之后子尝试由 `work` 了结为 `Interrupted`、下一个回合运行；去掉 `select` 里的提问，两支都以 `Interrupted` 待恢复、模型仍只调过 2 次），`a_revision_before_the_answer_asks_about_the_step_again`（恢复之后问，改规格替换它，按新规格再问，回答之后了结、下一个回合运行；去掉提问时失败），`a_step_whose_attempt_the_owner_settled_is_not_asked_about_before_the_round`（主人先对账了子尝试的不问、下一个回合开始，主人的记录保留；不看子尝试就问时失败），`a_question_asked_before_a_round_reaches_the_works_topic`（在话题里经受理建的 Work，问了之后话题的待回答事项指名它；去掉告知时失败），转换的单测 `a_child_decision_is_asked_only_of_a_work_ready_for_a_round`。出入：任务要的「决定不再待定时不问」的反例经公开入口造不出，改为主人先对账了子尝试的一例。实施时另找到一条、没有修：这一步的命令在被结束之前改过工作副本的，回答之后下一个回合停在 `EnvironmentChanged`（写进 Work 委派的一步那条已知问题）。功能文档的运行模式与确定性恢复两条、`runtime-and-storage.md` 的 Work 一条、两条已知问题与计划 §4.5、§5.5、§6 写明（[修正计划](2026-12-h-followups.md) §5.5、§6）。
- F7 之后的终审做完（2026-12-26，G4）：协调者按客户端、投影、Work 重启、文档与架构四个方面复审了 F0 到 F7 的整段（`dd523b2..349db47`），核实了八条，由 G1 到 G4 处理（各步的提交列在计划 §6）。G1 修了投影的两条与文档的一条：「不等了」不看保持所在的阶段，可能回 `saved` 却以失败关上那一轮，或把回答写在「the answer could not be shown」的通知后面；队列的等待里读会话失败丢下排在队首的消息，那一轮关上之后什么也不开始；`daemon-and-clients.md` 说对账的投影失败之后留待下次启动，其实交给投影重试。G2 修了客户端的三条：按消息 id 撤回把附件的占位行与绝对路径放进输入框；连按两次停止丢掉已撤回的消息、弹出错误提示；`miumiu session mode` 的说明没有桌面端与 `--approve-writes` 已有的对外部 agent 的说明。G3 修了 Work 重启的一条（回合被暂停或 daemon 正常停下打断、委派的一步存疑时，子尝试一直占着工作副本，文档却说问题在恢复之后再出现），修好了，没有转为已知问题：Work 委派的一步与 daemon 正常停下的两条已知问题因此收窄，实施时另找到的一条（这一步的命令在被结束之前改过工作副本的，回答之后 Work 停在 `EnvironmentChanged`）写进 Work 委派的一步那条。G4 只改文档：F7 的格式一条与计划 §6 的 F7 补上漏掉的值（F6 改了委派的一步效果不明时的问题文字，F5 以同一个操作 id 重发它，旧版本发过的问题重放不了、留给主人，重置盖住它）；「H 线完成」回顾里已知问题的一句照 G1 到 G3 改，与已知问题一致（Work 委派的一步只剩取消之后重开，正常停下之后委派的一步在开回合之前就问，加上 G1、G3 实施时找到的残余与 G2 留下的限度）；已知问题加上 G2 留下的限度；「H 线之后的修正做完」一条的 B 与「剩下的」、H 线设计 §4.4 的限度、§4.7 的 F5 说明与 §5.9 的「不等了」加上 G1 到 G3 之后的说明，§3.9 第 12 步「投影留待下次启动」加上后来交给投影重试的说明（与 G1 改正的 `daemon-and-clients.md` 同样过时），功能文档的队列一条写明撤回也放回附件；计划的状态、§1 第 4 条与 §6 补上 G1 到 G4。没有观察到的照旧（O10）：G1 到 G3 的新路径（「不等了」按阶段走、队列的再读、撤回放回附件、连按两次停止、开回合之前的提问）只在测试里跑过，桌面端的只在 `nsh test` 与 `desktop_mvp.rs` 的无头测试里。格式：G1 到 G3 同样没改持久形状，`miumiu-runtime-v5` 与 `mmdb-content-v5` 照旧冻结，格式号没升。核对 `349db47..2e277d6`：`crates/mmdb`、`crates/miumiu-contracts`、`crates/miumiu-core` 没改；新加的 `InternalAction::AskChildDecision` 只做摘要（`InternalAction` 只派生 `Serialize`、不存），事件沿用 `ReportProposed`；撤回回应的 `attachments` 只走 HTTP；`inbox::sent` 交回的 `SentInput` 与 `Claim::Lost` 不是 serde 类型；文件占位行改由 `AttachedFile` 写出，写出的字与以前相同。变的只是已有字段里的值：G3 的提问用新的操作 id（`ask/{run}/{执行}/{Work 修订}`，记进 Work 的操作记录与事件的 `operation_id`），身份以 `ask/` 开头，与已有的操作身份不重。切换照旧：改用这一版之前一次重置（先 `miumiu service stop`，再 `miumiu reset`）。代码不变（[修正计划](2026-12-h-followups.md) §6）。
- H1 之一（2026-12-26，G 步评审留下的小处）：所有并发槽都在跑回合时，调度器照样问存疑的委派步骤、了结主人回答过的步骤。根因：`schedule` 只在有空槽时调 `select`，`release_answered_steps` 与 `ask_steps_in_doubt` 又只在 `select` 里，所以恢复了的 Work 的问题要等别的 Work 的回合让出槽才出现，其间 daemon 重启，就绪的 Work 周期里有等决定的图、又没有续跑点，就以 `EnvironmentChanged` 待恢复、只能取消。现在两者合在 `steps_clear`，槽满时每一遍对不在槽里的就绪 Work 跑一次（`clear_steps_while_full`）；先有一个不改行为的重构，「这一步的尝试仍待对账」的判断只写在 `AttemptRecord::awaits_reconciliation`（账本的 `reconcile_from_ends` 与调度器的两处共用）。持久形状不变。测试 `a_step_in_doubt_is_asked_about_and_released_while_every_slot_runs`：上限 1，另一件 Work 的回合停在模型调用里占着槽，恢复的 Work 照样被问、回答之后子尝试由 `work` 了结，都不多一次模型调用（未修的代码上 Work 一直停在就绪）（[修正计划](2026-12-h-followups.md) §5.5、§6）。
- H1 之二（2026-12-26，G 步评审留下的小处）：投影的保持只给让结果仍欠着的尝试计数。根因：`retry_once` 在到点的尝试失败时先计数（`note_failure`：账本已不待投影时也照样加一），再看结果还欠不欠，所以某次尝试把回答写进去、确认了、只差关轮次时，之后关轮次每失败一次次数照样加一，回答已在对话里，卡片与 `miumiu chat` 的等待行却写着「13 of 12 tries failed」、回答没能写进去。现在先看 `known_owed`：不再欠着（或读不出账本）的不计数，关轮次按之前的次数的等待再试（12 次用完之后每 10 分钟，与以前相同）；`note_failure` 读到已不待投影的也不再加一。持久形状不变。测试 `a_saved_answer_whose_close_keeps_failing_counts_no_more_tries`：最后一次允许的尝试写进回答、关轮次失败，10 分钟后到点的关轮次又失败，视图的失败次数两次都是 11、不在放弃，主人不等了得到 `saved`（未修的代码上第一次之后就是 12、再一次 13）（[修正计划](2026-12-h-followups.md) §3.5、§6）。
- H1 之三（2026-12-26，G 步评审留下的小处）：投影重试已保持的结果，观察、对账与启动收尾不再在它旁边自己投影，改为催它。根因：`project_reconciliation`（`miumiu harness observe` 经 `refresh_observation`、主人的对账与取消、`restore` 都经它）在 pass 锁下照样 `project_decided`，碰上重试正在放弃的保持时，它把回答写进去、确认，关轮次再失败，保持仍标着放弃中、却什么都不欠，主人「不等了」时回 `given_up`，轮次却带着回答关上。现在重试为这个确切的键保持着结果时，它在锁下催重试（`ProjectionRetry::hurry_held`，不记为有输入等过）、返回成功，由重试照保持所在的阶段立即一试；重试没保持的键照旧（计划 §3.4 B2 允许的「对重试已保持的键改为催它」）。持久形状不变。测试 `an_observation_leaves_a_held_outcome_to_the_projection_retry`：主人不等了、放弃因 run 记录读不出而失败，记录读回、下一次关轮次会失败时 observe：什么也没投影、仍欠着、仍在放弃；被催的重试随即以失败结束那一轮、不带回答，原因是主人不等了（未修的代码上 observe 把回答写进去、关轮次失败、报错）（[修正计划](2026-12-h-followups.md) §3.4、§3.5、§6）。
- H1 之四（2026-12-26，只改测试）：补上 G1 没测到的一支：「不等了」自己那一试写进回答、关轮次失败、再关一次又失败时（`close_held` 失败），主人得到错误，轮次仍开着，什么也没放弃，保持仍在投影、可以催，再按一次「不等了」得到 `saved`（`an_owner_whose_stop_cannot_close_a_saved_answers_turn_may_stop_again`）。`a_queued_message_withdrawn_while_its_session_cannot_be_read_ends_at_once` 不再靠睡 300 毫秒：注入有限次的 `open_runs` 失败，等到等待者确实读失败过一次（只在测试里编译的 `ContextCoordinator::open_runs_failures_left`）再撤回，以前等待者还没再读就撤回时测试照样通过、测不到它要测的。代码不变（[修正计划](2026-12-h-followups.md) §6）。
- H1 之五（2026-12-26，只改测试）：同一个周期里两步委派先后存疑：`a_second_step_in_doubt_in_a_cycle_is_asked_about_before_any_round`，暂停打断第一步的命令，恢复之后调度器问它，回答了结它的尝试，下一个回合委派第二步，暂停又打断它的命令；恢复之后调度器在任何模型调用之前问第二步（第一步的图与问题在同一个周期里不挡它），回答了结它，下一个回合运行。命令只写仓库忽略的标记文件（测试的仓库加了 `.gitignore`），用它们认出第二条命令在跑（周期的外部写标记只认得出第一条）；测试辅助 `cut_off_work` 拆出 `cut_the_running_step`，在同一个调度器上再打断一次。出入：任务要的是两步同时存疑、一遍里先了结第一步再问第二步，在一个工作副本上造不出：委派的一步存疑时它的回合随之结束（探针：第一步超时存疑之后回合没再调用模型），存疑的子尝试又以 `workspace_busy` 挡住别的步骤的尝试（`acquire_lease` 对没有父子链、都不是计划模式的同一工作区一律拒绝），所以按先后两步写。代码不变（[修正计划](2026-12-h-followups.md) §5.5、§6）。
- H1 之六（2026-12-26，只改测试）：给 G3 实施时找到、没有修的限度留一个回归锚点：`a_step_cut_off_after_writing_a_tracked_file_leaves_its_work_at_environment_changed`，委派的一步的命令改了受版本管理的文件（`value.txt`）之后被暂停打断，这次改动没有被确认（`confirm_effect` 只在命令成功时跑），主人回答「确认已发生」，子尝试照样由 `work` 了结，下一个回合在模型调用之前准备工作副本时失败，Work 以 `EnvironmentChanged` 待恢复；H1 之五的命令只写仓库忽略的文件，下一个回合照常，是它的对照。已知问题里「没有留测试」一句改为指向它。代码不变（[修正计划](2026-12-h-followups.md) §5.5、§6）。
- H1 之七（2026-12-26，H1 之三评审后的修正）：`project_reconciliation` 只把重试会投影的结果留给重试。根因：H1 之三对重试保持着的键一律催重试、返回成功，但重试只投影 harness 的结果（`project_owed` 经 `decided_for_harness`，要求不绑定 Work 回合）；回合的结果在自己的投影失败之后也交给重试（`project_reconciliation` 失败时不问是谁的），重试第一次尝试时什么也不投影就放下它，所以这段时间里的观察或对账得到成功、回合主人却没收到结果。现在只在重试保持着、`decided_for_harness` 也有它时才催（`AttemptCoordinator::leave_to_retry`），别的照旧自己投影。持久形状不变。测试 `an_observation_projects_a_held_rounds_outcome_itself`：重试保持着一个回合的已决定结果，observe 照样交给回合主人、投影完成（H1 之三的代码上回合主人什么也没收到）；回合主人一例的夹具抽成 `reconciled_round`（[修正计划](2026-12-h-followups.md) §3.5、§6）。
- H1 之八（2026-12-26，H1 之二评审后的修正）：投影的保持不计数的失败照样让等待加倍。根因：H1 之二让回答已写进去、只差关轮次的失败（与读不出账本的那次）不计数，再按之前的次数的等待再试，等待因此不再增长：实时收尾关轮次失败时交来的保持从 0 次起，关轮次一直失败就每 30 秒试一次、每次一条警告，一直撞着坏了的存储（以前按 1、2… 次成倍等到 10 分钟）；读不出账本时的警告也误说回答已写进去。现在保持另记只在内存里的不计数次数（`FailedTries::uncounted`），等待按计数与不计数之和；`count_failure` 按 `owed_projection` 的三种结果分开处理，读不出账本写自己的警告。显示的失败次数照旧不增加，持久形状不变。测试 `a_saved_answers_close_that_keeps_failing_waits_longer_each_time`（关轮次两次失败，等待 2 分钟、再 4 分钟）与 `a_projection_whose_ledger_cannot_be_read_waits_longer_each_time`（账本读不出的那次之后等 2 分钟）：在 H1 之二的代码上都在 1 分钟后就再试（[修正计划](2026-12-h-followups.md) §3.5、§6）。

- 已知问题（未修）：
  - Codex 的写与调控制 API 暴露：主人 2026-12-25 确认接受（计划模式以外 Codex 不问就调用的主人 MCP server 写得到数据根目录，`full-access` 下 Codex 的命令也写得到，读得到能力文件就能调 daemon 的控制 API），这是已知的、接受的风险，不再待定（[H 线设计](2026-12-h-line.md) §0.4、§11 第 9 条）。
  - 流空闲超时（300 秒）没有对长时间无输出的推理模型做过实测。
  - agy 的 `default` 模式不是每个编辑都请求权限（第 25b 步验收实测）：主人 2026-12-25 确认接受（设计 §11 第 10 条的甲，O8），这是已知的、接受的风险，不再待定。工作区在临时目录（`$TMPDIR`）下时，工作区里与工作区上一级目录里各一处编辑，agy 不问就写了，MiuMiu 只在做完后看到它的工具调用；家目录里的编辑它问了。所以对这类编辑，`auto-accept-edits` 的工作区包含检查不运行；`approval-required` 没在真实的 agy 上跑过，推断它的「编辑都问」同样不成立。agy 按什么决定问不问没有核实：只在临时目录下不问，还是在工作区附近不问（那样的话真实工作区旁边的别的仓库也可能不问就被改），都与观察相符；工作区不在临时目录下时，工作区里与工作区旁边的编辑问不问都没有观察。桌面端模式选择的各档提示说的是 MiuMiu 怎样回答 agent 问的；F1 在它们下面加了一句对所有外部 agent 都成立的脚注（外部 agent 自己决定哪些操作要问，可能不问就改文件、跑命令，计划模式也一样；MiuMiu 只回答它问的），CLI 的 `--approve-writes` 与 `miumiu session mode`（G2）的说明同样写明（[H 线设计](2026-12-h-line.md) §5.15、§11 第 10 条）。另外，拒绝 agy 的一个请求时它不再做这一轮剩下的事、不给回答就结束，这一轮以失败结束（失败的原因与 `miumiu approve --decline` 的说明写明了这一点）。
  - ACP agent 不跑 Work 回合（限度）：研究回合在 ACP 上总在计划模式下跑，D1 把它对到 agy 的 `plan`，而 agy 在那个模式下先交一份计划、等用户确认，交不出回合要的 JSON 报告，每个回合以「invalid work report」失败、照样花掉活跃时间与 agy 的额度。主人 2026-12-25 决定先停用（O9），F1 落实：ACP 驱动的探针对每个 Work 回合报不可用（不只 agy，协调者的实现选择：agy 是唯一的 ACP 条目）。固定 ACP agent 的研究回合在路由被挡（候选写 `an ACP agent runs no Work round`），不拉起 agent，Work 以 `Interrupted` 待恢复、等主人取消或改规格；只是偏好它的回合由别的 harness 跑。经 `miumiu work create --harness`、`work revise` 或 `work reopen --spec-file` 把 agy 钉在 Work 上照样建得出来，之后每个回合都这样被挡；建 Work 时拒绝跑不了 Work 的 harness 是新的设计，推迟。研究 Work 因此少了 Codex 以外唯一的外部 agent。计划一行对到 agy 的 `plan` 还是 `default` 仍待定（设计 §11 第 11 条；后者靠判定拒绝一切写与命令，前提是 agy 在 `default` 下每个改动都先请求权限，第 25b 步看到它对工作区里与工作区上一级目录里的编辑（都在临时目录下）并不请求），重新打开之前先问主人（[H 线设计](2026-12-h-line.md) §5.14，[修正计划](2026-12-h-followups.md) §2.5）。
  - 第 23 步之后，一轮的结果在等投影重试时（尝试已结束、租约已放开，只是回答还没写进对话），会话里的新消息在队列里等那一轮关闭；这是第 23 步带来的退步：会话一次只开一轮，那一轮要到投影写进去才关，以前这种消息照常开始。F2、F3 之后等待已说明（会话视图的 `queued[].waits_for` 与 `awaiting_projection`，桌面端的标签与卡片，`miumiu chat` 的等待行），会被催（等着的消息让重试立即再试），主人也有出口（「现在重试」；「不等了」：已在放弃的直接放弃，否则再试一次，仍写不进去才以失败结束那一轮、不带回答；按消息 id 撤回排队的消息）。剩下的：存储整体坏了（下一轮也写不进去）时，「不等了」的放弃与下一轮同样失败，重试用完之后的放弃也写不进去、每 10 分钟再试，所以消息一直等到存储恢复，除非撤回它（等着的时候读不出会话也不会丢下它：它过一会儿再读，最长隔 30 秒，G1）。存储恢复之后，下一次尝试（到点的，或被催的）就关上那一轮：重试还没用完的写进回答；已转为放弃的（12 次用完，或「不等了」失败过）以失败结束那一轮、不带回答（回答已经写进去、只差关轮次的不会转为放弃，G1）。「放弃中」只在内存里：存储恢复之前 daemon 重启的，放弃停在确认之前的由启动的重放照常再投影，写得进去就带着回答关上那一轮（可能跟在放弃写下的「the answer could not be shown」通知后面），这是有意的旧行为；已过确认、只差关轮次的，启动巡检按尝试自己的结局关上那一轮（例如 Completed），不带回答，run 记录却是 Failed、通知仍在，轮次与 run 记录不一致（G1 实施时用一次性的探针看到，没有留测试）。回答已经写进去、只差关轮次的保持，卡片与等待行照旧说回答没能写进对话、「不等了」会结束那一轮而不带回答（主人不等了其实得到 `saved`），视图不分这两种；失败次数在这种保持上不再增加（H1）。放弃丢掉这一轮的回答，续用原生线程的外部驱动仍记得它，与对话分叉（任何放弃都如此）。推迟：按类型把 MMDB 的确定拒绝当作永久、第一次失败就放弃（要主人同意），内置 harness 的一轮实时写出了回答、放弃时仍写「the answer could not be shown」的误导措辞（[H 线设计](2026-12-h-line.md) §4.6、§5.9，[修正计划](2026-12-h-followups.md) §3.4、§3.5）。
  - 按消息 id 撤回排队的消息（桌面端排队的一行的「撤回」、`miumiu harness withdraw`）时，daemon 照 `/chat` 排列内容的规则从入队的内容读回输入的文字与附件（`server.rs` 的 `sent_message`）：入队的行与受理记录都没有单独存输入的文字（加字段要改冻结的 `InputEnvelope`），所以一行与文件占位行 `[Attached file: 名字 (路径)]` 一模一样的输入会读成附件、作为附件放回，那个路径不在时再发得到 400（G2 留下的限度；这个窗口在发的消息按停止撤回时，桌面端放回的是它自己留着的文字与附件，不受影响）（[修正计划](2026-12-h-followups.md) §6）。
  - Work 委派的一步存疑、主人没有回答它时，它的子尝试照旧占着 worktree（F6、G3 之后剩下的）：主人回答 Work 的问题会同时了结子尝试（O11）；Work 没有问题在等、图仍在等这一步、子尝试仍待对账时，调度器在开回合之前把这个问题交给主人（G3：回合被暂停或 daemon 正常停下打断、恢复之后，或回答之前改了规格），所以只剩 Work 在回答之前被取消（之后在同一个环境上重开，新周期不看旧周期的图）时没有回答可依，下一个回合以 `workspace_busy`（指名子尝试）失败、Work 以 `Interrupted` 待恢复，出口仍只有 `miumiu harness … reconcile`：桌面端不列 Work 的会话，列出 Work 会话里的对账与审批另作主人的决定。另外（G3 实施时找到，没有修）：这一步的命令在被结束之前改过工作副本的（例如写了一个文件），这次改动没有被确认（`confirm_effect` 只在命令成功时跑），回答之后子尝试照样了结，下一个回合却在准备工作副本时失败（「checkout differs from its last confirmed effect」），Work 以 `EnvironmentChanged` 待恢复，恢复与重试都去不掉它，只能取消；G3 的一次探针（暂停时 shell 已写了一个文件）看到了这一点，H1 留了测试 `a_step_cut_off_after_writing_a_tracked_file_leaves_its_work_at_environment_changed`（命令改了受版本管理的文件，主人回答「确认已发生」之后 Work 停在 `EnvironmentChanged`；仓库忽略的输出不算，工作副本照旧是最后确认的版本）；没被忽略的新文件同样算是读代码推出的（工作副本的摘要含 `ls-files --others --exclude-standard`）【推断】，命令超时的情形（F6）是读代码推出的【推断】（[H 线设计](2026-12-h-line.md) §4.4、§4.7，[修正计划](2026-12-h-followups.md) §5.5）。
  - 被重启打断的回合，Work 启动时按图了结不了、仍要主人对账的（F5 之后剩下的）：回合尝试还等着没有图承载的动作（直接的 `project_write`、`shell`、`work_save_artifact`），Work 对不上的图调用（续跑的目标不在、图的主人或周期对不上），图说不清（有跑着的节点、悬挂之外还有效果不明的节点或未结的效果回执），或回合在 daemon 之外跑。实时里图已建成之后报错、图又说不清的 `work_graph` 也要主人对账。主人对账之后，回合结算按同一条规则解释图调用：轮次里的调用只有说得清的图解释的图调用的，Work 只以 `Interrupted` 待恢复、重试即可；还有没有图承载的调用（直接的 `project_write`、`shell`、`work_save_artifact`）被打断、没有结果，图调用的图说不清的，或轮次已读不出图调用记下的参数的（调用或它的来源被清除、会话已过期），Work 以 `UnknownEffects` 待恢复，恢复、重试与改规格都清不掉它，只能取消。主人自己对账的回合，轮次里那个图调用留着未配对调用的说明（「重试之前先对账」的意思），模型可能读错，这条角落的路接受。推迟：叶子的账本回执已落、节点的提交丢了时按回执了结它（今天图的恢复照样问）（[H 线设计](2026-12-h-line.md) §3.3、§4.7，[修正计划](2026-12-h-followups.md) §4.5）。
  - 被重启打断的回合由 Work 启动时按图了结、图在等主人决定时，daemon 若是正常停下的（`miumiu service stop`），问题不在启动时出现（F5 之后剩下的，G3 收窄）：`WorkDriver::stop` 给每件有回合在跑的 Work（报告已封的除外）加 `AwaitingResume`，回合结算时恢复原因不为空，了结提出的报告只让 Work 就绪、不应用，Work 以 `AwaitingResume` 待恢复，话题里没有这个问题。图在等的是委派的一步有没有发生、这一步的子尝试仍待对账时，主人恢复之后调度器在开回合之前就问（G3，上一条）；别的决定（审批步骤，图的工具叶子效果不明）仍要等下一个回合照 `graph_guidance` 续跑图时才再提出（图没结束时回合交不了别的报告），依赖模型照做；恢复之后、下一个回合排上之前 daemon 又重启的，见下一条。进程意外退出时不经 `stop`，问题在启动时出现。审批与工具叶子这两种是读代码推出的【推断】：G3 的测试经 `driver.stop` 重启走过的只有委派的一步，而且那一轮在停下时跑完、没有被打断（[修正计划](2026-12-h-followups.md) §4.5）。
  - 就绪的 Work 周期里有没结束的图、又没有续跑点时，daemon 重启就让它以 `EnvironmentChanged` 待恢复，没有东西去掉它，只能取消（F5 之一只让已结束的图不挡）：例如图问审批、主人回答之后，或启动时了结的回合的图停在两步之间、主人重试之后，下一个回合排上之前 daemon 又重启。实时里图问审批、主人回答之后同样如此（[修正计划](2026-12-h-followups.md) §4.5）。

## 1. 目标形态

```text
Clients (desktop TSX / CLI)  ──HTTP/SSE──▶  daemon（只做协议适配）
                                              │
                    composition root（编译期装配，唯一构造位置）
                                              │
  ┌───────────── Harness 层 ───────────────────────────────────────────┐
  │ run_agent_call ─▶ AttemptCoordinator ─▶ HarnessDriver               │
  │                     │ 权限：RuntimeMode/InteractionMode（参照 T3）   │
  │                     ├─ BuiltinDriver（内置 agent loop + 工具）       │
  │                     ├─ AcpDriver（每个外部 agent 是一条配置）         │
  │                     └─ CodexDriver（原生 app-server 协议）           │
  │ 调用方：聊天轮次、Work 回合、delegate、图 Agent 节点                  │
  └─────────────────────────────────────────────────────────────────────┘
                                              │
  MMDB：StateStore（执行状态）+ Database（历史/轮次/记忆），每个事实一个写入者
```

- **持久化**：运行产生的一切都进 MMDB，每个事实只有一个写入者。用户编写的东西仍是文件：`config.json`、skills、密钥、git worktree。两个根目录保留，用现有的幂等 outbox 衔接。
- **记忆**：一种记录 `Memory { kind: Knowledge | Personal, scope: 全局 | 项目, statement, sources }`，来源钉在历史原始记录上，不复制原文。
- **扩展**：编译期 trait 接口加组合根装配（§2），不做运行时插件。

## 2. 扩展点（编译期接口）

规则：每个接口由一个模块拥有；新增实现只在组合根装配；测试替身算第二个适配器（AGENTS.md）。「现有实现」按 `rg 'impl <Trait> for'` 统计【代码】。下表中「新增一个」指新增一种实现需要改动的地方。

| 扩展点 | 位置 | 现有实现 | 新增一个 | 处理 |
| --- | --- | --- | --- | --- |
| 模型客户端 `ModelClient` | `crates/miumiu-contracts/src/model.rs:580` | `AnthropicModel`、`OpenAiResponsesModel`（含 Codex 订阅模式）、`MockModel` 等测试替身 | 一个 impl 加 provider 描述表的一行 | 保留，作为 provider 的唯一接口 |
| Provider 包装 `ProviderModel` → `LlmAdapter` | `contracts/src/model.rs:72`、`src/llm/providers/mod.rs:89` | `ProviderModel` 有 3 个包装（Anthropic/OpenAi/Codex Adapter）；`LlmAdapter` 是对它的泛型实现，另有 2 个测试替身 | — | 合并进 `ModelClient`：两层叠在同一个变化点上；测试替身改用 `MockModel`（llm-2） |
| 模型路由 `LlmRouterTrait` | `src/llm/router.rs:228` | `LlmRouter` 与 3 个测试替身 | — | 保留（测试替身是真实的第二个适配器） |
| Harness 驱动 `HarnessDriver` | 新增，替代 `src/harness/drivers/mod.rs` 的 `ExternalDriver` 枚举和 coordinator 里的分支 | Builtin、ACP、Codex app-server | 实现 trait 并在组合根注册；新增一个 ACP agent 只需加配置 | 新增。这是「换一种方式跑 agent 回合」的唯一接口 |
| 工具 `ToolHandler` | `src/tools/types.rs:167` | 内置工具、MCP 工具、skill 脚本 | 实现 trait 并在 `ToolRegistry` 注册 | 保留。由 `ToolRegistry` 在注册时校验名称和 schema |
| 记忆提炼 `MemoryDistiller` | 新增，替代 `MemoryInference`（`contracts/src/memory.rs:545`，生产实现 `LlmMemoryInference` 从未被调用）和只在测试中实现的 `ModelCompletion` | LLM 提炼器、测试替身 | 实现 trait | 新增 |
| 话题路由 `TopicClassifier` | `src/runtime/topic/router.rs:106` | `LlmTopicClassifier`、`RuleTopicClassifier` | 实现 trait | 保留 |
| 图节点执行 `GraphNodeExecutor` | `contracts/src/graph/executor.rs:71` | `RuntimeGraphExecutor` 与多个测试替身 | 实现 trait | 保留；节点改为有类型（§5 H5） |
| 图规划 `GraphPlanner` | `contracts/src/graph/planner.rs:90` | `LlmGraphPlanner`（Work goal 模式）与 2 个测试替身 | 实现 trait | 保留，只给 Work 用 |
| 执行授权 `ExecutionAuthority` | `contracts/src/execution.rs:42` | 只有 `WorkAuthority`，没有测试替身 | — | 与 AGENTS.md「单一实现不设接口」冲突。H3 若需要第二种授权（聊天或 agent 调用）就保留并收窄，否则并入 Work |
| 编译期装配 `Bundle` | `src/composition/bundle.rs:59` | standard、minimal、research | 一个 impl 加 Cargo feature | 保留；条件编译收回组合根 |
| 桌面宿主 `DaemonHost` | `crates/miumiu-native/src/lib.rs:34` | `LocalDaemonHost`、测试替身 | 实现 trait | 保留 |
| Agent loop `AgentLoop`/`LoopTurn` + `Bundle::agent_loop` | `contracts/src/agent_loop.rs:14-23` | `BuiltinLoop` 与 2 个测试替身；`LoopTurn` 只有 `BoundTurn`；没有任何 bundle 覆盖 `agent_loop` | — | 删掉 `Bundle::agent_loop` 钩子：「换一种方式跑 agent 回合」由 `HarnessDriver` 承担。`AgentLoop` 本身是否保留为 `BuiltinDriver` 的内部接口，在 H1 时按测试替身是否还有用决定（H1 第 6 步删除，替身测的边界改经公开入口 `run_agent_with_model` 测） |
| 权限策略 | 新增模块（纯函数，不设 trait） | — | — | 模式到行为的映射是数据（每个 ACP agent 一张表），不需要多态 |
| 存储 | MMDB | — | — | 固定，不设存储 trait |

目前每次扩展都要改好几处（散弹式修改），这几处要收拢：
- 新增 provider：要改 `bundle.rs:122,148` 的字面量、`COMPILED_PROVIDERS`，以及 `miumiu-native/src/host.rs:291-302` 里复制的一份 provider 元数据。
- 新增外部 agent：要改 `coordinator.rs:98-101`、`routing.rs:107`、`ledger/mod.rs:383-386`。
- 新增工具：`registry.rs:98-106,131` 和 `agent_loop.rs:715-718` 里写死了工具名。

## 3. 权限模型（参照 T3 Code）

### 3.1 T3 Code 的做法【文档】

出处：`pingdotgg/t3code` @ `bf9fc43`，MIT 许可。

- **四档运行模式**（`packages/contracts/src/providerPolicy.ts`）：`approval-required` < `auto-accept-edits` < `auto` < `full-access`，有序比较，默认 `full-access`。
- **交互模式**：`default` 或 `plan`。
- **请求类型**：`command`、`file-read`、`file-change`、`mcp-elicitation`、`permission`。
- **审批决定**：`accept`、`acceptForSession`、`acceptAlways`、`decline`、`cancel`。
- **模式回退与上限**（`RuntimePolicy.ts` 的 `providerRuntimeMode`、`refuseAboveCeiling`）：provider 不支持所选模式时回退到 `approval-required`；可配置的上限 `maxRuntimeMode` 会拒绝高于它的模式，包括重启后恢复的运行。
- **ACP 请求的判定**（`packages/provider-acp/src/server/clientPolicy.ts` 的 `acpOperationDisposition`、`acpMutationStaysInWorkspace`、`makeAcpClientPolicyGrants`），结果分为 allow、ask、deny：
  - 读、搜索、思考：直接允许。
  - `approval-required`：其余操作一律询问。
  - `auto-accept-edits`：编辑、删除、移动只有在所有路径都落在工作区根目录内时才自动允许；路径先按符号链接解析成规范路径，解析不出的路径不会被批准。其余操作询问。
  - `full-access`：允许。
  - 执行命令的批准按回合或按会话记录。
- **各 agent 的映射**：
  - Codex：approvalPolicy 加 sandbox，从 `untrusted`+`readOnly` 到 `dangerFullAccess`（`CodexAdapter.ts` 的 `codexRuntimeModeTurnDefaults`）。
  - Claude：permissionMode，plan 对应 `plan`，其余依次是 `default`、`acceptEdits`、`auto`、`bypassPermissions`（`ClaudeAdapter.ts` 的 `permissionModeForClaudeRuntimePolicy`）。
  - Antigravity：ACP 会话模式 `default`、`auto_edit`、`auto`、`yolo`（`AntigravityAcpSupport.ts` 的 `antigravityPermissionMode`）。
- **T3 自己的接入方式**：Codex 走它原生的 app-server 协议，Claude 走 Agent SDK，只有 Antigravity 等其它 agent 走 ACP。

### 3.2 MiuMiu 的设计

- **类型**：在 contracts 里定义 `RuntimeMode` 和 `InteractionMode`，取值与排序和 T3 相同。
- **作用范围**：模式按会话设置，话题继承；也可以按 Work、按单次 agent 调用设置。子调用的模式不能高于父级。config 的 `maxRuntimeMode` 是全局上限。内置 harness 的聊天默认 `full-access`，与 T3 一致，也等同于现状：聊天轮次不设置 `approve_writes`，内置工具执行不经审批【代码】。外部 agent 和无人值守运行（Work）的默认模式另定（§9 第 4 问）：今天外部 agent 只能对固定提交做只读审阅，`full-access` 会让它们在真实工作区里不受限地写，这不是现状。
- **能力与审批分开**：FeatureProfile 决定有哪些工具（能力上限），RuntimeMode 决定用工具时要不要问。
- **内置 harness 怎么用这些模式**：按 `ToolEffectContract` 判定。
  - `plan`：只暴露 `pure` 和 `read_only` 工具。
  - `approval-required`：只读工具直接用，其余询问。
  - `auto-accept-edits`：工作区内的文件编辑直接用，shell 和其它写操作询问。
  - `full-access`：全部直接用。
  - 内置 harness 没有独立的自动审阅者，所以不支持 `auto`，按 T3 的规则回退到 `approval-required`。
- **ACP 怎么用这些模式**：
  - 每个 agent 在配置里带一张「模式 → 会话模式」表，会话开始时用 `session/set_mode` 设置。
  - agent 没有对应的会话模式时，照 T3 的做法停在会询问的模式（例如 `agy` 的 `default`），由我们回答它的权限请求。T3 的注释写明 `agy` CLI 拒绝 `yolo` 和 `auto_edit`（`AntigravityAcpSupport.ts` 的 `antigravityPermissionDisposition` 上方）。
  - 只有当 agent 实际会比请求的模式更宽松时才拒绝运行。
  - 收到 `session/request_permission` 时，用移植自 T3 的 Rust 判定函数回答 allow、ask 或 deny；ask 进入 harness 账本的审批队列（复用现有的 `ApprovalPhase`）。
- **审批决定**：先支持 `accept`、`acceptForSession`、`decline`、`cancel`；`acceptAlways`（持久化规则）推迟。
- **与模式无关的固定限制**：
  - 内置**文件工具**一律拒绝读写 MiuMiu 数据目录和已知凭据路径；Work 编码回合的 cwd 是该 Work 自己的 worktree。
  - 内置 **shell** 目前没有任何约束（`/bin/sh -lc`，`src/tools/process.rs:142-152`），它能读到 `config.json` 里的 API key。H2 中参照 Codex 的 Seatbelt 策略用 `sandbox-exec` 限制它（拒绝读数据目录和凭据）。密钥留在本地文件里（2026-12-18 决定，不用 Keychain）。
  - **ACP agent** 只受它自身的沙箱和所选模式约束，MiuMiu 管不到它的文件写入。
- **会被替代的代码**：`HarnessSelection` 和 `AttemptScope` 里的 `read_only`、`approve_writes` 标志；`routing.rs:205-213` 对外部 agent 的只读限制；`work/harness.rs:67-68` 对编码 Work 的排除。上一版计划里「外部 agent 只读导出、只在 Work worktree 写」的默认值作废，改为由模式决定。
- **风险**【文档】：ACP 适配器的编辑直接写盘，在 auto 和 full 模式下不会请求权限，这一点与 T3 相同。

## 4. MMDB 线

- **M0**（属于 Phase 1）：修好 StateStore 乐观锁：比较时把已删除记录当成不存在（`crates/mmdb/src/state.rs:272-280`）。
- **M1 删除不改磁盘格式的部分**（属于 Phase 2，明细见 §6）：
  - `src/` 一侧的 Dream/Lawyer 管线：`src/memory/{pipeline,inference,sources,recall}.rs`、memory worker、`TaskType::MemoryDream/MemoryLawyer` 及路由信任同步。config 中多余的 `memory_dream`、`memory_lawyer` 路由键要清理或被忽略。
  - 导入产物的 daemon 路由和 CLI 命令；
  - 证据提案、任务、导出等运维 CLI。
  - 这些代码在生产中不运行，删掉后既不改变磁盘格式，也不影响 agent 现在的召回。
  - 保留：harness 执行产物、桌面端每轮的工作区产物（这两样和「导入产物」不是一回事）。
- **M2 轮次**（设计 2026-12-18 定稿；按现状代码核对后修正了原提议的两处假设）：
  - **mmdb 轮次信封**：`HistoryInput.turn` 取 `Continue`、`Open { kind }`、`Close { outcome }`，只占一条记录的轮次（会话清空、处置、Work 回执、直接调用工具）用 `Once { kind, outcome }`。
    - 每个会话维护「未结束轮次」索引（键 `(会话, run)`）和每轮的工具调用索引；轮次关闭后，状态、错误、用量和耗时只存在 `Close` 记录里。
    - 写入规则：`Continue` 记录必须属于一个未结束的轮次，写入者是开轮次的 run，或它的直接父 run 开了这一轮。同一会话允许多个未结束轮次，「一次只开一轮」等 H3 子会话之后再加（H 线第 23 步已加：`Open` 遇到别的 run 的未结束轮次返回 `SessionBusy`）。
  - **原提议要改的两处**：
    - delegate 的图 run 现在没有父 run（图的 `parent_run_id` 只能指向另一个图 run）。改为图 run 另记「调用它的 run」，作为历史记录的父 run，图的叶子工具调用因此写进聊天轮次；agent 节点照旧开自己的一轮。调用方的轮次已关闭时，图写不进去，启动恢复直接取消这类图。
    - 聊天轮次的最终状态（含 Cancelled、Interrupted）今天只在 `runtime.conversation_turns` 里。必须先让 `close_turn` 把状态写进 mmdb，再删这个命名空间。
  - **`ContextCoordinator` 是唯一开、关轮次的地方**：`close_turn` 的事件 id 固定为 `{run}:close`，来源也固定为该 run，实时路径、账本重放、Work、启动恢复调用它时内容一致，重复调用幂等。
  - **启动恢复只遍历未结束的轮次**：补齐未结束的 assistant 消息，给没有结果的工具调用写 `EffectUnknown` 结果（一律写进 mmdb，不再只写 StateStore），再以 Interrupted 关闭轮次。
  - **删除** `runtime.conversation_turns`、`runtime.tool_calls`、`runtime.tool_calls_by_turn`：
    - 工具调用状态改从 mmdb 的调用、结果和每轮调用索引读；
    - Work 按 run 查回执改用每轮调用索引；
    - 会话列表改用 `runtime.chat_sessions` 加 mmdb。
  - **直接调用工具的 API** 每次调用开一轮、关一轮，幂等改由 mmdb 事件 id 保证，`daemon.tool_operations` 只保留请求摘要。
  - **格式**：第一次改变已存数据含义的提交同时把两个格式号升一位，用 `miumiu reset` 重置；M3 若与 M2 分开落地，再升一次。
- **M3 记忆**（已完成，2026-12-18；设计见 [2026-12-m3-memory.md](2026-12-m3-memory.md)，2026-12-18 按主人的决定修订：过期只删原文、记忆保留；清除只让记忆失效，不隐藏回答；以下各条以该文为准）：
  - 同一次格式升级里删掉 MMDB 一侧：`crates/mmdb/src/memory.rs`（证据、断言、实体、关系、提案、导入产物）、Operator 受众与 `memory_metadata_v1` 分区、通用 context 本体 Type/Object/Relation/Action、`MemoryExposureContract`、以 StateStore 行为来源的证据 pin、第二道 era 栅栏 `assistant_memory.era.v1`。通用本体是 agent 今天唯一能召回的东西，所以它和新的 Memory 记录在同一步替换，中间不出现「没有召回」的空档。
  - 新增 `RecordKind::Memory`。来源只能是历史原始记录（用户消息、普通工具结果）。
  - **提炼器**：会话闲置 10 分钟或累积 32 轮时触发，调一次模型，产出新增、更新、遗忘三种变更（参考 mem0 的 ADD/UPDATE/DELETE/NOOP）。变更计划先持久化，按幂等操作 id 执行，每个会话维护一个进度水位。只提炼聊天会话。
  - **召回**：个人记忆总是注入，上限 2 KiB；知识按匹配补足，总共不超过 8 KiB。全部走一个函数 `memory_prefix`。
  - 个人记忆不发给外部 agent。
  - **你的控制**：`/v1/memories` 加 CLI，可以列出、查看来源、添加、编辑、遗忘、清除。
  - **清除会话**（`purge_session`）：从该会话提炼的记忆跟着失效。清除前的预览要列出受影响的记忆，以及其它会话中因为召回过这些记忆而会一并隐藏的 assistant 事件数量。
  - 「重置记忆」以后只清提炼出的记忆，不再连历史一起清。
- **M4 密钥**：取消（2026-12-18 主人决定：不往 Keychain 写任何东西，密钥照旧放在本地文件）。`config.json` 已以 0600 写入、文件工具拒绝读写，H2 的 shell 沙箱再拒绝 shell 读取。
- **格式**：M2 分两步提升了两个格式号，各需一次 `miumiu reset`，现有会话历史会丢：M2.1 把 `DATABASE_FORMAT_ID` 升到 `mmdb-content-v3`，M2.5 把 `RUNTIME_STORE_FORMAT_ID` 升到 `miumiu-runtime-v3`。M3 改变记忆记录的含义时再升一次，fjall 从 2.x 升到 3.x（3.1.13，【文档】）可以借那次重置做。
  - 一次重置同时覆盖两个存储：`miumiu reset` 把整个 `state-v2/` 移走（M 线开始时完成）。
  - 随 `miumiu-runtime-v3` 删掉了只为 v2 执行态数据存在的兼容代码：`ConversationItemContent::Retired`（Phase 2 删掉的 `command`、`workflow` 条目）、没有写入者的 `ReplanCause::UserConstraints` 与 `RunEventKind::ConstraintsChanged`、Work 授权分类里退役的 `find_action`/`actions_for`、era 对账仍在清理的 `assistant_memory.outbox.v1`。
  - FeatureInstance 层（`FeatureSnapshot.grants` 改为以 feature 为键）与 `orchestration/workflow`、`feature-workflow` 改名没有随 v3 做，留给下一次格式升级。

## 5. Harness 线

- **H0**（属于 Phase 1）：
  - 崩溃后，或设了 token 预算时遇到 provider 报错，内置执行会卡在待对账状态并一直占着会话和工作区租约。改成没有在途效果时按真实阶段结束。
  - Work 为模型调用做的预留，在请求发出前失败或中途停止时不会结算。补上结算，并给「用量不确定」这种恢复状态加一个出口。
- **H1 `HarnessDriver` 接口**：
  - Builtin 驱动是现在的 native 路径。
  - 收窄 `TurnRequest`，让 coordinator 不再按驱动名分支。
  - 逐步拆开 harness 和 work 之间的双向依赖（coordinator 等处有 64 个 `feature-work` 条件编译点）。
  - 把 git checkout broker 移出 `drivers/`。
- **H2 权限模型**：按 §3 实现，删掉 `read_only` 和 `approve_writes`；内置 shell 用 `sandbox-exec` 限制（参照 Codex 的 Seatbelt 策略），拒绝读数据目录和凭据。
- **H3 统一的 agent 调用入口**：
  - 新增 `run_agent_call`：每次调用都在一个子会话里（`InternalSessionPurpose::Child { parent_run, call_key }`），经过 AttemptCoordinator。
  - 子会话和子调用 id 在派发前就写进父调用记录，崩溃后也能从父调用找到子运行。
  - delegate 和图 Agent 节点改走这个入口；聊天里的 delegate 也通过它重新开放，带上取消传递和预算。
  - Work 是这个入口的第一个长时间运行的使用者。
- **H4 ACP 驱动**（Antigravity、Claude Code 及以后的 ACP agent）：
  - 依赖官方 `agent-client-protocol` 5.9.0（2026-12-11，Apache-2.0，MSRV 1.88，【文档】）：版本锁死，不启用 `process` feature；子进程由 tokio 加 `process-wrap` 拉起，通过 tokio-util compat 接到 SDK 的 `ByteStreams`。
  - 用 config 的 `acpAgents` 列出外部 agent，命令能在 PATH 里找到才启用。第一步先做一个针对 `agy acp` 的探针（本机 1.5.32 自带 ACP【实测】），在本仓库里实际拉取并构建 SDK，确认 API 形状后再写驱动；SDK 本轮没有拉取和构建过。Claude 需要适配器，本机未安装【实测】：
    - `claude-agent-acp` v0.118.1（2026-12-16）发布了 macOS 独立二进制，不需要另装 Node【文档】。
  - 会话用 `session/new`，cwd 是会话或话题的工作区，或者 Work 的 worktree。
  - `usage_update` 记录为费用和上下文大小。token 和调用次数预算对外部 agent 不适用；截止时间到了就发 `session/cancel`。
  - 重启后：只读回合标记为失败、可以重试；写入回合进入待对账。
  - 测试用 tokio duplex 上的脚本化对端（这算第二个适配器）。
  - 删掉 `drivers/mod.rs` 的大部分（`codex.rs` 由 H4b 重写）、逐次读取的 git 证据（`ReviewReads`）、对原生线程的 observe、`disabledHarnesses` 配置。`claude.rs` 与 `claude-sdk/`（及 dependabot 的 npm 条目）暂时保留：Claude 暂缓到研究出 Rust 生态里的 ACP 接法之后（2026-12-18 决定）。
- **H4b Codex 原生驱动（决定 13）**：Codex 不走 ACP，由一个 Rust 写的 `HarnessDriver` 直接说 `codex app-server` 协议，与 T3 的做法相同（`CodexAdapter.ts` 的 `codexRuntimeModeTurnDefaults` 把运行模式映射成 approvalPolicy 加 sandboxPolicy）。
  - 现有 `codex.rs` 精确锁定 userAgent `miumiu/0.167.2`，本机是 0.178.0【实测】。协议本身没有版本号可协商，改为读取 userAgent 里的版本，要求不低于 0.179.0（原定 0.178.0；本机自更新后夹具与实测都按 0.179.0，主人 2026-12-25 确认，见 [H 线设计](2026-12-h-line.md) §6.1、§11）；遇到 `requires experimentalApi capability` 错误视为不兼容。
  - 只用稳定接口（`experimentalApi:false`）。协议类型手写，对未知值容错（item 类型、turn 状态、线程状态、服务端请求方法都带 `#[serde(other)] Unknown`）。
  - 不依赖上游 crate：`codex-app-server-protocol`（rust-v0.178.0）会拉进 513 个 crate【实测】。也不依赖第三方 `codex-codes`：遇到未知变体整帧解析失败【实测】。
  - 用 `codex app-server generate-json-schema` 的输出做参考和测试夹具；它与上游 tag 中提交的 schema 逐字节一致【实测】。
  - 登录交给 Codex 自己。每个 `turn/start` 都带上按运行模式算出的 approvalPolicy、approvalsReviewer、sandboxPolicy；`full-access` 用 `never` 加 `dangerFullAccess`，因为 T3 用的 granular 变体属于实验接口。
  - 恢复用 `thread/read` 加 `thread/turns/list`；`clientUserMessageId` 会被回显，丢了回执也能找回；服务端退出后 turn 读回为 `interrupted`，映射为待对账。
  - 保留 `codex.rs` 约 110 行（受理前队列、带截止时间的中断、线程过滤），其余重写，工作量 L。
  - 审批转进 harness 账本；cwd 是会话或话题的工作区，或者 Work 的 worktree；恢复用 `thread/read`。
  - 测试用 tokio duplex 上的假 app-server。
- **H5 有类型的图节点**：用 `Agent { prompt, selection }` 替换按字符串分派的 `OpaqueLegacy`，在校验器里检查。
  - 同一步清理图模型里已无入口的用户约束（`GraphContextState.constraints/constraint_revision` 与规划提示词中的 constraints；`ReplanCause::UserConstraints`、`RunEventKind::ConstraintsChanged` 已随 `miumiu-runtime-v3` 删除）：1a 删掉了唯一的入口 `POST /graph/runs/{id}/constraints`。
- **推迟到真正有工作流时**：持久化脚本执行、触发器（cron 用 `croner`，文件监听用 `notify`）、并行 agent、审批原语。到时工作流用 Rust 写在 `run_agent_call` 和 GraphEngine 上。

## 6. 删除清单

估算行数取自 `wc -l`。「判断」表示这是我的判断，不是你的决定直接推出的；表中原标为「可否决」的项已在 2026-12-17 全部同意（决定 12）。

| 删除项 | 规模 | 理由 | 依据 |
| --- | --- | --- | --- |
| 证据记忆栈：`src/` 一侧（`src/memory/{pipeline,inference,sources,recall}.rs`、`system.rs` 中的 outbox/提案部分、memory worker、`TaskType::MemoryDream/MemoryLawyer`）在 Phase 2 删；MMDB 一侧（`crates/mmdb/src/memory.rs`、`contracts/src/memory.rs`、`MemoryExposureContract`）在 M3 随格式升级删 | 约 1 万行 | 生产中不运行（`enqueue_turn_job` 只在测试里编译，`src/memory/system.rs:654`）；agent 召回不到；被 M3 取代 | 决定 2、7 |
| 导入产物：collection/snapshot/passage；路由和 CLI 在 Phase 2 删，存储在 M3 删 | 含在上一项内 | 你说不需要 | 决定 8 |
| 通用 context 本体 Type/Object/Relation/Action：`crates/mmdb/src/memory/{catalog,graph_records,actions}.rs`、context 工具的对应命令（M3，与 Memory 记录同一步替换） | 约 730 行 + 工具命令 | 被 Memory 记录取代；工具描述现在会诱导模型保存任务状态 | 判断（由决定 2 推出），已同意（决定 12） |
| Claude 专用驱动和 Node adapter（H4 之后）；Codex 驱动由 H4b 重写 | 约 0.8k 行 | Claude 改用 ACP；去掉仓库里的 Node 代码 | 决定 4、5、13 |
| `scripts/desktop-validation`（Python） | 整个目录 | 已失效（仍指向已删除的 openrouter 和 `/memory/search`）；全 Rust | 决定 5 |
| Rhai 运行时：`src/workflow/`（1367 行）、rhai 依赖、`/rhai/*` 路由、Rhai 图节点、`event_sources.rs`、`tickIntervalSecs` | 约 1.5k 行 | 你说不需要运行时动态扩展，目前也没有工作流；以后的工作流用 Rust 写。会改写 AGENTS.md 和 README 的首句 | 判断，已同意（决定 12） |
| 图模板（`templates.rs`，677 行）、单独的 plan-run 路由和 CLI | 约 900 行 | 只服务 Rhai 和模板路径；规划器保留给 Work | 判断，已同意（决定 12） |
| Agent Plugins 加载器（`src/plugins/mod.rs`，1339 行） | 约 1.3k 行 | 唯一的作用是在运行时从插件目录打包 skills 和 MCP；改为在 config 里直接声明 MCP server（顺带补上 streamable-http 支持）。MCP 和 Skills 本身是生态标准，保留 | 判断，已同意（决定 12） |
| `Bundle::agent_loop` 钩子、`ProviderModel`/`LlmAdapter` 两层包装（合并进 `ModelClient`）、`MemoryInference`、`ModelCompletion` | 数百行 | 钩子没有任何 bundle 使用；两层包装叠在同一个变化点上；后两个随记忆管线一起失效。`LlmRouterTrait` 有测试替身，保留 | 判断，已同意（决定 12） |
| TUI 遗留接口：`/commands`、`/notices`、`/context/source-text`、历史接口的 Undo/Compact、`GET /v1/projects`、`/reload`，以及 6 个客户端方法 | 数百行 | 没有任何生产调用方。`cancel_chat` 保留，接到 CLI 的 Ctrl-C | 判断 |
| `SubAgentRegistry`（`src/agent/subagent.rs`，345 行） | 345 行 | 在内存里复制了一份持久化的子运行状态，没有客户端读它 | 判断 |
| FeatureInstance 层和旧 profile 迁移代码 | 数百行 | 生产中 id 永远等于 feature 名；startup 阶段不需要迁移 | 判断 |
| context Actions | 242 行 + 工具描述 | 没有任何执行方，却在每次请求的工具描述里宣传 | 判断 |

保留：持续工作 Work、三个编译期 bundle、MCP、Skills、直接调用工具的 API（你 11-25 的决定 2 把它算作受支持的调用方，M2 中改为自己开轮次）。

## 7. 社区库

版本、日期、下载量来自 crates.io（2026-12-17），都是【文档】；采用前要在本仓库实际构建验证。

| 用途 | crate | 替换 | 结论 |
| --- | --- | --- | --- |
| ACP 客户端 | `agent-client-protocol` 5.9.0（每周都有新版本） | 新增代码，替代专用驱动 | 采用，锁死版本；H4 第一步用 `agy acp` 做探针验证 |
| glob 与 grep 工具 | `ignore`、`globset`、`grep-searcher`、`grep-regex`（ripgrep 的 crate，2026-11-22，MSRV ≤ 1.96） | `file_tools.rs` 里的 `glob` 遍历和按子串匹配的 `grep_file`（`:333-353`，不支持正则，也不理会 `.gitignore`） | 采用 |
| 子进程 | `process-wrap` 11.1.0 | `tools/process.rs`、`tools/pinned_checkout.rs`、`harness/drivers/process.rs` 里的进程组处理；skill 脚本超时后不杀进程的问题 | 采用 |
| 网页正文 | `htmd` 0.8.0（HTML 转 Markdown） | `web_fetch` 现在把原始 HTML 交给模型 | 采用 |
| 密钥 | `keyring` 4.2.0 | `config.json` 里的明文 API key | 不用：主人决定密钥留在本地文件（M4 取消） |
| schema | `schemars` 1.2.3 | 手写的工具和配置 JSON schema 字面量（已经出现漂移，例如 RecordPin） | 采用 |
| YAML | `serde-saphyr` 3.1.0 | 已弃用的 `serde_yaml`（skill frontmatter） | 采用；`serde_yml` 0.0.x 不选 |
| 重试 | `backon` 1.7.1 | `llm/router.rs` 的退避循环；熔断逻辑仍自己写 | 候选 |
| 升级 | `jsonschema` 0.33 → 0.66（关默认 feature）、`rmcp` 1.8 → 3.15、`fjall` 2 → 3、reqwest 统一到 0.13 | — | 采用 |
| 参照实现（复制思路，不加依赖） | T3 Code `clientPolicy.ts`（MIT）、Codex 的 Seatbelt 沙箱策略（Apache-2.0）、mem0 的记忆更新方案 | 权限判定、shell 沙箱、提炼器 | 参照 |
| LLM 客户端 | `async-openai` 0.43、`genai`、`rig-core` 0.47、官方 `anthropic` 0.2.0 | `src/llm/providers/` 的协议实现 | 2026-12-17 按决定 16 重新评估，结论是三种协议都保留原生实现：<br>- `async-openai`【实测】解析不了 Codex 的稀疏帧，丢掉 429/401/403 的 HTTP 状态和 Retry-After，还会自己重试。<br>- `genai`、`rig-core` 各自带一套消息模型（只读了源码，没有编译），这正是当初移除 rig 的问题。<br>- 官方 `anthropic` 0.2.0 是 2026-12-16 发布的公开 beta【文档】；转正后可替换 `anthropic.rs` 约 400 行，届时再评估。<br>现在把它的做法移植进原生客户端：adaptive thinking 加 `output_config.effort`，解析 `retry-after-ms`。可选：`SseParser` 换成已在依赖里的 `sse-stream` |
| 召回质量 | `jieba-rs`、`tantivy`、`fastembed` | `mmdb/src/lexical.rs` 的单字/双字切分 | 推迟：M3 用召回测试决定；记忆只有几百到几千条，暴力匹配就够 |
| 持久化工作流引擎 | `restate-sdk`、`apalis`、`duroxide` | GraphEngine | 不用：restate 需要外部服务，另外两个还年轻；GraphEngine 保留 |

## 8. 阶段与顺序

```text
Phase 0 护栏 → Phase 1 止血 → Phase 2 删除 ─┬─ MMDB：M2 轮次 → M3 记忆 + 提炼
                                           └─ Harness：H1 驱动接口 → H2 权限 → H3 统一调用入口 → H4 ACP / H4b Codex → H5 节点类型
```

两条线之间的依赖：
- M2 的「每会话一个打开轮次」要等 H3 的子会话完成（H 线第 23 步完成）。
- NSH 升到 0.10.0：mise 固定的 CLI、`nsh-*` crate 与 `Cargo.lock` 一起升级（传递依赖的 `nsh-*` 也锁在 0.10.0）。Rust 一侧的接口不用改；0.10.0 在调试构建里警告「在 effect 中写 signal」，桌面端引导页、设置页与项目对话框的草稿改用 `linkedSignal` 从来源派生。模块替身收到的回调仍是 `null`（`nsh-testing` 0.10.0 的 `FakeArgs` 未变），实时事件照旧只能按上文的方式测。
- 桌面端界面双语（简体中文、英文），用 NSH 0.10.0 的 `nsh/i18n`：文案移到根目录 `locales/en.yml`、`locales/zh.yml`，键按界面分层（`sidebar.newChat`、`purge.confirm` 等），`%{name}` 传参，耗时与时间走 `Intl`。默认跟随系统，设置页可选「跟随系统 / 中文 / English」，保存为 `desktop.language`（plugin-config 的 `DesktopLanguage`），启动时经控制状态与 `LaunchState` 应用。`nsh check` 对缺键只给警告，`crates/miumiu-native/tests/desktop_locales.rs` 用 NSH 自己的读取与检查让缺键、参数不一致直接失败。M3 新加的界面也有了英文。
- H4 的 ACP 输出写进该次调用所在的轮次，所以排在 M2 之后。

### Phase 0 护栏

- **CI（macOS）**：
  - `rustup toolchain install 1.99.1 --profile minimal`；
  - 联网 `cargo fetch --locked`（验证脚本固定用 `--offline`）；
  - `bash tools/verify-architecture.sh desktop minimal research`；
  - `nsh check && nsh test`；
  - 在 GitHub 规则里设为 main 的必需检查（这是仓库设置）。
- **NSH 升到 0.9.0**：
  - `crates/miumiu-native/src/lib.rs` 改用 `set_clipboard_text`；
  - `Cargo.toml` 第 6–9、168、172 行改为 `=0.9.0`；
  - 联网 `cargo update -p nsh-*`，提交 `Cargo.lock`；
  - 用 mise 在项目内固定 CLI 版本。
- **dependabot**：删掉 npm 条目，cargo 条目忽略 `nsh-*`。
- **其它**：给验证脚本加执行权限；补根目录 README；修正已核实的文档错误，并注明聊天里暂时不能用 delegate。

### Phase 1 止血

每项一个提交，回归测试和修复一起提交。

先做 1a：删除 Rhai 运行时（`src/workflow/`、`/rhai/*` 路由、Rhai 图节点）、`event_sources.rs` 与 `tickIntervalSecs`、图模板与单独的 plan-run（从 §6 提前）。下面第 10 项的 Rhai 部分和原来的 Rhai 专项修复因此不再需要；GraphEngine 在删除后仍服务 delegate 和 Work 的图，所以第 10、11 项保留。

0. 建一个真实路由的契约测试（`daemon::testing::TestServer` 加桩 LLM），把 `tests/desktop_mvp.rs` 移进 miumiu-native。
1. M0：StateStore 乐观锁。
2. 删掉启动恢复里的 `ensure_chat_session` 调用（`context/recovery.rs:475-477`）。现在每次重启都会打乱侧栏顺序，还会让删掉的会话复活。
3. 一轮对话结束时广播会话摘要。
4. run 的最终状态改用有类型的终止原因，不再匹配错误文本里的 cancelled 或 aborted。
5. MCP 和 skill 的工具名含 `:` 和 `.`：先对每个 provider 发一次真实请求确认会不会被拒，再在注册时校验并改名。
6. jsonschema 关闭默认 feature，不再抓取外部 `$ref`。
7. LLM 流加空闲超时；熔断只统计 provider 自身的错误。
8. H0：卡住的内置执行。
9. H0：Work 预留不结算。
10. delegate 和图 agent 节点的失败按是否真的派发过区分：未派发的用 `permanent()`，不用 `transient()`。
11. 图运行的证据检查出错时不再判整次运行失败。
12. 沙箱根不再默认用进程当前目录；拒绝读写数据目录和凭据；skill 脚本超时后杀掉进程。
13. CLI `chat --session` 在 daemon 重启后不再返回 404；GET 接口不再凭空创建会话。
14. 桌面端：受理后再清空草稿；按 daemon 实际发送的字段读取流事件；产物链接等话题加载完再解析；文件搜索边遍历边过滤。
    - 桌面端的实时事件（`topic_updated` 的焦点规则、流式对话事件）目前没有测试：NSH 的模块替身把应用传入的参数转成 JSON，回调到了替身那里是 `null`，无法从测试里推送事件（`nsh-testing` 0.9.0 `module.rs` 的 `FakeArgs`）。原生一侧由第 0 项的契约测试覆盖；TSX 一侧把事件处理写成不做 I/O 的函数，直接测它。
### Phase 2 删除

按 §6 执行余下各项（Rhai、模板、plan-run 已在 Phase 1 的 1a 删除；MMDB 一侧的删除留到 M3）。删 Agent Plugins 加载器的同一步让 config 的 `mcp.servers` 支持 streamable-http，否则 HTTP MCP 无处配置。

### 之后

- MMDB 线和 Harness 线（§4、§5）。
- 桌面端候选：会话右键菜单（改名、清空、清除）、待处理汇总（含 ACP 权限请求）、设置页、快捷键（统一界面语言已完成：中英双语，见进度）。
- 明确不做：Linux/Windows 桌面端、Gemini、MCP 旧版 SSE、插件安装器、打包签名、运行时插件。

## 9. 待确认

无。§9 的四个问题已在 2026-12-17 答复，见 §0.3。
