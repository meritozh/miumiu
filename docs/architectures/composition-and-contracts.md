# 组合根与契约边界

MiuMiu 在编译期将各能力模块静态装配为强类型运行时服务。依赖方向单向收敛：`miumiu-core` 与 `mmdb` 位于最底层，`miumiu-contracts` 定义跨模块接口，根包 `src/composition/` 作为唯一组合根完成装配与有序停机。

## `CoreComposition` 启停生命周期

实现见 `src/composition/bundle.rs`。`CoreComposition::start` 按严格顺序初始化：

1. **配置与能力预检（Preflight）**：加载并校验 `config.json`、每个 agent profile 的 map key / 正整数 revision / 唯一实例 ID，验证所有引用的 feature 与 provider 均已编译，并校验非空 `llm.routing` 所需的全部路由与凭据。
2. **存储兼容性校验**：在打开上下文恢复前检查 MMDB 运行时与内容库格式（含 Work 格式栅栏），防止不兼容数据被误写。
3. **拓扑顺序装配共享运行时**：依次构建 `RuntimeStore`、`Metrics`、`LlmRegistry` / `LlmRouter`、沙箱 `Sandbox`、`ToolRegistry`、`PromptRuntime`、`AgentFactory`、`RunEngine`、`ContextCoordinator`、`WorkingContext`、`SessionRuntime`，以及按 feature 门控的可选 `context` 工具与 `MemoryUpkeep`（`knowledge/memory`）、`GraphEngine`（编译了 `orchestration/work-graph` 或 `extension/mcp` 时启动；`delegate` 自己发起子调用，不需要它）、`McpClientManager`、`Skills`、`WorkflowRunner`、`Work` 运行时与 `AttemptCoordinator`。
4. **逆序回滚与优雅停机（`CompositionCleanup`）**：任意启动阶段失败或 daemon 停机时，依次停止后台驱动、中止活跃轮次与 worker、释放原生工具的 `ToolRegistration` RAII 守卫，并关闭 `WorkingContext` 与存储句柄。

## 契约划分（`miumiu-contracts`）

`crates/miumiu-contracts/src/lib.rs` 划分跨模块边界，以类型与 trait 为主；`daemon` 模块另含客户端共用的进程与身份校验实现（如 `spawn_daemon_process`、`daemon_identity_proof`）：

| 契约模块 | 跨边界语义 | 持有方与职责 |
| --- | --- | --- |
| `llm`, `model`, `agent_event` | 模型请求、用量、模型客户端 `ModelClient` 与流式事件 | 每个 Provider 实现 `ModelClient`；`LlmRouter` 绑定路由，由内置执行循环（`src/llm/providers/agent_loop.rs`，不是契约）经宿主授权推进轮次。 |
| `tool`, `prompt`, `workspace` | 工具定义/执行处理器、提示词贡献/渲染、沙箱资源约束 | `ToolRegistry` 管理作用域与派发校验；`PromptRuntime` 负责排序与按能力过滤；`Sandbox` 校验工作区目标。 |
| `execution`, `harness`, `work` | 模型预算预留与结算、Harness 能力与原生回执、版本化 Work 命令/授权/结果 | 宿主签发执行租约、选择 Harness、提交效果并结算用量。 |
| `session`, `run`, `topic`, `context`, `working_context`, `memory` | 会话事件、运行输入与结果、话题状态、源码分页、单次运行 pin 与敏感文本识别 | `SessionRuntime` 与 `RunEngine` 投影持久事实；上下文与记忆模块读取时核对访问权与最新源码版本。 |
| `graph`, `extensions`, `mcp` | 图规划与节点执行请求、效果不确定性、Skill 发现与 MCP 工具调用 | `GraphEngine` 持久化恢复决策；工作流、扩展与 MCP 管理器各自持有执行资源。 |
| `daemon`, `log` | 守护进程协议类型与日志查询 | 由存储与追踪组件发布，HTTP 与桌面端共享同一视图。 |

## 能力作用域（`FeatureProfile` / `FeatureSnapshot` / `FeatureScopeId`）

- **唯一权限来源**：`FeatureProfile` 是 Agent 能力的唯一定义源。它的 `features` 每项是 `{ feature, config }`（`ProfileFeature`），每个特性至多一条；没有实例 id 这一层。重复的特性、非法或未编译的特性在打开存储前即被拒绝。
- **不可变快照**：每个配置好的 profile 生成不可变的 `FeatureSnapshot`，包含 `profile_id`、`profile_revision`、以 `FeatureId` 为键的授权（每项只记配置摘要 `configDigest`）及整体摘要 `feature_digest`（域名 `miumiu.feature-profile.v2`，裁剪出的子快照为 `miumiu.feature-snapshot.v2`）。工具按自己声明的 `FeatureId` 在快照里查找授权。
- **进程内作用域**：`FeatureScopeId` 仅存在于当前进程内存（`FeatureScopeId::GLOBAL` 用于 daemon 级工具，每个 Agent/worker 分配独立作用域），永不持久化；持久化记录只保存 `(profile_id, profile_revision, feature_digest)`。
- **能力衰减**：派生子 Agent 或后台工作执行时，只能按特性名对父级 `FeatureSnapshot` 做子集裁剪（`attenuate`），无法新增特性或修改已有特性的配置。

## `ToolRegistry`、`PromptRuntime` 与 `AgentFactory`

- **`ToolRegistry`（`src/tools/registry.rs`）**：
  - 按 `(FeatureScopeId, name)` 索引工具。同作用域重名直接失败关闭（fail-closed）；局部作用域覆盖全局注册；每条注册带代次编号，释放 `ToolRegistration` 守卫时仅卸载自身代次。
  - 每次轮次或图节点派发前，依据 `FeatureSnapshot` 冻结不可变 `ToolSetSnapshot`；实际派发时再次核对 `FeatureScopeId` 与 `feature_digest`，保证模型可见集合与可执行集合完全一致。
  - 能力可见性与副作用分类分离：`ToolEffectContract`（`pure` / `read_only` / `idempotent_write` / `non_idempotent_write`）驱动重试与恢复语义；它的 `approval: ApprovalClass` 在注册处声明询问主人时问的是什么：`workspaceEdit`（`write`、`edit`，Work 授权里的 `ProjectWrite`）、`child`（聊天的 `delegate`，Work 授权里的 `Graph`、`Delegate`）、`internal`（只写 MiuMiu 自己的记录：Work 的证据、产物、报告与提问，按命令授权的 Work 工具如 `context`，前台的 `work_intake`），其余与没声明的都是最保守的 `command`；Work 授权的类别与 `WorkToolRole` 在 `ExecutionTool::classes` 的同一个 match 里定下。读工具不看这个字段；内置驱动的闸门（`harness/permission.rs`）按它决定放行还是询问，它也进图工具契约的摘要；`distillable` 标记该工具的成功结果能否交给记忆提炼器（默认关闭，目前只有 `web_search` 与 `web_fetch` 打开）。
- **`PromptRuntime`（`src/agent/prompt.rs`）**：按 ID、优先级、目标位置（静态 `System` 或动态 `Ephemeral`）与可选 `FeatureId` 条件管理提示词片段，在渲染轮次时按 `FeatureSnapshot` 过滤，核心人设不提前声明未启用的可选工具。
- **`AgentFactory`（`src/agent/factory.rs`）**：为每个 Agent 分配独立的进程内 `FeatureScopeId`、不可变 `FeatureSnapshot`、按快照过滤的提示词快照及同作用域的 `ToolRegistry` 视图。
