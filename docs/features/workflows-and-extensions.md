# 动态工作流与扩展

MiuMiu 支持通过**工作流图（Workflow Graph）**、**内置工具**、**Skills**、**MCP 服务器**和**子 Agent 委派**编排和扩展任务能力。所有扩展均受冻结的 `FeatureSnapshot` 权限边界约束。

## 工作流图

- **图的来源**：`delegate` 工具派生的子 Agent 与持续工作（`Work`）的回合都以持久图运行。Work 规格选图编排（`orchestration` 含 `graph`）时，需要编译期的 `feature-work-graph` 与 profile 授予的 `orchestration/work-graph`（旧名 `orchestration/workflow`、`feature-workflow`）。持续工作的 goal 模式由 planner 按目标生成计划；执行失败或出现新证据时，planner 可对尚未完成的节点重新规划，已完成节点保留原执行身份与结果。每次计划提交前校验来源有效性、工具权限与图结构合法性。
- **agent 节点**：delegate 的子 Agent 与 Work 委派的一步都是图里的一个 `agent` 节点，节点只带任务与调用选择（harness、运行模式、交互模式、工作区），说明由执行它的一方给出。规划器不能产出 agent 节点；在它们改走统一的 agent 调用入口之前，选择只能留空，写了会在建图时被拒。
- 动态工作流（用户自定义、可组合的工作流）之后会在 harness 的统一 agent 调用入口之上重新设计，见 `docs/plans/2026-12-roadmap.md`。
- **运行控制与恢复边界**：
  - 支持查看与控制：`miumiu workflow graph inspect <run_id>`，以及 daemon 的 `cancel`、`suspend`、`resume`、`approval`、`effect` 路由。
  - 恢复前核对能力摘要与工具快照代次。按工具的 `ToolEffectContract` 分类处理恢复：`pure` / `read_only` 可重试，`idempotent_write` 依赖稳定幂等键，`non_idempotent_write` 仅自动尝试一次；无法确认结果的写入标记为 `effectUnknown`，等待显式核对。

## 内置工具、Skills、MCP 与子 Agent

- **内置工具（按 Feature 门控）**：
  - `workspace/read`：`read`、`glob`、`grep`
  - `workspace/write`：`write`、`edit`
  - `process/shell`：`shell`（在 `sandbox-exec` 下运行，见[客户端与 daemon](clients-and-daemon.md)；`sandbox-exec` 不能用时不提供）
  - `network/web`：`web_search`、`web_fetch`（含重定向与内网地址拦截）
  - `knowledge/memory`：`context`
  - `orchestration/delegate`：`delegate`
  - `orchestration/work`：`work_query`、`work_intake`
  - Harness 只读审阅证据：`review_evidence`
- **Skills（`extension/skills`）**：从 `skills.roots` 与 `~/.miumiu/skills/` 发现并校验技能包，通过 `miumiu skills ...` 检查。脚本在 `sandbox-exec` 下以空环境运行：可以读、不能写自己的包目录，读写不了 MiuMiu 的数据与凭据目录（`~/.ssh` 只读）；`sandbox-exec` 不能用时拒绝执行。
- **MCP（`extension/mcp`）**：在 `config.json` 的 `mcp.servers` 中声明服务器（写法见 [客户端与 daemon](clients-and-daemon.md) 的配置示例），支持 `stdio` 子进程与 Streamable HTTP 客户端连接（禁用 HTTP 重定向），将远端 MCP 工具桥接到受控工具注册表，通过 `miumiu mcp ...` 管理。
- **子 Agent 委派（`orchestration/delegate`）**：通过 `delegate` 工具派生子 Agent。当前内置聊天轮次不提供 `delegate`（`src/llm/providers/agent_loop.rs` 在没有执行租约时移除它），只有图计划与直接工具调用能用到；聊天中的委派将经统一的 agent 调用入口重新开放。子 Agent 仅能获得父级 `FeatureSnapshot` 的能力衰减子集，不能新增特性或篡改其配置。
