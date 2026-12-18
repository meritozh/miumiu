# 持久上下文与记忆

MiuMiu 通过内嵌的 MMDB 同时提供面向会话连续性的**持久上下文**与从对话中提炼的**记忆**。所有记录带有显式版本号与来源引用（`RecordPin`）。

## 持久上下文与会话连续性

- **全量原文留痕**：所有 Bundle 都会持久化用户原文、助手消息、工具调用与工具结果；工具调用与结果先落盘，再向模型提供受限视图。
- **轮次**：每条原文都属于一个轮次。聊天消息、Work 回合、委派任务和直接工具调用各开一轮；delegate 的子图把工具调用写进发起它的聊天轮次，图里的 agent 节点另开一轮。轮次结束时，状态、错误、用量与耗时写进 MMDB 的关闭记录，会话视图与会话列表都从这里读状态，未结束的轮次显示为运行中；清空会话、撤销、Work 回执等是自成一轮的单条记录。重启后，除了等待核对的 harness 尝试，未正常结束的轮次都会关闭（尝试已有结果的用该结果，否则为 Interrupted），轮次里没有结果的工具调用记为效果未知，发起轮次已关闭的子图不再续跑。
- **记忆召回**：启用 `knowledge/memory` 后，每个轮次的第一个模型请求前带上记忆（`ContextCoordinator::memory_prefix`）：个人记忆按最近修订排序，全部注入，上限 `2 KiB`；知识记忆按与用户消息的词项匹配排序，补足到总计 `8 KiB`（含说明文字）。注入的文本只在请求里，不写进历史、通知或产物，也不算轮次的来源，所以修改、遗忘或清除记忆不影响任何已有回答。原生聊天、图的受限 agent 节点与持久 agent 轮次只在这一轮实际所走的路由通过与话题路由相同的可信 provider 检查（`Registry::route_trusted`：路由链上的 provider 都是聊天所用的 provider 或列在 `llm.memoryInference.trustedProviders` 里）时才带个人记忆；原生聊天的 harness profile 钉了别的 provider 的模型，或 `chat` 路由回退到不受信任的 provider 时都不带；Work 不注入。
- **`context` 工具**（`knowledge/memory`）：只读，命令是 `search_history`（按文本跨会话或在一个会话里找记录）、`history`（按顺序列出一个会话的记录）、`inspect`（按精确 pin 看一条记录）与 `read`（按字节分页读原文）。它不保存任何东西，也不接受记忆的 pin，所以记忆不会出现在工具结果里；会话已过期的原文显示为「原文已过期」。Work 有自己的 `context` 工具（读本 Work 的输入、来源、笔记与产物，可保存带来源的笔记），不受影响。
- **工作上下文（Working Context）**：每次 `Run` 保留最多 8 个工作上下文修订，记录输入、授权目标、来源、检查点、近期事件引用及非对称话题窗口的 token 差值遥测。普通聊天可通过 `GET /v1/sessions/{session}/runs/{run}/working-context` 查看；开启 `shadowPlannerEnabled` 时仅对比候选规划与实际请求而不替换模型输入。
- **交互入口**：
  - CLI：`miumiu context history <session>`、`miumiu context topics <session>`、`miumiu context source <session> <sequence> --offset 0 --limit 8192`。
  - 终端会话命令（`miumiu chat`）：`/topics`、`/topic <id|auto>`、`/reply <item_id>`、`/quit`。查看历史与原文用上面的 `miumiu context` 子命令。

## 记忆

记忆只存两类东西：关于你的个人信息（`personal`）和关于外界的知识（`knowledge`）。每条记忆是一段不超过 `1 KiB` 的文本，带修订号，出处是「从对话提炼」（`distilled`）或「你写的」（`owner`）。提炼出的记忆以原始历史记录为来源，每个修订至多 8 个；个人记忆只来自你发的消息。你写或改写的记忆没有来源。

- **召回**：见上文「记忆召回」。回答不依赖记忆，所以改写、遗忘或清除一条记忆不会隐藏任何已有回答。
- **来源的状态**：查看一条记忆时，每个来源显示所在会话、序号与开头的原文；会话过期后显示「原文已过期」（记忆照常可用），会话被清除后这条记忆也一并失效。
- **写入**：提炼器从聊天会话里提炼（见下文「提炼」），你也可以自己写。

### 提炼

启用 `knowledge/memory` 后，daemon 的一个后台任务每分钟检查一次聊天会话（会话列表里的会话，不含 Work、工作流图与直接调用工具的会话），每个会话同时最多跑一轮提炼：

- **触发**：会话最后一条记录之后闲置满 `memory.distill.idleMinutes`（默认 10 分钟），或上次提炼之后关闭的聊天轮次满 `memory.distill.turns`（默认 32 个）。`memory.distill.enabled: false` 时不提炼。配置见[客户端与本地服务](clients-and-daemon.md)。
- **水位**：每个会话记着提炼到哪条记录，水位之前的记录都已经看过（读进去的和跳过的都算）。一轮只读水位之后、所属轮次都已关闭的记录，还在进行的轮次等它结束。
- **读什么**：聊天轮次里你发的消息、assistant 已完成的回答（只作上下文，不能作来源），以及注册时标为可提炼的工具的成功结果（目前只有 `web_search` 与 `web_fetch`；shell、文件、`context`、MCP、skills 的结果不读）。撤销了的轮次不读；清空会话只清视图，之前的内容照常提炼。每条记录最多取 `8 KiB`，一轮按顺序取完整的记录，合计不超过 `32 KiB`，剩下的下一轮再读。另外附上当前的个人记忆（最近修订在前，至多 `8 KiB`）和与新内容匹配的知识记忆（至多 `8 KiB`），都带编号。
- **一次模型调用**：路由键 `memory`，没配置时走 `general`。会话内容只发给可信的 provider（与话题路由同一条规则），否则这一轮不发，日志里每个会话提示一次。模型按固定的 JSON 格式回答至多 16 条变更：新增（类别、文本、来源记录编号）、改写（记忆编号、文本、来源）、遗忘（记忆编号）。提示词要求只记少量、长期有用的事实：个人记忆是关于你的事实，知识记忆是对话或网页里学到、以后用得上的事实；不记密钥、凭据，也不记一次性的任务状态。
- **校验**：不合规的变更丢弃并记日志，其余照常写入（不合格式的单条变更也只丢这一条）：来源必须是这一轮读进去的记录，1 到 8 个，assistant 的回答不能作来源，个人记忆只能来自你的消息；改写和遗忘只能针对提炼出的记忆，你写的或改写过的不动；同一条记忆一轮只改一次；与已有记忆文本相同的新增不写。
- **先记计划再写**：通过校验的变更先作为计划存下来，再逐条写入 MMDB（每条的操作 id 由计划摘要和序号决定，重写不会重复），全部写完后同时推进水位、删除计划。写入时这条记忆已被你改过（修订号不符）、已遗忘或已清除，这条变更丢弃。daemon 在写入中途退出，下次启动先写完遗留的计划，然后才会再提炼。
- **失败**：模型调用失败、回答不是要求的 JSON，或没有可信的路由时，水位不动，这个会话从 1 分钟起按倍数等待，最长 1 小时后再试。


### 过期

同一个后台任务也让闲置的聊天会话过期：会话最后一条记录（以及会话记录的最近活动，例如改名）之后闲置满 `memory.decayAfterDays`（默认 90 天，`0` 不过期）时：

- **先提炼**：提炼开着时，水位要覆盖会话的最后一条记录才过期，否则先提炼（可以连跑几轮），这一轮提炼失败或没有可信路由就不过期，下一分钟再试；`memory.distill.enabled: false` 时直接过期。
- **阻止过期的**与阻止清除的相同：还在运行的轮次、由这个会话授权且未结束的 Work、这个会话里未结束的工作流图，以及 daemon 的默认会话（默认会话暂不过期，第 6 步换成轮换）。会话正在接收消息时这一次跳过。
- **过期时**：会话列表要显示的标题、预览、轮次数与状态先固定到会话记录里，然后 MMDB 把会话标为 Expired，后台分批删掉正文；记录头与来源边保留，所以从它提炼的记忆照常可用，查看来源时显示「原文已过期」。
- **过期之后**：会话照常列出，带 `expired_at_ts` 和过期前的标题与预览（改名仍然生效）；打开时没有内容（快照带 `expiredAtTs`，不加载会话）；向它发消息、清空、截断重提、直接调用工具与分叉都返回 409；`DELETE /v1/sessions/{id}` 只把它从列表移除；它仍可以清除。

### 你的控制

daemon 路由（与其它路由同一份本地能力认证；未启用 `knowledge/memory` 时返回 `503 feature_unavailable`）：

| 路由 | 作用 |
| --- | --- |
| `GET /v1/memories?class=&cursor=&limit=` | 列出未遗忘的记忆，最新修订在前；不带 `class` 时先个人后知识。`next` 是下一页的 `cursor`。 |
| `GET /v1/memories/{id}` | 查看一条记忆（含已遗忘的）及每个来源的会话、序号、状态与摘录。 |
| `POST /v1/memories` | 手写一条：`{"class":"personal","text":"…","operationId":"<ulid>"}`，返回 201。 |
| `PATCH /v1/memories/{id}` | 改写：`{"text":"…","expectedRevision":2}`。写一个新修订，出处变为你，来源清空；修订号不符返回 409。 |
| `DELETE /v1/memories/{id}?expectedRevision=` | 遗忘：不再列出、不再召回，旧修订仍可按 id 查看。 |
| `POST /v1/memories/clear` | 遗忘所有提炼出的记忆，你写的和改写过的保留，返回 `{"forgotten": n}`。 |

`operationId` 可选：带上同一个值重试会得到第一次的结果。记忆 id 是 ULID。

CLI（经由 daemon）：

```text
miumiu memory list [--class personal|knowledge] [--json]
miumiu memory show <id> [--json]
miumiu memory add --class personal|knowledge <text>
miumiu memory edit <id> <text> [--expected-revision <n>]
miumiu memory forget <id> [--expected-revision <n>]
miumiu memory clear [--yes]
```

### 清除一个会话

清除由你发起，先预览再确认：

1. `GET /v1/sessions/{id}/purge` 返回预览：从这个会话提炼的记忆（含已遗忘的）、这个会话的分叉（它们有自己的副本，不受影响）、阻止清除的东西，以及确认摘要 `digest`。阻止清除的有：还在运行的轮次、由这个会话授权且未结束的 Work、这个会话里未结束的工作流图，以及 daemon 的默认会话（`default` 只能清空，不能清除）。
2. `POST /v1/sessions/{id}/purge`，请求体 `{"digest":"…"}`。摘要只覆盖会话的位置与要失效的记忆集合：预览之后会话多了记录，或那些记忆有了新修订，摘要就不再相符，返回 409（`preview_changed`），请重新预览；还有阻止清除的东西时返回 409（`blocked`，附 `blockers`）；会话不存在或已清除返回 404。

清除之后：

- 会话从列表中消失，打开或向它发消息返回 404；它的记录在所有视图里不可用，依赖它们的其它记录也一样；从它提炼的记忆随之失效。其它会话里已经给出的回答保持可见。
- daemon 在 MMDB 之外为这个会话保存的副本一并删除：输入队列、harness 账本里它的回答正文与待投影的结果、话题、Work 前台受理的提案与对话绑定、已结束的工作流图运行、运行记录与会话记录。
- 正文与 checkpoint 正文由后台分批删除，同时抹掉记录头里的轮次错误文本；daemon 重启后接着做，没删完的副本先补删。
- `DELETE /v1/sessions/{id}`（桌面端在用）目前仍只是从列表中移除会话、保留原文，第 6 步改为清除。

CLI：`miumiu session purge <id>` 先显示预览，输入摘要的前 8 位或 `purge` 确认（`--yes` 跳过确认）；有阻止清除的东西时直接退出。

## 旧的证据记忆（M3 第 5 步删除）

证据记忆栈仍在，但已不参与召回，模型也不能再写入。它采用四层权威模型，所有可变记录均带显式版本号，修改操作必须提供 `--expected-revision` 并拒绝并发冲突：

1. **Exact Evidence**：对观察事实的权威记录（用户原话与修正等）。记录头与审计事件不含可擦除正文，正文存放于独立 payload 记录。
2. **Claims & Entities**：由 Evidence ID 支撑的可修订解释。Claim 涵盖 `user_profile`、`user_preference`、`user_note`、`external_fact`、`workspace_fact`、`artifact_content`、`system_fact`、`assistant_commitment` 等领域。
3. **Semantic Relations**：采用封闭词表（`Supports`、`Contradicts`、`Supersedes`、`About`、`RefersTo`、`DerivedFrom`、`CanonicalizesTo`）的有来源类型化断言。
4. **Derived Records**：召回排序与召回案例，不能改写原始 Evidence。

所有面向用户的记录引用均带类型前缀：

```text
evidence:<ulid>            claim:<ulid>               entity:<ulid>
relation:<ulid>
```

旧数据中的 `proposal:`、`review:`、`artifact-collection:`、`artifact-snapshot:`、`artifact-passage:` 记录仍可按类型前缀查看、撤回与清除；生成它们的 Dream/Lawyer 管线与导入入口已删除，存储随 M3 格式升级删除。

### 旧栈的撤回（Retract）、清除（Purge）与重置（Reset）

| 操作 | 语义 |
| --- | --- |
| **Retract** | 在预期版本上停用记录及其活跃依赖闭包，不再参与召回，但保留正文与结构审计历史。 |
| **Purge** | 两阶段（`preview` + `confirm` 令牌）清除单条记录及其依赖闭包的 payload 并撤销源码 pin，保留无正文的结构审计记录（底层 LSM 写入 tombstone）。 |
| **Reset** | 离线命令 `miumiu memory reset`（要求 daemon 已停止）：经预览与完整摘要确认后，将旧 `state-v2/content-v2` 移入同级隔离目录并新建新 era，保留 `state-v2/runtime-context-v1` 运行时身份并失效旧内容投影。 |

### 旧栈的运维 CLI

常规记忆命令通过 daemon 的 `POST /memory/operator` 执行（导出原文走原始字节流下载路由，流式校验长度与 BLAKE3 摘要，并拒绝覆盖已有文件），必要时自动连接 daemon。`source-export` 目前对任何证据都返回 409：pin 绑定的是运行时存储里会话条目或工具调用的修订号，而这些原文现在只在 MMDB 历史中；M3 的新记忆记录会直接钉在历史原文上。

```text
miumiu memory search <query> [--limit <n>] [--json]
miumiu memory remember --operation-id <ulid> --domain <profile|preference|note> <evidence-text> [--proposition <text>]
miumiu memory inspect <typed-id> [--revision <n>]
miumiu memory correct --operation-id <ulid> claim:<ulid> --expected-revision <n> <correction-text> --proposition <text>
miumiu memory retract <typed-id> --expected-revision <n>
miumiu memory purge preview <typed-id>
miumiu memory purge confirm <preview-token>
miumiu memory feedback --operation-id <ulid> --case-id <ulid> --case-revision <n> --kind <kind> [--candidate <typed-id> --candidate-revision <n>]
miumiu memory source-export evidence:<ulid> --output <new-path>
miumiu memory reset
```
