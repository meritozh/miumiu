# Architectures

MiuMiu 是单仓库 Cargo 工作区构建的本地个人智能体系统，采用**控制面与数据面分离**、**编译期静态组合（无 WASM / 无运行时动态加载）**与**内嵌 MMDB 双存储**架构。

## 架构文档目录

| 文档 | 内容 |
| --- | --- |
| [扩展指南](extending.md) | 配置、编译期接口、面板隔离与 hook 前提 |
| [组合根与契约边界](composition-and-contracts.md) | `CoreComposition` 启停生命周期、`miumiu-core` / `miumiu-contracts` 契约、`FeatureSnapshot`、`ToolRegistry`、`PromptRuntime`、`AgentFactory` |
| [Daemon 协议与客户端架构](daemon-and-clients.md) | 控制面 HTTP/SSE 路由、鉴权与能力令牌、引导与热重载、macOS NSH 桌面端与 `miumiu-native` 桥接 |
| [运行时与存储架构](runtime-and-storage.md) | 磁盘目录与 MMDB 双存储、上下文与话题运行时、`SessionRuntime`、`RunEngine`、`GraphEngine`、`Work` 引擎与记忆的提炼和过期 |
| [执行引擎与模型层](execution-and-llm.md) | `AttemptCoordinator` 与 Harness 驱动、Git Broker、`LlmRouter` 与原生 Provider 协议适配、内置执行循环与沙箱隔离 |

## 分层总览

```text
+-------------------------------------------------------------------+
| Clients: macOS Desktop (NSH TSX + miumiu-native) | CLI (clap)     |
+-------------------------------------------------------------------+
                 |  versioned HTTP commands + SSE events
                 |  (nonce health proof + 0600 local capability)
                 v
+-------------------------------------------------------------------+
| Local Daemon (`src/daemon/`, one process per data root)           |
|   - Setup server -> live production Axum server (same socket)     |
|   - Sole production owner of `Runtime` facade                     |
+-------------------------------------------------------------------+
                 |
                 v
+-------------------------------------------------------------------+
| Composition Root (`src/composition/`)                             |
|   - Compile-time Bundle selection & config/profile preflight      |
|   - Topological service assembly & `CompositionCleanup` teardown  |
+-------------------------------------------------------------------+
                 |
                 v
+-------------------------------------------------------------------+
| Domain Runtimes (`src/runtime/`, `src/agent/`, `src/work/`,       |
|   `src/harness/`, `src/memory/`, `src/llm/`,                      |
|   `src/tools/`, `src/mcp/`, `src/skills/`)                        |
+-------------------------------------------------------------------+
                 |
                 v
+-------------------------------------------------------------------+
| Embedded MMDB (`crates/mmdb`) & External Adapters                 |
|   - `state-v2/runtime-context-v1` (`StateStore`, execution state) |
|   - `state-v2/content-v2` (`Database`, context & memories)        |
|   - Native LLM HTTP/SSE, ACP v2 harnesses, MCP transports         |
+-------------------------------------------------------------------+
```

## 工作区包布局

| 包 / 目录 | 职责 |
| --- | --- |
| `crates/mmdb/` | 内嵌存储引擎，提供 `StateStore`（命名空间 JSON KV + 乐观 CAS + 批量提交）、`Database`（上下文账本、会话状态与清扫、记忆记录与知识记忆的词项索引）及 `store_format`（格式校验与独占租约）。 |
| `crates/miumiu-core/` | 核心领域身份与值类型：`RunContext`、`RunKind`、`RunPhase`、`TopicId`、`WorkId`、`AssignmentId`、`WorkBinding`、`EffectClass`、`FeatureProfile` / `FeatureSnapshot` / `FeatureScopeId`、内置模板与工具基础类型。 |
| `crates/miumiu-contracts/` | 能力模块与宿主之间共享的 Rust trait 接口与持久化数据契约。 |
| `crates/plugin-config/` | 配置解析、校验、路径解析（`RuntimePaths`）、LLM 路由加载与 Codex 凭据读取。 |
| `crates/miumiu-native/` | NSH 原生模块 `"miumiu/native"`，实现 `DaemonHost` trait、默认 `LocalDaemonHost`（自动发现或拉起本地 `miumiu` daemon）、HTTP/SSE 桥接、附件读取与 macOS 桌面辅助能力。 |
| `desktop/` | NSH (`0.11.0`) TSX 桌面端界面（`desktop/App.tsx`、`desktop/theme.json`、`desktop/src/`）。 |
| `locales/` | 桌面端界面文案（`en.yml`、`zh.yml`，rust-i18n 格式），NSH 要求它与 `nsh.json` 同级；`crates/miumiu-native/tests/desktop_locales.rs` 检查两种语言的键与 `%{name}` 参数一致。 |
| `src/`（root `miumiu`） | 二进制入口（`miumiu`、`miumiu-desktop`）、组合根、daemon HTTP/SSE 服务、CLI/Desktop 传输层以及全部领域运行时实现。 |

## 编译期静态组合（Bundles）

MiuMiu 通过 Cargo Feature 在编译期选择唯一默认 `Bundle`（多 Bundle 同时启用时 `bundle-standard` 优先，确保 `--all-features` 可用）：

| Bundle | 编译期启用的 Provider | 编译期启用的 Feature |
| --- | --- | --- |
| `StandardBundle` (`bundle-standard`, 默认) | `codex`, `anthropic`, `openai` | `workspace-read`, `workspace-write`, `shell`, `web`, `memory`, `skills`, `mcp`, `delegate`, `work-graph`, `work` |
| `MinimalBundle` (`bundle-minimal`) | `anthropic`, `openai` | `workspace-read`, `workspace-write` |
| `ResearchBundle` (`bundle-research`) | `anthropic`, `openai` | `workspace-read`, `web`, `memory`, `skills`, `work` |

其中 `feature-mcp`、`feature-delegate` 依赖 `feature-memory`，`feature-work-graph`（Work 的图编排与非 Work 图的启动恢复）依赖 `feature-work`；`desktop` feature 仅在 macOS 目标平台启用 `miumiu-native` 与 `nsh-*` / `nsh-platform-macos`。
