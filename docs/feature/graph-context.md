# 持久上下文与会话连续性

Status: shipped

用户可以在同一会话内更换模型窗口，也可以在另一个会话里找回与当前任务有关的记录，查看模型依据的原话或工具结果。MiuMiu 负责权限、工作窗口和执行。MMDB 的 Context 入口保存有序历史和检查点，Memory 入口保存可复用的对象、关系及其来源。两者通过确切的记录版本引用关联。

## 保存与召回

所有 bundle 都记录当前会话的用户原文、助手消息及工具调用和结果。`knowledge/memory` 控制模型可见的上下文工具及跨会话召回。具备权限的 agent 可以保存观察、决定、约束和产物引用，注明来源与推断身份，经校验提交后即可召回。不同 session 和 agent 可以复用同一用户范围的知识，分别保存各次执行的状态。

MMDB 在同一词项索引中按权限范围找出候选，再沿有来源的显式关系展开知识对象。普通聊天的召回前缀连同指令和 JSON 信封最多占 8 KiB。较大的记录返回短摘录及精确引用，可再按字节分页展开。修订、撤回或清除来源会影响其派生记录的可用性。上下文中的业务动作描述只用于发现动作，宿主按本轮工具快照、绑定的能力实例和权限执行。

## 窗口切换与中断

工具调用与结果先持久化，再向模型提供受限视图。同一会话内按当前焦点 `Topic` 组装非对称窗口：静态 `System` 前缀之后依次展开焦点（及显式跨引用）`Topic` 历史切片、主窗口近期跨话题纯文本短尾与 `Ephemeral` 活跃话题板及记忆召回。触发压缩或 `/compact` 时，协调器按单个超限 `Topic` 在 `CheckpointScope::Topic` 下生成并回读 `TopicCheckpoint`，推进该 `Topic` 的 `compacted_through_seq`，不覆盖同会话其他话题的原始轮次与约束；历史原文仍可通过 `context` 工具按 `RecordPin` 或 `topic_id` 无损展开。切换窗口后沿用同一会话与运行，后续消息继续追加到原历史链。重启后恢复已提交的窗口，缺少终止结果的派发保留为效果未知。清空聊天视图和撤销展示记录保留原文，显式整库 reset 则覆盖原文与整理后的上下文（含话题状态与工作对话关联）。

工作上下文服务为每次运行保留最多八个修订，记录输入、授权目标、来源、检查点和近期事件的引用，并记录非对称话题窗口相对旧全会话窗口的 token 差值遥测。普通聊天通过 `GET /v1/sessions/{session}/runs/{run}/working-context` 读取经过授权的视图；内部工作会话通过 Work 接口查看。开启 `shadowPlannerEnabled` 时只比较候选上下文与实际请求，模型仍接收原请求。

## 操作入口

- `miumiu context history <session>` 查看原文序号和引用，`miumiu context topics <session>` 查看会话下的 Topic 列表，`miumiu context source <session> <sequence> --offset 0 --limit 8192` 按页读取，`bytes` 保留原始字节，`nextOffset` 指向续页。
- 终端使用 `/history`、`/source`、`/compact`、`/topics`、`/topic <id|auto>` 与 `/reply <item_id>` 查看历史、展开来源、请求检查点及定向话题跟进。
- 需要人工裁决模型提案时，使用独立的[证据记忆](evidence-memory.md)入口。常规上下文写入成功后即可用于下一轮。

实现见[上下文协调器](../../src/runtime/context/)、[话题注册与路由](../../src/runtime/topic/)、[工作上下文服务](../../src/runtime/context/working.rs)与[上下文契约](../../crates/miumiu-contracts/src/context.rs)。
