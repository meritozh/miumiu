# 对话与多话题路由

用户在单个 `Session` 对话窗口内可以并行推进多个 `Topic`，无需手动拆窗。宿主在入站边界结合显式交互锚点与轻量前置路由判定每轮消息的话题归属，并据此裁剪上下文窗口、冻结工作区沙箱和隔离并发插话。

## 话题归属与前置路由

- **显式锚点短路**：请求携带 `topicId` 或 `replyToItemId`（例如桌面端回复历史消息或工作通知卡、CLI 指定 `--topic` / `--reply-to`）时，宿主直接确定性命中目标 `Topic`，不发起额外模型调用。
- **轻量前置路由**：无显式锚点且会话内已有 `Topic` 时，宿主调用有字节上限和超时约束的路由模型（`llm.routing.topic_router`，未配置时回退至 `llm.routing.general`），结合候选 `Topic` 状态卡与近期短对话尾部判定 `continue`、`switch`、`new_topic` 或 `ambiguous`，并可标出跨话题引用的其他 `Topic`。
- **歧义保护与失败回退**：多个待答复 `Topic` 存在归属歧义时，标记为 `ambiguous` 交由前台主模型向用户澄清；前置路由超时或失败时自动回退至最近活跃焦点 `Topic` 并保留完整活跃话题板，不阻塞对话。
- **权限边界**：前置路由仅决定本轮焦点 `Topic`、上下文切片和候选工作区提示，不挂载业务工具，也不触发或修改 `Work` 授权。

## 话题级工作区覆盖

- 每个 `Topic` 默认继承所属 `Session` / `Project` 的 `workspace_root` 与 `instructions`。
- 可通过 `PATCH /v1/sessions/{session_id}/topics/{topic_id}` 或桌面端 Inspector 为单个 `Topic` 绑定独立工作区根目录（或恢复继承）。
- 宿主在每轮执行前按当前焦点 `Topic` 冻结文件与命令工具的沙箱作用域，使同一会话可在不同轮次间安全操作不同代码仓库。

## 非对称上下文窗口与话题检查点

- **窗口组装**：每次模型调用按以下顺序组装上下文：
  1. 静态 `System` 前缀（保持稳定以利于模型端 Prompt KV-Cache）；
  2. 当前焦点 `Topic`（及显式跨引用 `Topic` 摘要）的高分辨率近期历史切片；
  3. 主窗口近期跨话题纯文本短尾；
  4. `Ephemeral` 活跃话题状态板（含 `Topic` 状态、待决关注项与关联 `Work` 版本）及记忆召回。
- **独立压缩与休眠**：触发压缩或 `/compact` 时，按超限 `Topic` 独立生成 `TopicCheckpoint`（保存目标、决策、约束、进展、待决问题及精确 `RecordPin`），仅推进该 `Topic` 的 `compacted_through_seq`，不影响同会话其他话题的原始轮次。长期未触及且无未决交互的 `Topic` 自动转为 `Suspended` 移出活跃板，再次提及或手动恢复时自动水合；模型也可随时通过 `context` 工具按 `RecordPin` 或 `topic_id` 无损展开原文。
- **统一会话账本**：`Topic` 是叠加在记录上的归属与投影维度，同一 `Session` 的所有原文、输出、通知与工具记录仍顺序写入同一 `(session, sequence)` 账本。

## 并发插话与持续工作衔接

- **Steer / Followup 隔离**：会话运行期间收到的 `Steer` 输入，仅当归属当前正在执行的前台 `Topic` 时才注入下一个运行步；归属其他 `Topic` 的输入自动转为排队的独立后续轮次（`Followup`），避免不同话题的工具沙箱与指令互相污染。
- **关联持续工作**：单个 `Topic` 可关联 `0..N` 件 `Work`。关联 `Work` 进入 `NeedsAnswer`、`Reviewable` 或 `NeedsRecovery` 时，同步刷新对应 `Topic` 的待决状态；会话空闲时立即投递带 `Topic` 标识与版本锚点的通知卡，会话忙时在当前轮次落盘后投递。

## 会话与消息操作

- **幂等提交与附件**：`POST /chat` 接受稳定 `messageId`、分离的 `canonical` 与 `model` 输入、可选 `topicId` / `replyToItemId` 以及校验后的本地附件（单个上限 `32 MiB`）。首次受理流式返回 SSE；相同 `messageId` 与载荷重试返回原始 `Run` 与回执 JSON，载荷变更返回冲突。所有会话合起来同时最多跑 20 轮：在队列里等（等上一轮结束、等你核对）的消息不算在内，20 轮都在跑时轮到的消息等其中一轮结束再开始，等的时候照样可以撤回；`/chat` 不再因此返回 503。
- **取消、编辑与分叉**：
  - `POST /chat/{session_id}/cancel` 显式取消匹配中的活跃请求（仅断开 SSE 不会取消运行）。
  - `POST /v1/sessions/{session_id}/history` 支持 `TruncateFrom` 编辑并重提历史消息。
  - `POST /v1/sessions/{session_id}/fork` 持久分叉会话。
  - `POST /v1/sessions/{session_id}/clear` 仅清空展示视图，保留 MMDB 原始记录。
- **项目分组**：通过 `/v1/projects` 创建、修改或删除 `Project`，为归属会话提供统一的 `workspace_root` 与共享 `instructions`。
