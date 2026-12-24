# 动态工作流与扩展

MiuMiu 支持通过**工作流图（Workflow Graph）**、**内置工具**、**Skills**、**MCP 服务器**和**子 Agent 委派**编排和扩展任务能力。所有扩展均受冻结的 `FeatureSnapshot` 权限边界约束。

## 工作流图

- **图的来源**：持续工作（`Work`）的回合以持久图运行；`delegate` 工具派生的子 Agent 改为子调用，不再建图。Work 规格选图编排（`orchestration` 含 `graph`）时，需要编译期的 `feature-work-graph` 与 profile 授予的 `orchestration/work-graph`（旧名 `orchestration/workflow`、`feature-workflow`）。持续工作的 goal 模式由 planner 按目标生成计划；执行失败或出现新证据时，planner 可对尚未完成的节点重新规划，已完成节点保留原执行身份与结果。每次计划提交前校验来源有效性、工具权限与图结构合法性。
- **agent 节点**：Work 委派的一步是图里的一个 `agent` 节点，节点只带任务与调用选择（harness、运行模式、交互模式、工作区），说明由执行它的一方给出。agent 节点是一次子调用，与 `delegate` 的子 Agent 一样在自己的子会话里跑，节点记下它发起的子调用：Work 图里的以驱动这个图的回合尝试为父级，模式不宽于回合，用 Work 授予的工具与预算；不归 Work 的图里的没有人值守，模式不宽于 `auto-accept-edits`。子调用失败时节点失败，但它失败之前已经做过改动（例如写过文件）时节点效果不明；子调用存疑时节点同样效果不明。规划器不能产出 agent 节点。节点的任务不超过 32 KiB；节点声明会写（`nonIdempotentWrite`），要求计划模式（`interactionMode: plan`）的节点也可以声明只读（`readOnly`），只读的节点超时后可以按重试策略重跑；只读的节点没有效果回执，但子调用失败前完成过效果时同样判效果不明，Work 图里的这一步照样等主人回答，回答之后这一步关闭、图失败；harness 只查名字的写法，有没有这个 harness 在执行时才查：没有时节点以 `unknown_harness` 失败，要求的模式比界限宽（不归 Work 的图是 `auto-accept-edits`）时以 `mode_refused` 失败，两者都什么也没跑，图照常按失败边走或失败。Work 委派的任务太长时 `delegate` 以没有效果失败、模型收到原因，回合照常继续。节点的选择交给子调用的路由；Work 图里委派的一步不能指定工作区，它在 Work 的检出里跑。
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
- **子 Agent 委派（`orchestration/delegate`）**：通过 `delegate` 工具派生子 Agent，输入任务（`task`），可选指定 harness（`harness`）、运行模式（`runtimeMode`）与只读（`plan`）。子 Agent 是一次子调用：在为这次工具调用新建的子会话里跑（子会话不进会话列表、不计入 `maxSessions`，它的审批推到父会话，主人在父会话里给的本会话同意对它同样有效），跑在父级的工作区里，模式不宽于父级（要求更宽的被拒绝，没有要求的按父级的模式），能力是父级 `FeatureSnapshot` 去掉 `orchestration/delegate` 的子集，所以不能再委派；结果带回 `status`（`completed`、`failed`、`cancelled`、`interrupted`）、子 Agent 的回答或原因与子会话、子 run 的 id。子 Agent 只能用父级轮次剩下的额度（调用次数、token 与时间），调用次数少一次，留给父级交回结果；返回后它用掉的计回父级，父级的 token 或时间因此可能在下一步用完。子 Agent 做的事存疑时，发起它的轮次也待核对：两者都在发起它的会话里核对（对账卡片），先核对子 Agent，核对之前它占着它写过的工作区。daemon 在子 Agent 运行时重启，发起它的轮次不必等你核对：子 Agent 已经结束（或在 daemon 停下时一并被打断）的，启动时把它的结果当作这次调用的结果写进那一轮，那一轮以「已中断」结束；子 Agent 还没开始的，这次调用记为没有效果；子 Agent 自己存疑的，发起它的轮次照旧等你，你核对完子 Agent 之后，下次启动时它按你核对的结局跟着结束。聊天轮次里内置 harness 的尝试提供它（profile 授予 `orchestration/delegate` 时）；它只作为 harness 尝试里的工具调用运行，直接调用工具与图的工具步骤不能用它。子 Agent 随父级停下：父级的这一轮被取消（或不再等它）时，子 Agent 的这一轮中止、以 `cancelled` 结束，外部 harness 上的子 Agent 收到取消。父级在等子 Agent，所以会写的子 Agent 可以在会写的父级的工作区里跑，不被父级的工作区租约挡住。子会话随发起它的会话结束：清除或过期那个会话时，子会话先清除或过期；子 Agent 的轮次还开着（例如存疑、等你核对）时，发起它的会话不能清除，也不过期。
