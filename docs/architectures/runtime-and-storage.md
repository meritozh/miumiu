# 运行时与存储架构

MiuMiu 将所有本地状态组织在单一数据根目录（默认 `~/.miumiu/`）下，通过内嵌 MMDB 将**执行状态**与**可重置内容/记忆**物理分离，并由各领域运行时在单一所有权下推进状态机。

## 数据根目录与双存储布局

```text
~/.miumiu/
|-- config.json                       # 全局配置、LLM 路由、Agent profiles 与 daemon 参数
|-- catalog/catalog.json              # 本地模型清单覆盖/刷新缓存
|-- state-v2/
|   |-- runtime-context-v1/           # 执行态存储 (格式 ID: `miumiu-runtime-v2`, MMDB StateStore)
|   |-- content-v2/                   # 内容与记忆存储 (格式 ID: `mmdb-content-v2`, MMDB Database)
|   `-- memory-operator.capability    # 特权记忆操作 0600 能力令牌
|-- data/plugins/<instance-id>/       # 能力实例数据目录
|-- run/                              # daemon PID / 端口与运行态文件
|-- skills/                           # 用户本地 Skills
`-- workflows/                        # 用户本地 `.rhai` 工作流脚本
```

## 内嵌 MMDB（`crates/mmdb`）

MMDB 底层基于 `fjall` LSM 引擎，对外暴露三个核心模块：

- **`StateStore`（`crates/mmdb/src/state.rs`）**：承载 `runtime-context-v1`，提供命名空间隔离的 JSON KV 存储、乐观 CAS 修订检查与跨命名空间原子批量提交（用于 Run、Topic、Work、Harness Ledger、Graph Journal 等执行态记录）。
- **`Database`（`crates/mmdb/src/database.rs`, `context/`, `memory/`）**：承载 `content-v2`，在同一数据库快照下提供：
  - **Context 账本**：按 `(session, sequence)` 单调递增保存用户原文、助手输出、工具调用/结果与 `TopicCheckpoint`；
  - **Memory 本体**：Evidence（无正文头部 + 独立可擦除 payload）、Claim、Entity、Semantic Relation、Proposal/Review 与 Artifact（Collection / Snapshot blob / Passage）；
  - **统一索引（`lexical.rs` / `search_index.rs`）**：权限感知的词项索引与显式关系图展开。
- **`store_format`（`crates/mmdb/src/store_format.rs`）**：管理存储格式标识校验、进程级独占租约（防止多进程并发打开同一目录）以及带 reset journal 的可恢复 era 隔离重置。

## 核心领域运行时

### 1. 会话与对话调度（`src/runtime/`）

- **`Runtime`（`src/runtime/chat_runtime.rs`）**：daemon 持有的运行时入口，聚合已装配服务并对缺失的可选能力显式返回 `feature_unavailable`；它目前同时承担会话轮次编排、会话构建与配置重载（收窄见 `docs/plans/2026-12-roadmap.md`）。
- **`SessionPool`（`src/runtime/session_pool.rs`）**：管理会话容量与空闲清理；`conversation.rs` 负责对话投影。`Steer`/`Followup` 输入队列在 `src/harness/inbox.rs`，重启后的队列恢复由 `Runtime::recover_chat_inputs` 在 daemon 启动时执行。
- **`RunEngine`（`src/runtime/run/`）**：管理 `Run` 持久身份、输入与工具回执记录、预算预留与结算以及中止/终止原因。

### 2. 话题注册与前置路由（`src/runtime/topic/`）

- **`TopicRegistry`（`registry.rs`）**：持有每会话的 `TopicRecord`（状态 `active` / `waiting_user` / `suspended` / `resolved`、可选 `workspace_root`、`compacted_through_seq`、`pending_attention` 与关联 `Work` 摘要），在状态变更时发布 `topic_updated` SSE 事件。
- **`TopicRouter`（`router.rs`）**：在入站边界执行“显式锚点（`topicId` / `replyToItemId`）短路 -> 极轻量无工具 JSON 路由模型（`topic_router` 回退至 `general`）-> 超时/失败回退至最近活跃焦点 Topic”的三段式判定，并负责识别 `ambiguous` 歧义与跨话题引用。

### 3. 上下文协调与工作上下文（`src/runtime/context/`）

- **`ContextCoordinator`（`mod.rs`, `window.rs`, `turn.rs`, `read.rs`, `recovery.rs`）**：
  - 负责用户原文与工具调用/结果先落盘再曝光给模型；
  - 按当前焦点 `Topic` 组装非对称窗口（静态 `System` + 焦点与跨引用 `Topic` 切片 + 近期跨话题纯文本短尾 + `Ephemeral` 活跃话题状态板与记忆召回）；
  - 按 `CheckpointScope::Topic` 对单个超限 `Topic` 生成并推进 `TopicCheckpoint`；
  - 启动时恢复已提交窗口，将缺少终止结果的派发标记为效果未知。
- **`WorkingContext`（`working.rs`）**：为每次 `Run` 保留最多 8 个修订，记录输入、授权目标、来源 pin、检查点与 token 差值遥测；`shadowPlannerEnabled`（默认关闭）只做 token 遥测对比。`planner.rs` 是五层非对称话题窗口规划器。

### 4. 证据记忆管线（`src/memory/`）

- **`AssistantMemory`（`system.rs`, `pipeline.rs`, `recall.rs`, `sources.rs`, `reset.rs`）**：
  - 通过持久化 outbox 异步驱动 `Dream` 提案生成与 `Lawyer` 审查，支持死信列表与按预期修订重试/丢弃；
  - 维护会话原文到 Evidence 的精确 `RecordPin` 映射，确保原文撤回或清除联动失效派生记忆；
  - 离线 `reset.rs` 在校验 daemon 未持有租约后，执行 era 切换并在下次启动时依据持久 era 标记清理运行时旧投影。

### 5. 工作流图与 Rhai（`src/runtime/graph/`, `src/workflow/`）

- **`GraphEngine`**：由 `planner`（初始规划与重规划）、`validator`（约束版本、来源与图结构校验）、`frontier`（可执行前沿调度）、`journal`（节点与效果日志）、`runtime_executor`（节点执行与工具快照绑定）与 `templates`（不可变模板版本）组成。
- **`WorkflowRunner` & `RhaiRuntime`**：发现并编译 `.rhai` 脚本，将 `agent`、`tool_call`、`memory_search`、`sleep` 等宿主函数绑定到当前执行的 `FeatureScopeId` 与 `FeatureSnapshot`，并以非幂等图节点纳入恢复边界。

### 6. 持续工作引擎（`src/work/`）

- 由 `store`（状态与格式栅栏）、`intake`（`work_intake` / `work_query` 提案校验与 `(session_id, topic_id)` 对话绑定 `runtime.work_dialogue_v2`）、`transition`（状态机转移与版本校验）、`driver`（并发槽调度 `maxActiveWork` 1..=4）、`execution` / `graphs` / `harness`（工作轮次与子图执行）、`environment`（独立 Git 工作副本管理）、`tools` / `coding_tools` / `front_tools` 与 `usage` 组成。
