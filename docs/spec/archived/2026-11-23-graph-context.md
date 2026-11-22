# miumiu 持续上下文与动态工作流：技术方案

S1–S4 的上下文与动态工作流接入方案。操作与复验路径按原方案所在版本解读。

状态：实现说明 v0.6，2026-09-09。S1 至 S4 已实现；首轮真实任务驱动的修正及验收记录见[质量验收](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/CONTEXT-ACCEPTANCE.md)。旧数据不迁移，新运行使用独立的版本目录。依据见 [Feature Doc v1.0](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/FEATURES.md)，配套 [mmdb 上下文内核方案](https://github.com/meritozh/mmdb/blob/e6210bc56c774c6c89fdcdf7c39132ffff46e866/docs/CONTEXT-DESIGN.md)。

## 推荐方向

在现有 `SessionAgent`、`AssistantMemory` 和 `GraphEngine` 上推进，增加一个统一的上下文协调模块。mmdb 保存原始历史及可复用上下文；协调模块负责保存时机、工作上下文组装和窗口切换；现有运行库继续管理运行、工具执行及工作流状态。

S1 的独立 harness 与 S2 至 S4 的应用接入使用同一个上下文契约。普通聊天、graph 工具、受限 agent、子 agent 和 Rhai 的 `agent()`、`tool_call()` 均连接持久历史。Rhai 的 `call()` 是函数指针内置函数，实际工具调用使用 `tool_call(name, args)`。

S1 已提供 `MemoryDatabase::create_context`、`open_context` 与 `context(ContextAccess)`，支持类型目录、来源对象、关系查询、召回及原始历史。接入新契约的代码应使用 `mmdb::context`，具体请求与边界见 [mmdb 接口约束](https://github.com/meritozh/mmdb/blob/e6210bc56c774c6c89fdcdf7c39132ffff46e866/docs/CONTEXT-DESIGN.md#统一接口的操作约束)。常规聊天使用 `ContextCoordinator`；旧 Dream、Lawyer 与 operator 接口保留为单独的兼容能力，不承担新上下文的激活前置条件。

## 当前代码与目标的衔接

以下核对日期为 2026-09-08，仅说明代码现状。

| 文件 | 当前职责 |
| --- | --- |
| [会话运行时](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/chat_runtime.rs) | 同 session 串行运行；用户原文提交后调用模型，终止记录提交后发布完成 |
| [上下文协调](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/context/mod.rs) | 共享 mmdb 句柄，持久意图、原文写入、召回、检查点与重启恢复 |
| [运行存储](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/store.rs) | 执行事实与可重建展示缓存；聊天及工具原文读取经 mmdb 验证 |
| [模型循环](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/llm/providers/agent_loop.rs) | 每次请求重新检查预算与动作可用性，原生流式消息及工具结果成组持久保存 |
| [工作窗口](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/context/window.rs) | 按实际模型上限生成并确认检查点，再替换有限工作消息 |
| [规划变更](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/graph/engine/context_changes.rs) | 三类重规划原因、版本检查、已执行事实保留及调度重建 |
| [业务动作](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/context/actions.rs) | 可信工具绑定、输入与对象检查、实际权限和结果回写 |

模型工作消息快照与 UI 缓存不是完整历史权威。清空会话视图和 undo/redo 记录展示状态，不删除原文；明确的上下文整库 reset 则覆盖原文及整理后的内容。

## 模块之间的数据流

```mermaid
flowchart TD
    U["用户输入与传输层"] --> S["SessionAgent：会话与运行"]
    S --> C["ContextCoordinator：保存、召回、窗口"]
    C --> M["mmdb：统一上下文入口"]
    S --> A["Agent：模型与工具循环"]
    A --> C
    A --> T["工具执行：权限、结果、效果状态"]
    T --> C
    G["GraphEngine：计划与执行记录"] --> C
    S --> R["RuntimeStore：运行与恢复状态"]
    G --> R
```

`ContextCoordinator` 是应用内部的统一协调模块。它接收已存在的 mmdb 句柄及运行存储，不自行创建数据目录、模型客户端或第二套召回实现。传输层调用它的统一能力，TUI、CLI、HTTP 与桌面界面不各自实现保存和窗口切换。

| 数据 | 权威管理方 | 其他地方的表示 |
| --- | --- | --- |
| 原始对话、工具调用及结果 | mmdb 的 session 历史链 | UI 和模型消息都是可重建的读取视图 |
| 对象、关系、来源与推断 | mmdb 的 ontology 记录 | 工作上下文只保留选中的内容和引用 |
| 检查点内容及历史位置 | mmdb | RuntimeStore 可以保存当前采用的检查点引用 |
| 当前执行步骤、效果状态、计划及模板版本 | miumiu 运行库 | mmdb 可引用结果并保存可复用经验 |
| 模型窗口内的消息集合 | ContextCoordinator 与 Agent | 随预算重新组装，不改写历史权威 |

## S2：统一历史与自主保存

### 原始历史写入

1. 接收到用户消息后，先追加到 mmdb 历史，取得稳定引用，再发起模型调用。
2. 将 assistant 内容及工具调用从实际生成、执行路径送入可等待的持久化接口。工具调度必须等待调用意图写入成功。
3. 工具返回后，先保存完整结果和效果状态，再把结果交给后续推理。流式内容按同一消息身份持续保存，终止时记录完成、失败或中断状态。
4. UI 事件引用已保存的消息身份。显示端可以落后并重新读取；落后不会导致权威历史缺项。

权威写入位于模型与工具执行路径，broadcast 只提供展示通知。已开始记录的请求设置不可重放标记；provider 重试或 fallback 不得跨过已经产生历史或外部效果的边界。

统一工具读取、graph 和 Rhai 返回的上下文副本携带来源 pin；后续模型消息保留本轮已使用的来源依赖。来源被清除后，读取这些派生载荷也会被拒绝。依赖数量与深度超过预算时明确失败，尚未提交且永久无效的存储意图会被移除，不阻塞其他会话继续写入。

若工具已经调度，进程在记录结果前中断，恢复时保留调用意图，并根据现有 `ToolEffectContract` 判断是否可以查询结果或安全重试。无从确定的写入继续标记为 `EffectUnknown`，不能因为历史里暂时缺少结果就重新执行。

### 自主保存与召回

执行任务的 agent 使用统一上下文能力，保存目标、约束、决策及理由、关键观察、未完成事项和产物引用。上下文写入携带来源与推断身份，经 mmdb 校验并提交后即可参与召回。

这条常规写入路径落实已经确认的产品行为，替代对这类内容强制等待提案裁决的流程。现有 Dream、Lawyer 和 operator 工具可以继续承担整理、检查与人工修正；新接口不通过伪造用户身份激活内容。

日常召回优先使用整理后的内容，需要核对或补充时再展开历史。调用范围从当前用户取得，任务、项目和对象提供相关性筛选；来源 agent 和 session 不形成默认隔离。

完整原文保留与模型输入组装分别处理。现有工具的 `MemoryExposureContract` 用于约束自动整理和模型暴露的字段，不作为截断原始历史的依据；显式历史读取仍经过当前用户范围、记录可用状态和模型预算检查。

当前召回注入最多 12 条、8 KiB，按每两个 UTF-8 字节一个 token 保守估算约 4,096 token；还受当前模型窗口预算约束。完整原文不受摘要预算截断。不承诺召回准确率或 token 节省比例。

### 两个存储之间的完成边界

历史和运行状态位于不同数据目录，不能把两次写入当作原子事务。继续使用现有 durable intent、outbox 及幂等回执模式：运行库先保存操作意图，mmdb 以同一操作 ID 写入并返回回执，运行库再确认完成。

运行的正常完成和窗口切换必须等待所需历史写入确认。中断后根据回执重放缺少的确认步骤，不重复追加历史，也不因重复处理 outbox 而重复调用外部工具。运行库的意图记录是恢复材料；mmdb 的已提交历史才是原文读取权威。

结果与调用按历史可读性关联：工具修订了刚刚读取的对象、关系或动作后，旧版仍可作为这次调用的原始依据；执行前的当前版本校验继续生效。若中断调用的来源已清除，或新增结果会超过依赖预算，恢复保留现有原文并在运行库标记 `EffectUnknown`，不伪造结果内容，也不重复调度。已确定的运行结果不会被再次恢复覆盖。

## S3：窗口切换与同 session 恢复

### 三种身份分别使用

| 身份 | 生命周期 |
| --- | --- |
| session | 用户的一段连续会话，跨模型窗口保持不变 |
| run | 当前执行任务及其步骤状态，恢复时继续定位同一运行 |
| window | 本次加载给模型的有限工作上下文，可被下一窗口替换 |

检查点保存当前目标、约束、进度、下一步、选定记录引用和历史位置。运行计划由运行库管理，检查点引用对应运行及计划版本，不复制一套可独立修改的计划。

顶层会话使用 session 检查点，嵌套 agent 使用按 run 隔离的检查点。子运行保留 `parent_run` 来源，不能发布 session 检查点；主窗口不加载子运行的内部提示。工具调用和结果按稳定调用身份配对，其他运行插入用户消息不会把已经记录的结果误判为效果未知。

### 切换流程

1. 在下一次模型调用前检查预算，计算系统输入、近期消息、召回内容、预留输出及保存检查点所需空间。
2. 接近预算时进入保存阶段，在已发起工具调用全部得到终止记录或明确效果未知状态的边界建立检查点。切换期间的新用户输入继续归属同一 session，排队后按顺序处理。
3. agent 保存任务检查点；协调模块确认原始历史已提交到指定位置，并确认检查点及引用可以读取。
4. 为同一 session 和 run 组装新窗口：加载检查点、选定上下文，以及检查点之后尚未处理的历史。工具调用及结果成组读取，避免给模型孤立的工具结果。
5. 继续原任务。后续交互追加到原历史链，恢复时读取过的消息不再写入。

预算以实际选择的模型能力为依据，优先使用已经核对的模型目录元数据；未知时需要明确的运行预算，不能把未知值当作无限窗口。当前输出预留不超过 4,096 token 及总窗口的四分之一，另保留总窗口 10% 作为余量；检查点预留为总窗口的八分之一，限制在 256 至 1,536 token。输入计入序列化消息、系统指令、工具定义及协议开销。具体计算见 `WindowBudget`。

`/compact` 排队请求在下一次模型调用前建立检查点。检查点保存、读回确认或空间检查失败时保留原工作上下文并报告失败，不执行清空窗口的步骤。检查点生成前固定父检查点、已消费的历史位置和可用性 epoch，提交时再次验证；生成期间到达的新历史保留在检查点之后。同 owner 的修订、撤回或清除使旧 epoch 检查点不能作为当前恢复依据。

历史可读与当前有效性分别检查：普通修订不抹去旧检查点派生的原文或已经发生的工具结果；恢复入口先调用 `validate_current`，不只依赖 `read` 或记录自身的 `current_state`。建立新检查点时，最新历史来源若传递依赖已过时，则追加元数据恢复边界并同步 history sequence，再保存当前 anchor。历史来源继续保留，以便后续清除传播；任意清除和历史事件撤回由 MMDB 的脱敏 epoch 保守失效。恢复只读现有原文，缺少终止结果的调用记为效果未知，不调用工具来“恢复结果”。

OpenAI Agents SDK 的 SQLite session 实现按 session 保存消息，并以消息 ID 恢复顺序；这里借鉴会话身份与有序存储的分工。我们增加稳定外部引用和重复写入校验，不照搬其可变历史操作。[SQLiteSession 源码](https://github.com/openai/openai-agents-python/blob/main/src/agents/memory/sqlite_session.py)

LangGraph 的检查点结构分别保存父检查点和 pending writes；这里借鉴检查点与未完成写入分别记录的恢复机制。产品已确认的历史链继续保持在同一 session 中。[LangGraph checkpoint 源码](https://github.com/langchain-ai/langgraph/blob/main/libs/checkpoint/langgraph/checkpoint/base/__init__.py)

这些参考用于比较机制，不新增 Python 运行时或框架依赖。

## S4：上下文驱动的动态工作流

初始规划请求加入选中的上下文及版本引用。步骤执行前按目标和输入取得相关上下文，结果只作为参考数据进入模型；工具可用性与权限仍由 harness 判断。

重规划原因扩展为新证据、执行失败或用户约束变化。请求携带当前计划版本、已完成执行及效果记录、变化来源和上下文引用。planner 返回后先运行现有 graph validator，并检查其基于的计划和约束版本仍有效，再切换活动计划。

成功步骤与待评估证据在同一次运行状态提交中保存，后续步骤等待证据评估完成。子 graph 返回其活动计划定义的输出；重规划后的父节点不再按旧模板选择输出。

已完成动作保留稳定执行身份及结果。运行中的动作先完成或被明确停止，新的计划调整后续步骤。效果未知的写入进入核对流程；重规划不能把它重新解释为未执行。现有节点、重试和重规划预算继续生效，自主调整不意味着无限循环。

模板版本保持不可变，运行启动时取得模板版本快照作为初始计划。模板运行允许在原有预算内重规划，各运行只修改自己的计划版本。结构、工具约束及所选验证场景通过的改进可另存为模板新版本，并关联原版本、验证结果和来源运行；后续任务显式选择需要的版本。

业务动作描述由 mmdb 查询，实际工具绑定留在 miumiu。调用前读取对象及动作的版本、输入和前置条件，按执行结果写回关联记录。动作定义本身不增加执行权限。

## 实施位置与阶段验收

| 阶段 | 主要文件位置 | 独立验收结果 |
| --- | --- | --- |
| S1 | mmdb 的上下文内核，见[配套检查清单](https://github.com/meritozh/mmdb/blob/e6210bc56c774c6c89fdcdf7c39132ffff46e866/docs/CONTEXT-DESIGN.md#第一阶段-s1可独立使用的上下文内核) | 独立 harness 定义类型、保存原文和对象、重开后沿关系找回来源 |
| S2 | `src/memory/system.rs`、`src/memory/pipeline.rs`、`src/runtime/chat_runtime.rs`、`src/runtime/store.rs`、`src/runtime/conversation.rs`、`src/tools/rig_bridge.rs`；新增 `src/runtime/context/` 模块 | 普通聊天和工具记录可从 mmdb 完整回读，agent 新保存的相关内容可被下一次召回 |
| S3 | `src/runtime/context/`、`src/agent/core.rs`、`src/llm/providers/agent_loop.rs`；各传输层接入统一的读取与窗口能力 | 至少三次窗口切换后 session 和 run 保持一致，历史顺序、消息身份及调用结果关联完整 |
| S4 | `src/runtime/graph/planner.rs`、`engine.rs`、`model.rs`、`validator.rs`、`templates.rs` 及运行驱动 | 三类变化可分别触发有效重规划；执行事实可追溯；同模板的运行相互独立 |

实现跨越两个仓库。每阶段有独立契约与回归测试；最终验证使用基线导出的隔离副本，仅叠加本次改动，排除预先存在的桌面和传输层工作。

合并 Nucleus 与 daemon 重构后，新启动路径为 `state-v2/context-v1` 与 `state-v2/runtime-context-v1`，分别保存上下文和执行状态。按已确认策略从新目录起步，不实现旧聊天与记忆迁移，旧目录不被普通启动改写。reset 使用现有租约和可恢复重置机制，普通启动不隐式删除数据；相关规则见 [mmdb 数据兼容与恢复](https://github.com/meritozh/mmdb/blob/e6210bc56c774c6c89fdcdf7c39132ffff46e866/docs/CONTEXT-DESIGN.md#数据兼容与恢复)。

所有 bundle 都持久化当前会话的原文与工具回执；`knowledge/memory` feature 控制模型可见的 `context` 工具和跨会话召回。action 绑定继承底层工具的 feature，并固定 feature instance 与工具契约。执行时沿用本轮已验证的工具快照；恢复时不得把同名工具的其他 instance 当作原绑定。启动必须先加载全部 feature 工具、恢复 action 绑定并发布完整工具快照，再启动恢复中的工作流。

## 测试与故障场景

各阶段优先使用现有 mock 模型和确定性的工具 fixture，覆盖：

- agent 自主保存后，新 session 和另一个 agent 能召回相关内容，并展开来源；不同用户范围不串读。
- UI 消费事件落后时，历史读取仍能补齐完整记录；工具开始和结果之间中断时，保留可解释的效果状态。
- 写入成功但确认消息丢失时，重启和 outbox 重试只产生一个历史事件。
- 原文超过当前证据文本上限时，仍可逐段回读完整内容，模型窗口只使用有预算的部分。
- 保存检查点前后分别中断、检查点后收到新消息、连续多次切换窗口，均保持 session、历史身份和顺序。
- 上下文已经修订、撤回或清除后，旧检查点及关系路径不会重新暴露已不可用内容。
- planner 返回前用户改变约束时，过期计划不覆盖新约束；已成功或效果未知的写入不被重复调度。
- 同一模板产生两个运行，其中一个调整计划并另存模板新版本，另一个运行及原模板版本保持可追溯。

应用接入阶段在 miumiu 根目录运行 `cargo fmt --all --check`、相应模块测试、`cargo test`、`cargo clippy --all-targets -- -D warnings` 和 `git diff --check`。需要改变 UI 的阶段还应在实际传输界面检查连续聊天、历史展开与中断提示。

2026-09-08 隔离验证记录：基线副本只叠加本次改动，`cargo test --offline --locked` 通过 578 项库测试和 17 项 CLI 测试；`cargo fmt --all --check`、`cargo clippy --all-targets --offline --locked -- -D warnings` 和 `git diff --check` 通过。CLI 原文分页与帮助输出已读取，TUI 使用实际命令和 TestBackend 渲染检查历史索引、展开页面及续页提示，HTTP 验证了 capability、完整 UTF-8 字节回读及约束版本冲突。

回归覆盖连续多窗口、完整大载荷、提交回执丢失、真实关闭重开、来源失效及复制内容、业务动作、三类重规划、部分批次恢复、子运行隔离与取消边界。模型与外部工具使用确定性 fixture，这些测试不代表真实领域任务的规划质量评测。

2026-09-09 新增真实模型验收使用公开 SQLite 文档与 ECB 历史数据，并直接重开真实任务产生的 MMDB 数据库。完整证据、失败样本、模型配置、独立数值校验和十四项能力映射见 [CONTEXT-ACCEPTANCE.md](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/CONTEXT-ACCEPTANCE.md)。

模型工具边界使用封闭的 `request` 对象描述 context 各操作，属性表在该边界采用 `{name,value}` 数组，随后归一化为同一原生类型。属性和动作参数中的引用值必须是含版本号的 `RecordPin`；类型约束、关系端点及查询 seed 仍使用各自定义的 `ContextRef`。`context read` 对模型返回带 byte offset 的 UTF-8 页，裁剪保留来源和正确的 next_offset；MMDB 原始字节不做有损替换。

工具循环默认持续到完成、取消或停滞；可显式设置模型调用数、总 token 和运行时长预算。32 次模型调用构成内部执行阶段，达到阶段边界会保留同一运行身份继续；压缩前必须写入并读回 MMDB checkpoint，checkpoint 模型调用也受同一预算约束。预算耗尽会保留已完成结果并报告明确的停止原因。规划器向模型提供原生图格式；条件边统一为嵌套 `when.condition`，不接受会隐式变为无条件边的旧平铺写法。glob 搜索受条目数和深度约束，不完整扫描通过 `truncated` 明示。

## 操作入口与恢复边界

- 模型工具 `context` 提供类型、对象、关系、动作描述、自主笔记、召回、原文搜索与按 pin 分页读取；owner、actor 和运行身份由 harness 注入。
- CLI：`miumiu context history <session>` 列出序号和引用；`miumiu context source <session> <sequence> --offset 0 --limit 8192` 读取原文。JSON 的 `bytes` 是精确字节，`text` 仅作显示，`nextOffset` 用于继续分页。
- TUI：`/history` 查看当前 session 的原文索引，`/source <sequence> [offset]` 展开；`/compact` 请求检查点。
- HTTP：`POST /context/read`、`POST /context/actions/bind` 和 `POST /graph/runs/:run_id/constraints` 均要求本地 operator capability，配置了通用 token 时还需同时提供该 token。
- CLI 用户约束更新：`miumiu workflow graph constraints <run_id> --expected-revision <n> --constraints '<JSON array>'`。daemon 正在运行时通过受保护的 HTTP 更新，避免第二个进程打开已持有租约的存储。

业务动作定义固定类型与来源版本，定义本身不授权执行。可信绑定固定现有工具及其权限、效果契约和参数映射；调用时再次检查对象版本与前置条件。动作准备和终止状态由 harness 写入；结果不确定时保持 `EffectUnknown`，同一调用身份不会自动再次调度。

动作调度前保存完成意图。若完整结果已经提交而动作终止状态尚未确认，恢复通过原始结果补写状态；既有执行身份及结果回放不会再次调用工具。

重规划提交前检查计划版本、用户约束版本和当前来源依赖。取消具有优先权；已完成节点定义必须保持一致，运行事实保留在执行账本。部分 Expand 批次只调度缺失的元素。重复写入检测使用工具的实际输入规范化接口与既有执行记录；它不证明任意 shell 命令在语义上等价。
