# 动态工作流与扩展

MiuMiu 支持通过**工作流图（Workflow Graph）**、**Rhai 脚本**、**内置工具**、**Skills**、**MCP 服务器**和**子 Agent 委派**编排和扩展任务能力。所有扩展均受冻结的 `FeatureSnapshot` 权限边界约束。

## 动态工作流图与模板

- **目标规划与动态重规划**：通过 `miumiu workflow plan-run --goal '<goal>'` 或 `POST /graph/runs/dynamic` 提交目标。初始计划引用当前目标与召回上下文；执行失败、出现新证据或用户更新约束时，planner 可对尚未完成的节点重新规划，已完成节点保留原执行身份与结果。每次计划提交前校验约束版本、来源有效性、工具权限与图结构合法性。
- **不可变模板版本**：已验证的工作流可保存为不可变模板版本（关联来源 `Run`、原模板与验证结果）。从同一模板启动的多个 `Run` 各自维护并修订独立计划。
- **运行控制与恢复边界**：
  - 支持查看与控制：`miumiu workflow graph inspect <run_id>`、`miumiu workflow graph constraints <run_id> --expected-revision <n> --constraints '<JSON array>'`，以及 daemon 的 `cancel`、`suspend`、`resume`、`approval`、`effect` 路由。
  - 恢复前核对能力摘要与工具快照代次。按工具的 `ToolEffectContract` 分类处理恢复：`pure` / `read_only` 可重试，`idempotent_write` 依赖稳定幂等键，`non_idempotent_write` 仅自动尝试一次；无法确认结果的写入标记为 `effectUnknown`，等待显式核对。

## Rhai 脚本工作流

- 工作流运行时从配置目录（`workflows.paths` 及 `~/.miumiu/workflows/`）发现 `.rhai` 文件，支持按 `workflows.tickIntervalSecs` 定时调度或经 `POST /rhai/{name}/run` 手动触发。
- 脚本继承调用方的 `FeatureSnapshot` 与工具权限，并作为一个非幂等节点持久化记录；脚本存在未解决的运行时，重复手工或定时触发会被拦截。
- **可用宿主函数**：
  - `agent(prompt)`：在当前作用域下发起一轮 Agent 调用（受最大递归深度限制）。
  - `tool_call(name, args)`：调用当前作用域内允许的工具（Rhai 内置的 `call` 保留给函数指针）。
  - `memory_search(query, limit)`：启用 `knowledge/memory` 时按当前运行作用域执行与聊天相同的记忆召回（`limit` 为 `1..=12`）；写入带来源的记忆通过 `tool_call("context", ...)` 完成。
  - `sleep(seconds)`：受上限、取消信号与运行截止时间约束的休眠。
  - `trigger(id, data)` / `emit(data)` / `log(msg)`：工作流事件与日志记录。

## 内置工具、Skills、MCP 与子 Agent

- **内置工具（按 Feature 门控）**：
  - `workspace/read`：`read`、`glob`、`grep`
  - `workspace/write`：`write`、`edit`
  - `process/shell`：`shell`
  - `network/web`：`web_search`、`web_fetch`（含重定向与内网地址拦截）
  - `knowledge/memory`：`context`
  - `orchestration/delegate`：`delegate`
  - `orchestration/work`：`work_query`、`work_intake`
  - Harness 只读审阅证据：`review_evidence`
- **Skills（`extension/skills`）**：从 `skills.roots` 与 `~/.miumiu/skills/` 发现并校验技能包，通过 `miumiu skills ...` 检查。
- **MCP（`extension/mcp`）**：支持 `stdio` 子进程与 Streamable HTTP 客户端连接（禁用 HTTP 重定向），将远端 MCP 工具桥接到受控工具注册表，通过 `miumiu mcp ...` 管理。
- **子 Agent 委派（`orchestration/delegate`）**：通过 `delegate` 工具派生子 Agent。当前内置聊天轮次不提供 `delegate`（`src/llm/providers/agent_loop.rs` 在没有执行租约时移除它），只有图计划、Rhai 与直接工具调用能用到；聊天中的委派将经统一的 agent 调用入口重新开放。子 Agent 仅能获得父级 `FeatureSnapshot` 的能力衰减子集，不能新增能力实例或篡改其配置。
