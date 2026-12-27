# 组合根与契约边界

MiuMiu 在编译期将各能力模块静态装配为强类型运行时服务。依赖方向单向收敛：`miumiu-core` 与 `mmdb` 位于最底层，`miumiu-contracts` 定义跨模块接口，根包 `src/composition/` 作为唯一组合根完成装配与有序停机。

## `CoreComposition` 启停生命周期

实现见 [root.rs](../../src/composition/root.rs)。

1. `plugin-config` 载入配置，校验每个 profile 的键和 id、修订号、授权及模型路由。未知能力会阻止启动，未选中的 profile 也要通过校验。
2. 检查 `miumiu-runtime-v7` 和 `mmdb-content-v7`，打开运行时库和内容库。组合根建立模型注册表、路由、沙箱和工具注册表。
3. 补删上次清除会话时未删完的副本，再恢复中断的尝试和轮次。组合根装配提示词、Agent 工厂、原生工具、Skills、委派和 MCP。随后恢复 Harness、启动投影重试并绑定会话。只有默认授权含 `knowledge/memory` 时才启动会话维护，其中记忆提炼还需 `memory.distill.enabled`。
4. 启动失败和正常停机都由 `CompositionCleanup` 收尾。它停止后台任务，终止会话中的执行，释放 Harness 注册，断开 MCP 并撤销工具注册。

## 契约划分（`miumiu-contracts`）

`crates/miumiu-contracts/src/lib.rs` 划分跨模块边界，以类型与 trait 为主；`daemon` 模块另含客户端共用的进程与身份校验实现（如 `spawn_daemon_process`、`daemon_identity_proof`）：

| 契约模块 | 跨边界语义 | 持有方与职责 |
| --- | --- | --- |
| `llm`, `model`, `agent_event` | 模型请求、用量、模型客户端 `ModelClient` 与流式事件 | 每个 Provider 实现 `ModelClient`；`LlmRouter` 绑定路由，由内置执行循环（`src/llm/providers/agent_loop.rs`，不是契约）经宿主授权推进轮次。 |
| `tool`, `prompt`, `workspace` | 工具定义/执行处理器、提示词贡献/渲染、沙箱资源约束 | `ToolRegistry` 管理作用域与派发校验；`PromptRuntime` 负责排序与按能力过滤；`Sandbox` 校验工作区目标。 |
| `execution`, `harness` | 模型预算预留与结算、Harness 能力与原生回执 | 宿主签发执行租约、选择 Harness、提交效果并结算用量。 |
| `session`, `run`, `context`, `working_context`, `memory` | 会话事件、运行输入与结果、源码分页、单次运行 pin 与敏感文本识别 | `SessionRuntime` 与 `RunEngine` 投影持久事实；上下文与记忆模块读取时核对访问权与最新源码版本。 |
| `extensions`, `mcp` | Skill 发现与 MCP 工具调用 | 技能加载器管理包，MCP 客户端管理连接，工具桥同步注册。 |
| `daemon`, `log` | 守护进程协议类型与日志查询 | 由存储与追踪组件发布，HTTP 与桌面端共享同一视图。 |

## 能力作用域（`FeatureProfile` / `FeatureSnapshot` / `FeatureScopeId`）

- **唯一权限来源**：`FeatureProfile` 是 Agent 能力的唯一定义源。它的 `features` 每项是 `{ feature, config }`（`ProfileFeature`），每个特性至多一条；没有实例 id 这一层。重复的特性、非法或未知的特性在打开存储前即被拒绝。
- **不可变快照**：每个配置好的 profile 生成不可变的 `FeatureSnapshot`，包含 `profile_id`、`profile_revision`、以 `FeatureId` 为键的授权（每项只记配置摘要 `configDigest`）及整体摘要 `feature_digest`（域名 `miumiu.feature-profile.v2`，裁剪出的子快照为 `miumiu.feature-snapshot.v2`）。工具按自己声明的 `FeatureId` 在快照里查找授权。
- **进程内作用域**：`FeatureScopeId` 仅存在于当前进程内存（`FeatureScopeId::GLOBAL` 用于 daemon 级工具，每个 Agent/worker 分配独立作用域），永不持久化；持久化记录只保存 `(profile_id, profile_revision, feature_digest)`。
- **能力衰减**：派生子 Agent 时，只能按特性名对父级 `FeatureSnapshot` 做子集裁剪（`attenuate`），无法新增特性或修改已有特性的配置。

## `ToolRegistry`、`PromptRuntime` 与 `AgentFactory`

- **`ToolRegistry`（`src/tools/registry.rs`）**：
  - 按 `(FeatureScopeId, name)` 索引工具。同作用域重名直接失败关闭（fail-closed）；局部作用域覆盖全局注册；每条注册带代次编号，释放 `ToolRegistration` 守卫时仅卸载自身代次。
  - 每轮派发前，依据 `FeatureSnapshot` 冻结不可变 `ToolSetSnapshot`；实际派发时再次核对 `FeatureScopeId` 与 `feature_digest`，保证模型可见集合与可执行集合完全一致。
  - 工具用 `ToolEffectContract` 声明副作用。内置驱动按 `ApprovalClass` 和运行模式决定是否需要审批。`write` 和 `edit` 属于工作区编辑，`delegate` 属于子调用。只有标为 `distillable` 的成功结果可用于记忆提炼，目前是 `web_search` 和 `web_fetch`。
- **`PromptRuntime`（`src/agent/prompt.rs`）**：按 ID、优先级、目标位置（静态 `System` 或动态 `Ephemeral`）与可选 `FeatureId` 条件管理提示词片段，在渲染轮次时按 `FeatureSnapshot` 过滤，核心人设不提前声明未启用的可选工具。
- **`AgentFactory`（`src/agent/factory.rs`）**：为每个 Agent 分配独立的进程内 `FeatureScopeId`、不可变 `FeatureSnapshot`、按快照过滤的提示词快照及同作用域的 `ToolRegistry` 视图。
