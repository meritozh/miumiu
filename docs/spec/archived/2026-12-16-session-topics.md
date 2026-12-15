# 单会话多话题与前置路由实现规格

Feature: [docs/feature/session-topics.md](../feature/session-topics.md)
Feature-Hash: d82794931285a1f3e96062fa7059b5a3527b495e
Guidelines: [CONTRIBUTING.md](../../CONTRIBUTING.md)

本规格定义如何在不拆分底层 MMDB 单会话原文序列的前提下，落地会话内 `Topic` 状态管理、入站极轻量前置路由、按 `Topic` 隔离的检查点与非对称窗口组装、跨话题 `Steer` 隔离、按 `Topic` 绑定的工作区沙箱，以及与 `Work` 的双向关联和桌面端/CLI 交互。设计遵循 [CONTRIBUTING.md](../../CONTRIBUTING.md) 关于单向依赖、单一状态所有者、边界一次性校验和可观测恢复的约束；持久层遵循 `startup` 阶段策略（允许重置本地状态，不写历史数据迁移分支）。

## 1. 职责归属与模块依赖

| 模块 | 持有的事实与职责 | 关键不变量 |
| --- | --- | --- |
| `crates/miumiu-core` & `crates/miumiu-contracts` | 定义 `TopicId`、`TopicStatus`、`TopicRecord`、`TopicAttention`、`TopicRouteDecision`、`TopicCheckpoint`、`TaskType::TopicRouter`；将内部指向会话的 `RunRecord.thread_id` / `Graph` 字段统一正名为 `session_id`，将 `NativeBinding.thread_id` 正名为 `native_thread_id`。 | 类型在边界表达不变量；`TopicId` 与 `WorkId`、`Session` ID 静态区分，不可混传。 |
| `crates/mmdb/src/context/` | 在 `HistoryInput` / `RecordHeader` 中记录可选 `topic_id`，支持 `HistoryQuery` 按 `topic_id` 过滤，新增 `CheckpointScope::Topic { topic_id: String }` 并提供 `(session, topic_id)` 最新检查点查询。 | 同一 `Session` 的 `history_sequence` 保持严格单调递增；撤回或清除原文同样使依赖它的 `TopicCheckpoint` 失效。 |
| `src/runtime/topic/`（新增，`registry.rs` + `router.rs`） | `TopicRegistry` 唯一持有会话下 `TopicRecord` 集合、消息项到 `TopicId` 的映射、活跃数量上限与自动休眠（`Suspended`）转换，以及 `Ephemeral` 活跃话题板的格式化；`TopicRouter` 负责入站短路判定与有界前置模型分类。 | `TopicRouter` 无任何工具调用或状态授权能力；超时、解析失败或路由未配置时确定性回退至最近活跃焦点 `Topic`（首轮则新建）。 |
| `src/harness/inbox.rs` & `src/harness/coordinator.rs` | 入站信封携带可选 `topic_id` / `reply_to_item_id`；`StepBatch` 仅放行与当前运行中 `RunContext.topic_id` 一致的 `InputKind::Steer`，跨话题 `Steer` 自动转为 `Followup`；每轮按当前焦点 `Topic` 的有效工作区冻结文件/Shell 工具快照与 `HarnessSelection.workspace`。 | 移除绑死在 `SessionAgent` 实例上的可变全局 `scoped_workspace_tools`；单个运行步内的工具与沙箱归属唯一确定。 |
| `src/runtime/context/`（`planner.rs`、`window.rs`、`recovery.rs`、`working.rs`） | 按焦点 `Topic` + 跨引用 `Topic` 摘要 + 会话近期跨话题短尾 + `Ephemeral` 活跃话题板拼装非对称模型窗口；超限时仅对超限 `Topic` 生成并提交 `TopicCheckpoint`，配合 `shadow_planner` 输出字节与 Token 差值遥测。 | 压缩任一 `Topic` 不抹除兄弟 `Topic` 的未压缩历史或检查点；静态 `PromptTarget::System` 不混入任何话题态动态文本。 |
| `src/work/`（`intake.rs`、`front_tools.rs`、`driver.rs`） | 将 `DialogueBasis` 从整会话单焦点覆盖升级为按 `(session_id, topic_id)` 维护关联 `WorkId` 列表与已呈现版本；关联 `Work` 进入 `NeedsAnswer`、`Reviewable` 或 `NeedsRecovery` 时忙时缓存在 `TopicRecord.pending_attention`，会话空闲或当前轮次落盘后投递带 `topic_id` 的结构化 `Notice`。 | `work_intake` 仍强制校验 `UserTurnHandle` 与 `PresentedWork` 精确版本，前置路由结果本身不构成授权。 |
| `src/daemon/`、`src/transport/cli.rs`、`desktop/` | 暴露话题列表查询、话题工作区/项目绑定修订、带 `topicId` / `replyToItemId` 的聊天提交与 SSE 话题变更事件；CLI 与 NSH 桌面端提供话题标签、引用跟进及按话题筛选视图。 | 客户端不自行推断或维护第二套话题路由状态，以 daemon 事件与快照为准。 |

依赖方向保持单向：`desktop / cli -> daemon -> harness / work / runtime::{context, topic} -> miumiu-contracts / mmdb -> miumiu-core`。

## 2. 核心接口与数据结构契约

### 2.1 `miumiu-core` 与 `miumiu-contracts`

```rust
// crates/miumiu-core/src/work.rs (或 topic.rs 并由 lib.rs 导出)
identity!(TopicId);

// crates/miumiu-contracts/src/llm.rs
pub enum TaskType {
    Chat,
    MemoryDream,
    MemoryLawyer,
    General,
    TopicRouter, // 非必填路由；未显式配置时回退至 General
}

// crates/miumiu-contracts/src/topic.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TopicStatus {
    Active,
    WaitingUser,
    Suspended,
    Resolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicAttention {
    pub work_id: Option<miumiu_core::WorkId>,
    pub attention_version: Option<crate::work::AttentionVersion>,
    pub delivery_version: Option<u64>,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicRecord {
    pub topic_id: miumiu_core::TopicId,
    pub session_id: String,
    pub revision: u64,
    pub title: String,
    pub status: TopicStatus,
    pub project_id: Option<String>,
    pub workspace_root: Option<String>,
    pub linked_works: Vec<miumiu_core::WorkId>,
    pub pending_attention: Option<TopicAttention>,
    pub checkpoint_pin: Option<mmdb::context::RecordPin>,
    pub compacted_through_seq: u64,
    pub last_turn_seq: u64,
    pub created_at_ts: u64,
    pub updated_at_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TopicRouteKind {
    Continue,
    Switch,
    NewTopic {
        title: String,
        project_id: Option<String>,
    },
    Ambiguous {
        candidates: Vec<miumiu_core::TopicId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicRouteDecision {
    pub focus_topic_id: miumiu_core::TopicId,
    pub referenced_topic_ids: Vec<miumiu_core::TopicId>,
    pub kind: TopicRouteKind,
    pub source: TopicRouteSource, // ExplicitAnchor | ColdStart | ModelRouter | Fallback
}

// crates/miumiu-contracts/src/context.rs
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopicCheckpoint {
    pub topic_id: miumiu_core::TopicId,
    pub title: String,
    pub goal: String,
    pub decisions_and_constraints: Vec<String>,
    pub progress: Vec<String>,
    pub next_step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_question: Option<String>,
}
```

同时修订现有契约：
- `RunRecord`、`RunContext`、`Graph` 执行上下文中的 `thread_id: String` 统一改名为 `session_id: String`，并新增 `topic_id: Option<TopicId>`（前台会话运行必填，纯内部后台维护运行可为 `None`）。
- `NativeBinding.thread_id` 改名为 `native_thread_id`。
- `ConversationTurnRecord` 新增 `topic_id: Option<TopicId>` 与 `reply_to_item_id: Option<String>`。

### 2.2 `mmdb::context` 扩展

- `HistoryInput` 与 `RecordHistoryMeta` 增加 `pub topic_id: Option<String>`。
- `HistoryQuery` 增加 `pub topic_id: Option<String>` 过滤条件。
- `CheckpointScope` 扩展为 `Session | Run | Topic { topic_id: String }`，`ContextStore` 提供 `latest_topic_checkpoint(&self, session: &str, topic_id: &str) -> ContextResult<Option<RecordHeader>>`。

### 2.3 `TopicRegistry` 与 `TopicRouter`（`src/runtime/topic/`）

- **快速短路规则（0 次模型调用）**：
  1. 请求携带 `topic_id`：校验归属该 `session_id` 后直接选中；若为 `Suspended` 则激活为 `Active`。
  2. 请求携带 `reply_to_item_id`：由 `TopicRegistry` 查找该消息项或通知卡所属的 `TopicId` 后直接选中。
  3. 当前 `Session` 尚无任何 `TopicRecord`：原地创建首个 `TopicRecord`（标题取用户输入首行有界裁剪）并直接选中。
- **极轻量前置分类器契约**：
  - 输入预算硬上限 `4096` 字节：包含候选话题简表（至多 16 项，活跃优先 + 最近挂起，每项裁剪至 200 字节内）、已注册 `Project` 名称表、主窗口最近 3 轮对话的短摘录（不含工具输出）、当轮用户纯文本（上限 1024 字节）。
  - 模型调用参数：`TaskType::TopicRouter`（未配置则回退 `TaskType::General`；若目标 Provider 与 `Chat` 主 Provider 不同且未列入 `llm.memoryInference.trustedProviders`，则回退至 `Chat` 主路由以避免跨未授信供应商外发对话文本），`tools: vec![]`，`temperature: Some(0.0)`，`reasoning_effort: None`，`max_tokens: Some(160)`，超时 `3s`。
  - 自动休眠策略：单会话内 `Active` 状态（不含存在未决 `pending_attention` 或运行中 `Work` 的话题）上限为 `8`；超出上限或连续 `16` 轮未被命中的普通话题自动转为 `Suspended`。

### 2.4 非对称窗口组装（`src/runtime/context/planner.rs`）

每轮前台 `ContextTurn` 按以下固定顺序构造模型输入，总成本受 `WindowBudget` 约束：
1. **`System`**：仅由 `PromptRuntime` 的 `PromptTarget::System` 生成（静态稳定）。
2. **焦点与跨引用历史层**：
   - 若焦点 `Topic` 存在有效 `checkpoint_pin`，先置入该 `TopicCheckpoint` 消息；随后从 `compacted_through_seq` 起按序还原归属该 `focus_topic_id` 的用户消息、助手回复与 `bounded_tool_output` 工具对。
   - 若 `referenced_topic_ids` 非空（或路由结果为 `Ambiguous`），以只读参考消息附上对应 `Topic` 的 `TopicCheckpoint` 或最近一轮结论摘录（严禁展开其历史工具载荷）。
3. **跨话题近期短尾（Fresh Tail）**：主窗口最近 `6` 轮中不属于焦点 `Topic` 的纯人机文本问答对（剔除工具调用与工具结果，前缀标注 `[topic:<id> <title>]`，总字节上限 `4096`），维持近期跨话题语境指代。
4. **`Ephemeral` 当轮动态前缀**（通过 `TurnInput.ephemeral_prefixes` 注入，不写入 `UserHistory`）：
   - `Active Topics Board`（`<= 2048` 字节）：其余活跃及 `WaitingUser` 话题的状态卡（含关联 `WorkId` 及已向本会话呈现过的精确修订号）。
   - 当前焦点 `Topic` 解析出的有效 `Project.instructions` 与工作区根路径提示。
   - 现有的 `<= 8 KiB` MMDB `ScopedMemory::recall` 结果。
5. **当轮用户输入**。

### 2.5 Daemon HTTP / SSE 与客户端协议

- `POST /chat` 与 `InputEnvelope` 新增可选 `topicId: Option<TopicId>`、`replyToItemId: Option<String>`。
- 新增 `GET /v1/sessions/{session_id}/topics`（返回会话的 `TopicRecord` 列表及当前最近焦点）与 `PATCH /v1/sessions/{session_id}/topics/{topic_id}`（允许修改标题、`projectId`/`workspaceRoot` 覆盖或标记 `Resolved`/`Suspended`）。
- `GET /v1/events` 的会话事件流新增 `topic_updated` 事件，携带最新 `TopicRecord` 与路由来源。

## 3. Seams（可变边界）

1. **`TopicClassifier` Trait（`src/runtime/topic/router.rs`）**：
   ```rust
   #[async_trait::async_trait]
   pub trait TopicClassifier: Send + Sync {
       async fn classify(&self, prompt: TopicRouterInput) -> anyhow::Result<RawTopicClassification>;
   }
   ```
   仅设两个实现：生产环境绑定 `LlmRouter` 的 `LlmTopicClassifier`，以及离线确定性测试替身 `RuleTopicClassifier`（不引入多余的抽象适配器层）。
2. **窗口规划影子对比**：在 `working.rs` 中保留 `shadow_planner` 开关，可同时计算旧全量窗口与新 `Topic` 非对称窗口的预估 Token 差值写入 `DispatchObservation`。

## 4. 持久化数据与重置策略

遵循项目 `startup` 状态约定（允许重置，不保留旧格式兼容分支）：
- **MMDB Context**：`RecordHistoryMeta` 与 `CheckpointScope` 扩展后，如改变现有二进制/JSON 校验结构，直接升级存储格式标记或要求 `miumiu memory reset` 初始化新 `Era`；`ContextCoordinator::new` 检测到 `era_id` 变更时一并清空 `runtime.session_topics_v1` 与 `runtime.work_dialogue_v2`。
- **`RuntimeStore` 命名空间**：
  - `runtime.session_topics_v1`：按 `session/{session_hash}/topics` 与 `item/{session_hash}/{item_id}` 存储 `TopicRecord` 列表与消息项归属索引，采用 `StateStore` `expected_revision` CAS 更新。
  - `runtime.work_dialogue_v2`：替代原 `v1`，按 `(session_id, topic_id)` 记录关联 `WorkId` 集合与已呈现的 `PresentedWork` 版本账本。

## 5. 落地步骤（Steps）

### Step 1: 收敛 `session_id` 命名并建立 `Topic` 核心契约与 MMDB 话题检查点能力
After: none

- 在 `miumiu-core` 中新增 `TopicId`；在 `miumiu-contracts` 中新增 `topic.rs`、`TopicCheckpoint` 与 `TaskType::TopicRouter`，在 `ConversationTurnRecord` 中加入 `topic_id` 与 `reply_to_item_id`。
- 将 `RunRecord`、`RunContext`、`Graph` 模型/执行器中的 `thread_id` 重命名为 `session_id`，将 `NativeBinding.thread_id` 重命名为 `native_thread_id`，消除命名歧义。
- 在 `crates/mmdb/src/context/` 中为 `HistoryInput` / `RecordHeader` / `HistoryQuery` 增加可选 `topic_id`，新增 `CheckpointScope::Topic { topic_id }` 与 `latest_topic_checkpoint` 查询，并补充 MMDB 单元与恢复测试。
- 验证：`cargo test --locked --offline -p mmdb -p miumiu-core -p miumiu-contracts` 及 `cargo test --locked --offline --workspace`。

### Step 2: 实现 `TopicRegistry` 与极轻量前置路由器 `TopicRouter`
After: #1

- 新增 `src/runtime/topic/{mod.rs, registry.rs, router.rs}`：实现 `TopicRecord` 状态机、CAS 持久化、`reply_to_item_id` 映射、活跃上限自动休眠与水合，以及 `Active Topics Board` 有界渲染。
- 实现 `TopicRouter`：涵盖显式锚点与冷启动零模型短路、`TaskType::TopicRouter -> General` 路由回退与供应商信任边界检查、`4 KiB` 输入裁剪、`3s` 超时与异常兜底。
- 使用 `TopicClassifier` 测试替身覆盖续接、切换、新建、休眠唤醒、双待决问题歧义（`Ambiguous`）及超时退化测试。
- 验证：`cargo test --locked --offline -p miumiu --lib runtime::topic`。

### Step 3: 接入入站队列跨话题 `Steer` 隔离与话题级工作区沙箱快照
After: #2

- 在 `src/harness/inbox.rs`、`src/runtime/chat_runtime.rs` 与 `src/harness/coordinator.rs` 中接入入站前置路由，将决议出的 `focus_topic_id` 写入 `RunContext` 与 `ConversationTurnRecord`。
- 更新 `StepBatch::select`：仅当待注入 `InputKind::Steer` 的目标 `TopicId` 与当前运行中 `RunContext.topic_id` 一致时才按运行步消费，跨话题 `Steer` 自动降级为排队 `Followup` 轮次。
- 移除 `SessionAgent` 上的可变 `scoped_workspace_tools`，改为在每轮冻结工具快照与评估 `HarnessSelection.workspace` 时按 `TopicRecord -> Session Project -> Daemon Default` 级联解析有效工作区沙箱。
- 验证：`cargo test --locked --offline -p miumiu --lib harness` 与最小/研究装配检查（`--no-default-features --features bundle-minimal`、`bundle-research`）。

### Step 4: 落地多轨非对称窗口组装与 `TopicCheckpoint` 独立压缩
After: #3

- 在 `src/runtime/context/` 中新增基于 `Topic` 的窗口规划器：拼装静态 `System`、焦点及跨引用 `Topic` 历史切片、主窗口跨话题 `Fresh Tail` 与 `Ephemeral` 活跃话题板，并接入 `working.rs` 的遥测对比。
- 改造 `prepare_window_with_control`、`restore_available_window` 与 `/compact`：按单个超限 `Topic` 生成并读取 `CheckpointScope::Topic` 的 `TopicCheckpoint`，推进 `compacted_through_seq`，验证压缩 Topic A 时 Topic B 的原始轮次与约束完整保留，且可通过 `context` 工具按 `RecordPin` / `topic_id` 无损展开。
- 验证：`cargo test --locked --offline -p miumiu --lib runtime::context`。

### Step 5: 打通多话题 `WorkIntake` 关联与后台 `Work` 忙时避让回流
After: #3, #4

- 将 `src/work/intake.rs` 的关联账本升级为 `runtime.work_dialogue_v2`，按 `(session_id, topic_id)` 持久保存 `linked_works` 与已呈现版本，移除新交办清空同会话其他话题关联的限制，同时完整保留 `UserTurnHandle` 与 `PresentedWork` 精确版本校验。
- 在 `Work` 状态转换进入 `NeedsAnswer`、`Reviewable` 或 `NeedsRecovery` 时同步刷新对应 `TopicRecord.pending_attention`；会话空闲时立即投递带 `topic_id` 的呈现 `Notice`，会话忙时在当前轮次落盘后投递。
- 验证：`cargo test --locked --offline -p miumiu --lib work`。

### Step 6: 暴露 Daemon/CLI/桌面端话题交互并归档规格
After: #5

- 在 `src/daemon/` 与 `crates/miumiu-contracts/src/daemon.rs` 中暴露 `/chat` 的 `topicId` / `replyToItemId`、`/v1/sessions/{session_id}/topics` 查询与修订接口及 SSE `topic_updated` 事件；在 `src/transport/cli.rs` 中增加话题列表查看与 `--topic` / `--reply-to` 参数。
- 在 `desktop/`（`MessageList.tsx`、输入框引用条、`InspectorDrawer.tsx`）展示消息的 Topic 标签、点击气泡/工作通知卡“引用跟进”、当前会话 Topic 切换与工作区覆盖设置。
- 将 `docs/feature/session-topics.md` 设为 `Status: shipped`，同步更新受影响的现行功能文档（[graph-context.md](../feature/graph-context.md)、[local-daemon.md](../feature/local-daemon.md)、[persistent-work.md](../feature/persistent-work.md)、[desktop-client.md](../feature/desktop-client.md)），并使用 `git mv` 将本规格移至 `docs/spec/archived/<YYYY-MM-DD>-session-topics.md`。
- 验证：`cargo test --locked --offline --workspace --features desktop`、Minimal/Research bundle 检查及 `nsh check` / `nsh test`。
