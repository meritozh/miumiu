# 工具与扩展

组合根注册内置工具、技能和 MCP 工具。每轮使用冻结的 `FeatureSnapshot` 过滤工具。Harness 的工具白名单与运行模式可进一步限制可见范围。

- **内置工具（按 Feature 门控）**：
  - `workspace/read`：`read`、`glob`、`grep`
  - `workspace/write`：`write`、`edit`
  - `process/shell`：`shell`（在 `sandbox-exec` 下运行，见[客户端与 daemon](clients-and-daemon.md)；`sandbox-exec` 不能用时不提供）
  - `network/web`：`web_search`、`web_fetch`（含重定向与内网地址拦截）
  - `knowledge/memory`：`context`
  - `orchestration/delegate`：`delegate`
  - Harness 只读审阅证据：`review_evidence`
- **Skills（`extension/skills`）**：从 `skills.roots` 与 `~/.miumiu/skills/` 发现并校验技能包，通过 `miumiu skills ...` 检查。脚本在 `sandbox-exec` 下以空环境运行：可以读、不能写自己的包目录，读写不了 MiuMiu 的数据与凭据目录（`~/.ssh` 只读）；`sandbox-exec` 不能用时拒绝执行。
- **MCP（`extension/mcp`）**：在 `config.json` 的 `mcp.servers` 中声明服务器（写法见 [客户端与 daemon](clients-and-daemon.md) 的配置示例），支持 `stdio` 子进程与 Streamable HTTP 客户端连接（禁用 HTTP 重定向），将远端 MCP 工具桥接到受控工具注册表，通过 `miumiu mcp ...` 管理。
- **子 Agent 委派（`orchestration/delegate`）**：通过 `delegate` 工具派生子 Agent，输入任务（`task`），可选指定 harness（`harness`）、运行模式（`runtimeMode`）与只读（`plan`）。子 Agent 是一次子调用：在为这次工具调用新建的子会话里跑（子会话不进会话列表、不计入 `maxSessions`，它的审批推到父会话，主人在父会话里给的本会话同意对它同样有效），跑在父级的工作区里，模式不宽于父级（要求更宽的被拒绝，没有要求的按父级的模式），能力是父级 `FeatureSnapshot` 去掉 `orchestration/delegate` 的子集，所以不能再委派；结果带回 `status`（`completed`、`failed`、`cancelled`、`interrupted`）、子 Agent 的回答或原因与子会话、子 run 的 id。子 Agent 只能用父级轮次剩下的额度（调用次数、token 与时间），调用次数少一次，留给父级交回结果；返回后它用掉的计回父级，父级的 token 或时间因此可能在下一步用完。子 Agent 做的事存疑时，发起它的轮次也待核对：两者都在发起它的会话里核对（对账卡片），先核对子 Agent，核对之前它占着它写过的工作区。daemon 在子 Agent 运行时重启，发起它的轮次不必等你核对：子 Agent 已经结束（或在 daemon 停下时一并被打断）的，启动时把它的结果当作这次调用的结果写进那一轮，那一轮以「已中断」结束；子 Agent 还没开始的，这次调用记为没有效果；子 Agent 自己存疑的，发起它的轮次照旧等你，你核对完子 Agent 之后，下次启动时它按你核对的结局跟着结束。聊天轮次里内置 harness 的尝试提供它（profile 授予 `orchestration/delegate` 时）；它只作为 harness 尝试里的工具调用运行，直接调用工具不能用它。子 Agent 随父级停下：父级的这一轮被取消（或不再等它）时，子 Agent 的这一轮中止、以 `cancelled` 结束，外部 harness 上的子 Agent 收到取消。父级在等子 Agent，所以会写的子 Agent 可以在会写的父级的工作区里跑，不被父级的工作区租约挡住。子会话随发起它的会话结束：清除或过期那个会话时，子会话先清除或过期；子 Agent 的轮次还开着（例如存疑、等你核对）时，发起它的会话不能清除，也不过期。
