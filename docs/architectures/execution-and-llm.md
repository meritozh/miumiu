# 执行与模型

同一会话树接收内置和 ACP 驱动的观察。驱动通过端口报告结果，不能直接写会话。见 `src/kernel/ports.rs`、`src/kernel/tree.rs`。

## 内置轮次

`src/kernel/builtin.rs` 在有披露资格的轮次先请求记忆增量，再请求生成。`crates/miumiu-core/src/render.rs` 根据冻结头与已提交窗口生成请求，`src/kernel/compaction.rs` 管理窗口预算。OpenAI Responses 以账户、会话和会话头区分缓存，Anthropic 在请求中设置缓存断点。编码与跨轮回归见 `src/llm/providers/openai_responses.rs`、`src/llm/providers/anthropic.rs`、`src/composition/application/tests/wire.rs`。

派发工具时仍检查当前模式。审批、派发记录和停止由 `src/kernel/tree/control.rs` 处理，权限规则见 `crates/miumiu-core/src/permission.rs`。`delegate` 走 `src/kernel/tree/children.rs`，子级移除再次委派的授权，不能提高运行模式。记忆工具另走 `src/kernel/tree/memory.rs`。

## ACP 轮次

`ExternalAgent` 端口见 `src/kernel/ports.rs`，适配器见 `src/agents/acp/mod.rs`。`src/kernel/external.rs` 构造首次披露和子任务简报，按原生绑定判断续接，发送前经过宿主许可。`src/agents/acp/session.rs` 执行打开、恢复和模式选择。恢复依赖原生会话身份，不能假定每次请求都是全新对话。

外部结果未明时，恢复判断由 `src/kernel/recovery.rs` 和 `crates/miumiu-core/src/restart.rs` 作出。客户端通过[收件箱](../features/clients-and-daemon.md)提供核对证据。
