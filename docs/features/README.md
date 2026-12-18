# Features

MiuMiu 是用 Rust 编写的本地个人智能体服务。所有会话、持久上下文与记忆、持续工作、工作流编排与模型路由由本地 `miumiu` daemon 统一托管，macOS 原生桌面端（NSH TSX）与 CLI 作为客户端连接同一 daemon。

## 功能目录

| 文档 | 内容 |
| --- | --- |
| [对话与多话题路由](chat-and-topics.md) | `Session`、`Project`、`Topic` 前置路由、非对称上下文窗口、话题级工作区覆盖、`Steer`/`Followup` 隔离与消息操作 |
| [持久上下文与记忆](context-and-memory.md) | MMDB 会话账本、检查点与工作上下文、只读的 `context` 工具、记忆召回与你的控制（`/v1/memories`、`miumiu memory`）、清除会话，以及 M3 第 5 步删除的旧证据记忆栈 |
| [本地持续工作](persistent-work.md) | 研究与编码 `Work` 交办、授权与隔离执行环境、审阅交付、并发槽与重启恢复 |
| [动态工作流与扩展](workflows-and-extensions.md) | 工作流图、内置工具、Skills、MCP 客户端与子 Agent 委派 |
| [执行 Harness 与模型路由](harnesses-and-models.md) | `builtin` / `codex` / `claude-code` 执行驱动、自动路由与交接、LLM Provider 与任务路由、运行预算 |
| [客户端与本地服务](clients-and-daemon.md) | 本地 daemon 生命周期与配置热重载、macOS NSH 桌面端能力、CLI 命令入口 |

## 核心概念

| 概念 | 含义 |
| --- | --- |
| **Session** | 有序的交互历史；切换模型窗口时保持同一会话身份。 |
| **Topic** | 同一 `Session` 内围绕独立目标延续的语义子轨，持有局部检查点、可选工作区覆盖及关联的 `Work` 引用。 |
| **Project** | 会话分组，可选绑定独立的 `workspace_root` 与共享 `instructions`；未归属项目的会话位于独立 Chats 列表。 |
| **Run** | 一次执行的持久身份，关联输入、工具结果、预算与终止原因；一件 `Work` 可产生多次 `Run`。 |
| **Work** | 用户显式交办的研究或编码目标，持有独立的约束、授权、执行记录与版本化交付。 |
| **Harness** | 在宿主授权范围内执行任务的驱动（`builtin`、`codex`、`claude-code`）。 |
| **Attempt** | 某个 `Run` 内由选定 Harness 执行的一段过程，持有独立 fence 与执行凭据。 |
| **Bundle** | 编译期静态装配的一组内置能力实现与默认 profile（`standard` / `minimal` / `research`）。 |
| **Feature Profile / Snapshot** | 为 Agent 选择能力实例与配置的版本化定义；每次执行冻结为不可变的 `FeatureSnapshot`。 |
| **Record Pin** | 指向 MMDB 中确切记录及版本的引用，读取时校验可见性、来源与当前用途。 |
| **Checkpoint** | 绑定历史位置与来源的持久记录，用于恢复模型窗口或执行状态。 |
