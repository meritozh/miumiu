# MiuMiu 使用指南

CLI 和 macOS 桌面端连接同一个本地 daemon。会话保存按序排列的条目，一轮交互可以包含多次模型请求、工具调用和审批。参见 `crates/miumiu-client/src/commands.rs` 与 `crates/miumiu-core/src/entry.rs`。

| 要做的事 | 从这里开始 |
| --- | --- |
| 新建对话、选择项目、从历史分叉 | [会话与项目](chat-and-sessions.md) |
| 查来源、确认提议、遗忘或清除 | [上下文与记忆](context-and-memory.md) |
| 选择模型或外部智能体 | [模型与 ACP](harnesses-and-models.md) |
| 使用工具、委派和领域知识 | [工具与扩展](workflows-and-extensions.md) |
| 启动服务、处理收件箱、订阅进度 | [客户端与 daemon](clients-and-daemon.md) |

开发者可从[架构索引](../architectures/README.md)追到各模块的实现。
