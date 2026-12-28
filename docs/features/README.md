# Features

MiuMiu 是用 Rust 编写的本地个人智能体服务。所有会话、持久上下文与记忆、子 Agent 委派与模型路由由本地 `miumiu` daemon 统一托管，macOS 原生桌面端（NSH TSX）与 CLI 作为客户端连接同一 daemon。

## 功能目录

| 文档 | 内容 |
| --- | --- |
| [对话与会话](chat-and-sessions.md) | 线性会话、项目工作区、排队与插入指令、编辑与分叉 |
| [持久上下文与记忆](context-and-memory.md) | MMDB 会话账本、检查点与工作上下文、只读的 `context` 工具、记忆的召回、提炼与过期，你的控制（`/v1/memories`、`miumiu memory`）与清除会话 |
| [工具与扩展](workflows-and-extensions.md) | 内置工具、Skills、MCP 客户端与子 Agent 委派 |
| [执行 Harness 与模型路由](harnesses-and-models.md) | `builtin` 与可配置的 ACP 执行驱动、自动路由与交接、LLM Provider 与任务路由、运行预算 |
| [客户端与本地服务](clients-and-daemon.md) | 本地 daemon 生命周期与配置热重载、macOS NSH 桌面端能力、CLI 命令入口 |

## 核心概念

| 概念 | 含义 |
| --- | --- |
| **Session** | 有序的交互历史；切换模型窗口时保持同一会话身份。 |
| **Project** | 会话分组，可选绑定独立的 `workspace_root` 与共享 `instructions`；未归属项目的会话位于独立 Chats 列表。 |
| **Run** | 一次执行的持久身份，关联输入、工具结果、预算与终止原因。 |
| **Harness** | 在宿主授权范围内执行任务的驱动（`builtin` 或 `harnesses` 中的外部 agent）。 |
| **Attempt** | 某个 `Run` 内由选定 Harness 执行的一段过程，持有独立 fence 与执行凭据。 |
| **Feature Profile / Snapshot** | 为 Agent 选择能力（每个特性至多一条）及其配置的版本化定义；每次执行冻结为不可变的 `FeatureSnapshot`。 |
| **Record Pin** | 指向 MMDB 中确切记录及版本的引用，读取时校验可见性、来源与当前用途。 |
| **Checkpoint** | 绑定历史位置与来源的持久记录，用于恢复模型窗口或执行状态。 |
