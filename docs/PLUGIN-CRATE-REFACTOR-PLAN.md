# MiuMiu：基于 Nucleus 的独立 Plugin Crate 拆分方案

> **状态：待审定，未实施。**
>
>  本轮只新增 / 修订设计材料，不修改 Rust 源码、Cargo.toml、Cargo.lock，不提交或推送。
> 当前源码基线：MiuMiu 
>
> `8d1f80a`
>
> ；Nucleus 
>
> `72681425841911234a8457e17b94622373a64e3e`
>
> ；MMDB 使用现有 sibling path。参考为仓库已有 
>
> `research/deepseek-harness-plugin-architecture.md`
>
> ，固定 DeepSeek Harness 
>
> `b150a551b8d465e31e418e1b2eaf5e79bbb7d28e`
>
> 。本轮未重新构建或运行上游 Harness。
> **阅读标记**
>
> ：现状＝本地源码 / 文档证据；提案＝待批准的目标设计；待验证＝实施前必须用编译或测试证实，不当成已实现能力。

## 1. 建议审定的结论

**不是将&#x20;**`src/*`**&#x20;搬到&#x20;**`crates/*`**&#x20;后继续由一个 Runtime 指挥，而是让每个能力成为真正的 Nucleus 插件：拥有自己的实现、声明依赖、注册入口和资源释放逻辑。**



1. 废除 `CoreComposition` 和大 `Runtime` 的业务服务集合。daemon 保留进程入口、HTTP/SSE、setup 和顶层 `App` 生命周期，不拥有 session turn、memory worker、workflow recovery 等业务状态。

2. 所有能力插件统一放在 `crates/plugin-*`；provider 也使用 `plugin-provider-*`，每个 crate 导出真正的 `Plugin` 实现。不存在根包替它们统一实现 `apply` 的中转层。

3. 公共契约只放 trait、DTO、稳定 key 和撤销句柄接口；注册表、状态机、调度、数据库打开和业务逻辑留在插件内部。

4. 保留少量领域注册表：LLM、工具、prompt、session 等，不创建一个包办所有业务的 `PluginRegistry`。

5. 不增加独立的启动就绪插件。业务初始化、恢复与校验归各自插件；Nucleus 负责声明依赖和生命周期。`miumiu-bundle` 仅根据所选组合检查 required fibers/services/贡献者是否完成并决定是否开放业务入口，不执行 action binding、workflow 或 memory 的业务恢复。

6. `log`、`metrics`、`trace` 同属 observability，但建议拆为三个独立信号插件，共享 API / 关联上下文和 bundle 预设；TaskBroker 归 `plugin-tasks`，不归观测层。session/context 仍独立；context 的原始历史始终启用，memory 的召回 / 沉淀仍是可选能力。

7. 不改 MMDB、不升级 Nucleus、不改变持久化格式和 HTTP 协议；能力衰减、快照校验、`effectUnknown`、checkpoint read-back 和重启恢复均是迁移约束，不是重构时可删除的细节。

本提案不把 crate 数量当目标。下文枚举的清单是一个可核算的组织建议；判断是否拆对，看职责与生命周期，而不是文件数和行数。

## 2. 当前实现与目标之间的距离



| 已核验现状                                                                                                     | 证据                                                                                  | 对拆分的影响                                              |
| --------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- | --------------------------------------------------- |
| Workspace 只有 `crates/miumiu-core` 作为显式成员，领域实现仍在根 package                                                  | `Cargo.toml:1-11`、`src/lib.rs`                                                      | 编译边界尚未跟插件边界对应                                       |
| 插件实现集中在一个文件，typed service keys 指向领域具体类型                                                                   | `src/composition/plugins.rs`、`src/composition/services.rs`                          | 新 crate 不能继续反向依赖根 `miumiu`                          |
| `Runtime::start` 提取 `CoreComposition` 服务并保存，还负责 action binding 恢复、workflow reconciliation 和 memory wakeup | `src/runtime/chat_runtime.rs:1431-1564`                                             | 仅移动 `Runtime` 到新 crate 不算完成                         |
| Provider 模块确实有 `#[cfg(feature = ...)]`                                                                    | `src/llm/providers/mod.rs:13-29`                                                    | `provider-* = []` 不是无效 feature；需要区分代码裁剪与共同 SDK 依赖裁剪 |
| Provider 的 `run_agent` 调用共享泛型 agent driver                                                                | `src/llm/providers/openai.rs:35-42`；`src/llm/providers/mod.rs:40-56`                | driver 直接迁到 agent 插件会造成 provider 反向依赖，必须先改调用契约      |
| 图执行通常从 executor 获取当前工具契约，持久记录用摘要                                                                          | `src/runtime/graph/engine.rs:172-180,273-282`；`runtime_executor.rs:107-124,655-657` | `_generation` 未使用不能单独证明生产存在 ABA 漏洞；不能把持久摘要换成进程计数    |
| Store 保存 ContextCoordinator 的 Weak 回指                                                                     | `src/runtime/store.rs:183-219`；`src/runtime/context/mod.rs:93-105`                  | 需要分离历史投影读取契约，防止编译环变成生命周期环                           |
| Session 可选读取 memory，未声明为硬 inject                                                                          | `src/composition/plugins.rs:1351-1384`                                              | 需要明确启用 memory 的组合内依赖和卸载顺序，不能只在启动时碰运气读取              |
| Metrics 有生产写入点                                                                                            | `src/runtime/chat_runtime.rs:503,659,884,1210`                                      | 不以 “死代码” 为理由删除或合并计数语义                               |

### 已识别的模块耦合环



* `agent ↔ llm`：agent 使用 provider driver/router，LLM 又使用 agent 事件、参数和工具类型。

* `agent ↔ tools`：agent 使用工具注册表，delegate 工具和 rig bridge 又引用 agent 类型。

* `runtime ↔ composition`：runtime 调用 `composition::tool_contracts`，composition 构造 SessionRuntime。

* `memory → llm → runtime → memory`：LLM 的共享 agent driver 引用 runtime context/run，runtime 又引用 memory。

* `RuntimeStore ↔ ContextCoordinator`：Weak 指针避免强引用循环，但并不消除 Rust package 的编译依赖环。

**治理原则**：共享数据类型下沉；具体执行上收至所属插件；跨插件调用依赖契约。不通过公共 crate 收容所有实现来 “解环”。

## 3. 如何参考 DeepSeek Harness，而不是照搬目录

本项目已有参考研究明确区分 package、plugin entry、配置实例和 fiber。它支持的核心迁移原则如下。



| 参考中的原则                                   | MiuMiu 的映射                                                  | 不照搬的内容                                       |
| ---------------------------------------- | ----------------------------------------------------------- | -------------------------------------------- |
| Service definition /provider/consumer 分离 | trait + typed key /plugin 实现 / 使用契约的消费者                     | 不按每个 struct 机械拆 crate                        |
| 声明式 inject                               | 每个插件真实声明所使用的硬依赖；可选能力由组合配置明确处理                               | 不把 `try_service_key` 误认为自动跟踪生命周期             |
| 注册有撤销句柄                                  | 工具、provider、prompt、hook 注册 token 由当前 activation 的 effect 持有 | 不允许旧 token 删除新 generation 的注册                |
| 领域 registry                              | 保留 LLM /tools/prompts 等领域契约                                 | 不创建万能业务 registry                             |
| bundle 负责组合                              | `miumiu-bundle` 只选择插件、配置、声明闭包和启动                            | 不把业务实现塞回 bundle                              |
| Host 与 agent scope 不同                    | Nucleus scope 管服务可见性；FeatureSnapshot 管模型能力与执行权限             | 不将 FeatureScopeId 的数字等同于 Nucleus fiber/scope |
| session 与 persistence 可独立演化              | session 业务在 plugin-sessions；持久化由 store/context 服务承担         | 不将现有原始历史降级为异步日志订阅，保留先持久化再返回的语义               |
| 插件式扩展 agent loop                         | 模型、工具、prompt、memory hook 通过契约贡献                             | 不复制 JS Proxy、动态 npm loader 或任意进程内代码热加载       |

参考位置：`docs/research/deepseek-harness-plugin-architecture.md:46-87,109-156,157-214,242-266,321-370`。该文档部分 “当时 MiuMiu 现状” 已经过时，不能当作当前源码事实。当前提案保留已有权限模型；**不在本次顺带引入 per-agent Nucleus 挂载、热加载或新的权限语义**，这些不是完成 crate 隔离的前提。

## 4. 契约、编译依赖与 Nucleus 接口

### 4.1 三类公共边界

`miumiu-core`：仅稳定身份、feature/effect 纯数据。不把 bundle-specific profile 工厂、配置 I/O 或任何运行时状态移入 core。

`miumiu-contracts`：通用业务 trait、DTO、typed service key、注册 token 接口。按 `llm/tools/agent/prompts/session/runs/graph/workflow/memory/config/observability/extensions/lifecycle/wire` 组织；业务状态和实现不在这里。允许依赖 `nucleus-core` 定义 `ServiceKey`，但不因此在契约中实现 Plugin 或传播 Context 到普通业务方法。

`miumiu-storage-contracts`：将现有 MMDB 类型暴露限制在一个明确的存储集成边界，依赖 `miumiu-contracts + nucleus-core + mmdb`。承载 ContextService、StateStoreLease、ContextDatabaseLease、HistoryProjectionReader 及现有 MMDB typed input/output 的引用。它不打开数据库、不调度任务、不做召回 /compaction。需要 MMDB 原生接口的可信插件才依赖此 crate；daemon-client/TUI 不依赖它。

这样选择是为了避免两个问题：用 `Any/downcast` 假装已经解耦；或为了保持 “零 MMDB 依赖” 而重写一套完整数据库契约。**插件之间解耦，不等于必须把既定 MMDB 存储引擎抽象到不可见。**

### 4.2 与现有 Nucleus API 对齐

以下 API 已直接读取固定 revision 源码：



* `ServiceKey<T: ?Sized + 'static>`：`nucleus-core/src/service.rs:10-25`。

* `Context::provide_key<T>(key, Arc<T>).await` 与 `service_key<T>(key) -> Result<Arc<T>>`：`context.rs:174-218`，允许 `dyn Trait`。

* `Plugin::{name, inject, apply}`：`plugin.rs:11-25`。没有额外的 `Plugin::dispose` 方法；释放通过 `ctx.effect_fn` / `try_effect_fn`。

* `App::mount_batch`：`app.rs:158-210`，本批根 fiber 失败或仍 Pending 时回滚。它不能代替业务就绪检查，也不能证明所有后台任务已完成。

* `Context::emit`：`context.rs:322-337`，fire-and-forget，不能作为持久化提交屏障。

* `App::shutdown`：`app.rs:259-277`，逆 root 挂载顺序卸载并收集错误；服务依赖级联由框架管理。依赖未声明或只动态读取，不会凭空获得正确关停顺序。

接口示意（展示类型边界，不宣称已编译的新实现）：



```
// miumiu-contracts::session

use nucleus\_core::ServiceKey;

pub trait SessionService: Send + Sync {

&#x20;   fn session\_count(\&self) -> usize;

&#x20;   // 其他方法使用契约 DTO / object-safe async 接口

}

pub const SESSIONS: ServiceKey\<dyn SessionService> =

&#x20;   ServiceKey::new("miumiu/sessions");

// plugin-sessions 的 apply 内：先完成初始化和 effect 注册，再发布服务。

// let service: Arc\<dyn SessionService> = Arc::new(SessionRuntime::new(...));

// ctx.provide\_key(SESSIONS, service).await?;
```

存储共享示意：



```
// miumiu-storage-contracts：显式、受控暴露既定存储引擎。

pub trait ContextDatabaseLease: Send + Sync {

&#x20;   fn database(\&self) -> std::sync::Arc\<mmdb::native\_memory::MemoryDatabase>;

}

// plugin-context 内用本地 ContextLease struct 实现该 trait。

// 不对 foreign MemoryDatabase 实现 foreign trait（会违反 orphan rule）。
```

“唯一 owner” 在这里准确指**唯一打开 / 创建者和生命周期协调者**，不是只有一个 Arc。所有借用数据库的插件显式 inject 对应 lease，必须在 owner 释放前停止任务、释放句柄。原生数据库句柄不暴露给模型工具、不作为绕过 ContextCoordinator 的原始历史写入入口。

### 4.3 编译规则



* 普通 plugin package 不依赖另一个 plugin package 的实现；通过通用 / 存储契约调用服务。共享 SDK 桥接等无业务 library 是允许的。

* bundle 是注册全部插件 factory 的装配层；daemon 依赖 bundle 和契约，**不得直接 import 各插件实现**。

* client/CLI/TUI/desktop 使用 wire DTO 和 daemon-client；保留现有 HTTP 字段、序列化形式与协议版本。

* “DTO 1:1 迁移” 不自动证明兼容，必须用现有响应样本和序列化测试验证。

* Cargo feature 使用 optional path dependency + `dep:plugin-*` 接线；区分选中的 package、编译进来的共同 SDK、运行时 profile 三个层次。

## 5. 完整插件目录清单

下表是本提案的插件清单；目录均为 `crates/<package>/`。每个插件包含 `lib.rs`（契约出口 / Plugin factory）、`plugin.rs`（Nucleus 接线）和领域实现模块；小插件不强制生成无意义空文件。



| package                        | 责任与主要资源                                                                             | inject /provide（目标）                                                                                          |
| ------------------------------ | ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| plugin-config                  | 配置解析、校验输入、路径；不负责 bundle 编译能力列表                                                      | 构造参数 ConfigSource；提供 CONFIG/PATHS                                                                            |
| plugin-store                   | 运行状态持久化、事务、StateStore 唯一打开者                                                         | PATHS；提供 STORE/STATE\_LEASE                                                                                  |
| plugin-context                 | 原始历史、来源、checkpoint、回放意图、ContextDatabase 唯一打开者                                       | PATHS/STORE/STATE\_LEASE；提供 CONTEXT/CONTEXT\_DB                                                              |
| plugin-llm-registry            | catalog、provider adapter 注册表和 generation 撤销                                         | CONFIG/PATHS；提供 LLM\_REGISTRY/LLM\_ADAPTERS                                                                  |
| plugin-llm-router              | 路由、重试、fallback、熔断                                                                   | LLM\_REGISTRY/LLM\_ADAPTERS；提供 LLM\_ROUTER                                                                   |
| plugin-sandbox                 | 文件路径 containment、资源限制                                                               | CONFIG；提供 SANDBOX                                                                                            |
| plugin-tools                   | 工具注册表、作用域、注册撤销、快照和执行校验                                                              | 无硬业务依赖；提供 TOOLS                                                                                              |
| plugin-metrics                 | Counter/Gauge/Histogram、聚合、reader/exporter；保留现有计数与 /metrics 兼容面                     | CONFIG/METRICS；绑定既有 API handle 后端，提供 METRICS\_PIPELINE                                                       |
| plugin-trace                   | span processor、采样、异步传播适配、trace exporter 与 flush                                     | CONFIG/TELEMETRY\_ROUTER/TRACER；绑定后端，提供 TRACE\_PIPELINE                                                      |
| plugin-tasks                   | TaskBroker、任务状态与订阅；属于任务控制面，不属于 observability                                        | 无硬业务依赖；提供 TASKS                                                                                              |
| plugin-runs                    | durable run 生命周期；未完成 run 恢复                                                         | STORE/CONTEXT；提供 RUNS                                                                                        |
| plugin-prompts                 | prompt 贡献注册表、persona/time/workspace/standing orders                                 | CONFIG/SANDBOX；提供 PROMPTS                                                                                    |
| plugin-agents                  | AgentFactory、Agent、subagent registry、turn driver 策略                                 | CONFIG/LLM\_ROUTER/TOOLS/PROMPTS；提供 AGENTS/SUBAGENTS                                                         |
| plugin-sessions                | session 注册、恢复、闲置清理、turn tasks、取消与 drain                                             | CONFIG/STORE/CONTEXT/RUNS/PROMPTS/METRICS/AGENTS；启用时再加 MEMORY；提供 SESSIONS                     |
| plugin-extensions              | 外部 portable extension 包发现、解析与诊断                                                     | CONFIG/PATHS；提供 EXTENSIONS                                                                                   |
| plugin-log                     | 结构化日志、level/filter、sink/exporter、缓冲与 flush；保留现有查询入口                                 | CONFIG/TELEMETRY\_ROUTER/LOGGER；绑定后端，提供 LOG\_PIPELINE                                                        |
| plugin-provider-codex          | Codex adapter、SDK session factory、自己的 Plugin 入口                                     | LLM\_ADAPTERS；注册 adapter 和自己的贡献就绪标记                                                                          |
| plugin-provider-anthropic      | Anthropic adapter、自己的 Plugin 入口                                                     | LLM\_ADAPTERS；同上                                                                                             |
| plugin-provider-openai         | OpenAI adapter、自己的 Plugin 入口                                                        | LLM\_ADAPTERS；同上                                                                                             |
| plugin-provider-openrouter     | OpenRouter adapter、自己的 Plugin 入口                                                    | LLM\_ADAPTERS；同上                                                                                             |
| plugin-provider-deepseek       | DeepSeek adapter、自己的 Plugin 入口                                                      | LLM\_ADAPTERS；同上                                                                                             |
| plugin-provider-zai            | ZAI adapter、自己的 Plugin 入口                                                           | LLM\_ADAPTERS；同上                                                                                             |
| plugin-provider-custom         | 自定义兼容端点 adapter；协议、endpoint、凭证引用、model 与实例 ID 显式配置，替代专用 ZAI Anthropic-compatible 插件 | LLM\_ADAPTERS；注册 adapter 和自己的贡献就绪标记                                                                          |
| plugin-memory                  | recall/capture、inference、outbox/worker、memory tools 与 guidance                      | CONFIG/PATHS/STORE/STATE\_LEASE/CONTEXT/CONTEXT\_DB/RUNS/TOOLS/LLM\_ROUTER/PROMPTS；提供 MEMORY                 |
| plugin-graph                   | GraphEngine/GraphStore/planner/executor、CAS/effect safety                           | CONFIG/STORE/LLM\_ROUTER/TOOLS/MEMORY/CONTEXT；提供 GRAPH\_RUNTIME                                              |
| plugin-feature-workspace-read  | 文件读取 / 搜索 handler 与注册 token                                                         | TOOLS/SANDBOX；注册工具                                                                                           |
| plugin-feature-workspace-write | 文件修改 handler 与注册 token                                                              | TOOLS/SANDBOX；注册工具                                                                                           |
| plugin-feature-shell           | shell handler 与安全约束                                                                 | TOOLS/SANDBOX；注册工具                                                                                           |
| plugin-feature-web             | search/fetch、网络边界、web guidance                                                      | TOOLS/PROMPTS；注册工具与 prompt                                                                                   |
| plugin-feature-skills          | skills 加载、持久投影、工具注册                                                                 | CONFIG/PATHS/STORE/TOOLS/EXTENSIONS；提供 SKILLS                                                                |
| plugin-feature-mcp             | 连接、子进程、reconcile、reconnect worker、注册 token                                          | CONFIG/STORE/TOOLS/EXTENSIONS；提供 MCP；不再为刷新快照依赖 graph                                                         |
| plugin-feature-delegate        | delegate 工具、子 agent 调用，不留在通用 tools crate                                            | CONFIG/TOOLS/SUBAGENTS/GRAPH\_RUNTIME；注册工具                                                                   |
| plugin-feature-workflow        | 声明 / Rhai workflow、历史投影、恢复驱动、事件源                                                    | CONFIG/PATHS/STORE/TOOLS/LLM\_ROUTER/MEMORY/CONTEXT/GRAPH\_RUNTIME；提供 WORKFLOWS；恢复驱动由本插件在依赖就绪后启动 |

每个工具 /provider/prompt 贡献插件在**完成注册且 effect 已持有撤销权之后**发布对应 `ContributionReady`。动态名字可用 Nucleus 的 named `provide/service`；typed 固定服务使用 `ServiceKey`。就绪标记是可撤销注册，不是新持久化表。

### 非 plugin packages



| package                  | 责任                                                                    |
| ------------------------ | --------------------------------------------------------------------- |
| miumiu（根 package）        | `miumiu` / `miumiu-desktop` 两个现有 bin target、进程 bootstrap；不是两个 package |
| miumiu-core              | 稳定 identity/feature/effect 纯数据                                        |
| miumiu-contracts         | 通用 trait/DTO/typed key 与 wire 数据                                      |
| miumiu-storage-contracts | 显式 MMDB 集成边界与 typed lease；无 DB 打开和业务实现                                |
| rig-bridge               | SDK 类型转换和模型 / 工具桥接；无 run/checkpoint/ 会话调度                             |
| miumiu-bundle            | Standard/Minimal/Research 组合、factory 注册、配置预检、所选 ready 名单              |
| miumiu-daemon            | HTTP/SSE/setup、连接管理、顶层 App                                            |
| miumiu-daemon-client     | 版本化控制协议客户端                                                            |
| miumiu-cli               | CLI 参数与客户端分发；bootstrap 命令由根入口分派                                       |
| miumiu-tui               | 终端 UI，不直接调用领域实现                                                       |
| miumiu-desktop           | 原生 UI library；不在本次顺带重构为 UI 插件体系                                       |

清单计数：**33 个 plugin packages（16 host / 协调 / 观测、7 providers、10 feature）+ 11 个非 plugin packages＝44 个 workspace packages**。这是目标目录预算，不含外部 MMDB/Nucleus，不将两个 bin target 重复计数。信号实现可按组合裁剪，缺省 API 可为显式 no-op；“清单内” 不等于全场景启用。

本轮修订：不再将 Metrics/TaskBroker 合并进 `plugin-observability`；拆为 `plugin-metrics`、`plugin-tasks`，并补 `plugin-trace`，已有 `plugin-log` 保留。observability 只作为共享契约命名空间和 bundle 组合名称，不新增一个包办三类信号的运行时插件。SubAgentRegistry 暂放 agents 的建议不变。

## 6. 最重要的接口改造：Provider 不再拥有 agent loop

**现状难点**：`LlmAdapter::run_agent` 接收 AgentRunParams，而各 provider 构造具体 `CompletionModel` 后调用 `run_agent_with_model<M>`。仅将 agent\_loop.rs 移到 plugin-agents，会迫使所有 provider 依赖 plugin-agents。

**提案**：将 provider 的职责停在模型 session factory 和单次 completion/stream 上。它不接收 ToolRegistry、ContextCoordinator、RunEngine 或 checkpoint 句柄。



* contracts 定义 object-safe `ModelSession` /streaming request-response 边界；tool-call、usage、stop reason、图片和 provider extension 必须保真，不能降级为纯文本字符串。

* 每个 provider 用 rig SDK 构建具体模型，并通过 rig-bridge 将其转为通用 ModelSession；注册自己的 adapter 和 capability metadata。

* plugin-agents 从 LLM\_ROUTER 取得模型 session；rig-bridge 的本地 newtype 将通用 session 接回 rig CompletionModel；业务 driver 与持久化 hooks 归 plugin-agents，工具快照和 ContextService 从契约注入。

* rig-bridge 不调用 session/run 恢复，不决定 feature 权限，不持有任何跨 turn 业务状态。不能把整个 agent loop 搬进 bridge 来规避依赖。

* `rig-core 0.37` 的 `CompletionModel` 有 `Clone` 和关联 Response/StreamingResponse，不能直接假定 `Arc<dyn CompletionModel>` 可用。该模型 session bridge 是实施第一阶段的**编译与行为验证关卡**，不是已验证 SDK 功能。

迁移期间可以保留旧内部 facade 作为临时适配，但最终 provider 不能依赖根包或 agent 实现。若 generic bridge 无法保真通过测试，应停止该阶段并修订方案，不能复制七份业务 loop。

### 6.1 将专用 ZAI Anthropic-compatible 插件替换为 Custom

**现状**：`src/llm/providers/zai_anthropic.rs:13-20` 构造 `rig_core::providers::zai::AnthropicClient`，并允许 routed provider 的 base\_url 覆盖；chat/run\_agent 都经此客户端。因此它表示 “用 Anthropic 兼容协议接入 z.ai”，不是 Anthropic 官方服务，也不是任意自定义 provider。模型由配置的 route.model 决定。

**用户已明确的变更**：目标目录用 `crates/plugin-provider-custom` 替代该专用插件；`plugin-provider-zai` 保留。当前源码 / 枚举 / 配置尚未改，旧名称只用于历史说明与迁移，不再出现在目标插件清单。

**Custom 的建议契约（待随方案审定，不宣称通吃任意协议）**：



* 显式 `protocol`，建议首批覆盖已有的 OpenAI Chat Completions-compatible 与 Anthropic Messages-compatible；其他协议必须明确报不支持，不能从 URL 猜测，也不能把 Responses API 混当 Chat Completions。

* `base_url`、凭证引用 / 鉴权方式、models 与能力声明显式配置；tool calling、streaming、vision、上下文与输出限制要按目标端点验证，不靠 “兼容” 标签保证。

* 将插件类型 `custom`、provider 实例 ID、protocol 三者分开。同一个插件可配置多个实例；注册表 /router/catalog 必须按实例路由，不能用单个 `ProviderId::Custom` 键让不同端点互相覆盖。

* 保留超时 / 重试边界、TLS 校验和敏感 header 保护。默认 HTTPS；本地 HTTP 自托管端点需显式配置。重定向不跨主机携带凭证；不得由模型工具动态注入任意 endpoint/secret。

* 旧 `zai-anthropic` / `zai_anthropic` 配置在加载层识别，生成相同有效 endpoint、模型、鉴权与协议的 custom 实例；保留旧 route 引用的兼容解析和弃用诊断，不静默重写用户文件或更换模型。无法确认等价映射时明确报错。

这不是单纯重命名文件。实施前需锁定协议支持矩阵、实例身份规则和旧配置映射；若用户想要 “自定义协议代码” 而不仅是兼容端点，属于额外扩展设计。

## 7. 就绪与恢复：归属业务插件，不设置中央 Ready Plugin

### 7.1 启动阶段

1. 根入口安装最小 telemetry router、创建 Nucleus App；bundle 注册 factory，在打开业务 stores 前完成静态组合预检：未知插件/provider、重复实例、缺少硬依赖和依赖环直接失败。
2. 各插件在自己的 `apply` 中完成初始化、恢复和资源注册，完成后才 `provide` 自己的业务服务；有多阶段启动的插件在自身 crate 内用子插件表达，不能把业务步骤交给 bundle。
3. `plugin-context` 在自己的 apply 内恢复 pending history/checkpoint intent，并在 TOOLS 与本 bundle 所选工具贡献者就绪后恢复 action bindings。为了表达这个顺序，context crate 可注册一个内部 action-binding recovery 子插件；该子插件仍属于 context crate，不是全局 ready 插件。
4. `plugin-runs` 保留先 `recover_incomplete()`、再调用 context `recover_interrupted()` 的既有顺序；完成后才提供 RUNS。
5. `plugin-sessions` 在它声明的 CONFIG/STORE/CONTEXT/RUNS/PROMPTS/METRICS/AGENTS（启用时加 MEMORY）全部 active 后恢复 session 并提供 SESSIONS。它不等待一个全局就绪服务。
6. `plugin-feature-workflow` 自己拥有 workflow reconciliation 与 recovered graph driver。需要等待全部工具贡献时，在本 crate 内注册恢复子插件，并声明所选贡献者就绪标记或由 bundle 将该子插件排在工具贡献者之后。
7. 所有 required root fibers active 后，`miumiu-bundle::boot()` 根据本次组合的预期服务/贡献者清单做只读验收并返回 `BootedApp`；daemon 随后开放普通业务入口。bundle 不调用 action binding、workflow、memory 或 session 的恢复原语。

`inject` 只表示服务存在，不能表达“某个注册表已收齐所有贡献”。因此需要等待贡献完成的**具体业务插件**可以使用 effect-owned `ContributionReady` 标记或内部子插件，但标记的消费者必须是确实需要它的插件，不能再汇总成中央协调服务。MCP 初次连接失败按现有容错策略记录“已尝试/不可用”，不能把它伪装成连接成功。

`restore_action_bindings` 在现有 `Runtime::start:1516-1523` 是无条件步骤，迁移后必须归 `plugin-context` 的生命周期；不能只移入 workflow，否则关闭 workflow 会丢失恢复行为。

### 7.2 Workflow 和 Graph

- WorkflowFeaturePlugin 的主 apply 加载并提供 WORKFLOWS；其恢复 driver 子插件仍定义、挂载和释放在 workflow crate 内。
- 恢复子插件声明 WORKFLOWS、GRAPH_RUNTIME 和本组合所需的工具贡献就绪条件，再执行 reconciliation 与 recovered-run 集合处理；JoinHandle、停止接单、cancel/drain/await 全归 workflow crate。
- Graph 原生控制操作的持续执行、审批/unknown effect 处理归 graph 插件；有 workflow 投影时通过已注册的契约 hook 处理。不由 HTTP handler 或 bundle 重演跨域业务顺序。
- 只保留现有 bundle 支持的 graph/memory 依赖组合，不在重构中暗自扩大可运行组合或改变自动恢复策略。

### 7.3 可选 Memory

- 未启用 memory：sessions 不声明 MEMORY 依赖，仍记录 context 原始历史。
- 启用 memory：bundle 生成 SessionPlugin 配置，使 `inject()` 明确包含 MEMORY；在 apply 用 required lookup，不能将类型不匹配/初始化失败吞成“无 memory”。
- sessions 与 memory 的生命周期顺序因此可被 Nucleus 看见。关闭、替换 memory 的行为仍需集成测试证明，不声称仅凭 Arc 就自动安全。
- 本次不新增 live profile 热切换。若后续支持，应重新生成依赖配置并重挂相关 fiber，而不是长期缓存可选服务句柄。

### 7.4 关停

先停止接受新业务请求；sessions/workflow driver 停止新任务、传播取消、等待持久化收尾；再释放 MCP/工具注册和 memory worker；最后释放 context/store 与日志资源。框架只管理声明出的关系，每个插件自己的异步资源必须在同一个有界 disposer 中按序 await。

`App::unload_timeout` 默认是单 fiber 的 5 秒（Nucleus app.rs:122-126）；不能承诺 10 秒 memory drain 却沿用小于它的框架超时。实施时沿用并核验现有 shutdown policy，保证外层超时覆盖内层清理预算；超时错误必须返回，未决副作用保持 unknown，不自动重放。

## 8. 工具快照：保持权威源，不靠广播保证正确性

**提案采用 “同步权威读取 + 可选变更通知”**。Nucleus 负责订阅者生命周期；watch channel 可以是 plugin-tools 内部机制，不是业务上必须让用户选择的架构分岔。



* TOOLS 内部对注册修改串行化；一次 `snapshot(scope, feature_snapshot)` 返回同一版本的条目、进程内 generation 和不可变执行视图。描述工具与执行工具来自同一快照。

* generation 只用于本进程缓存更新，包含 registry incarnation/epoch 区分重挂；不能跨进程用一个 u64 代表相同内容。

* 通知只提示 “需要刷新”；丢通知不能造成执行使用错误契约。若用 watch，先取得 receiver 再读 `borrow_and_update()` 的当前值，后续 `changed()` 继续消费；不要先 snapshot 再 subscribe 留出丢变更窗口。

* 一个 model request 固定 snapshot。graph 维持现有 durable `tool_snapshot_digest` /feature digest；resume 和节点执行仍按现有摘要 / 权限 / 撤销规则验证。不把兼容判断弱化成 “同名工具还在就能执行”。

* GraphEngine 已有 `executor.current_tool_contracts()` 权威路径，应优先复用，而不是增加一个必须追上广播的第二真相。

* 持有旧 Arc 不赋予被撤销权限。工具撤销、action redaction/availability、feature scope 检查仍在原来的安全边界执行。

* `_generation` 未使用列为需要分析的接口不一致，不在没有失败用例时宣称确定漏洞。

实施验收必须包括并发注册 / 撤销、旧 token 不删除新注册、订阅落后、同名契约替换、registry 重挂、不同 feature scope、重启摘要不一致和 action 撤销。

## 9. Observability / Session / Context 的职责边界

### 9.1 决策建议：统一语义与接入，拆分三个信号插件

**建议&#x20;**`plugin-log`**&#x20;+&#x20;**`plugin-metrics`**&#x20;+&#x20;**`plugin-trace`**，而不是一个运行时&#x20;**`plugin-observability`**&#x20;同时持有三套管线。** 业务使用 `contracts::observability::{Logger, Meter, Tracer}` 这组统一命名空间下的独立 typed API；bundle 提供 observability 预设一键组合。这里不是 HTTP 三个 endpoint，也不是将每个 exporter 都机械拆为新 crate。

依据：OpenTelemetry 将不同 signals 设计为共享 context propagation、但可独立工作，并区分业务埋点使用的 API 与应用 owner 管理的 SDK。它并不规定 Rust 插件必须拆成三个包；三插件是针对本项目多场景、独立生命周期的设计判断。来源：[https://opentelemetry.io/docs/specs/otel/overview/](https://opentelemetry.io/docs/specs/otel/overview/)



| 判断维度  | 单插件提供三种 API                           | 三插件共享契约（推荐）                            |
| ----- | ------------------------------------- | -------------------------------------- |
| 适用场景  | 三种信号总是同开同关、同发布、同后端的简单部署               | 本地诊断、常驻健康监测、服务化链路排障各取所需                |
| 生命周期  | 一个 apply/dispose 容易将 flush、失败、初始化绑在一起 | 每种信号独立配置和拥有 processor/reader/exporter  |
| 配置与性能 | 内部也能分模块，但靠约定保持隔离                      | 日志 level、指标聚合、trace sampling 各自决策      |
| 裁剪与测试 | feature 能裁剪，但要避免所有 SDK 被统一入口拉入        | 各插件 optional dependency、独立测试，再做组合测试    |
| 代价    | 接线较少，初期简单                             | 多一些 wiring，须统一 resource/context，避免三套身份 |

**共享不是第四个业务大插件**：contracts 持有数据模型、稳定 no-op/API handle 契约、资源字段约定、TelemetryContext 与传播接口。具体 SDK / 队列 / 网络连接留在信号插件；通用 SDK 已有的 API 不再重复造一套。可在应用装配层暴露轻量 `TelemetryHandles`，但它只是独立 API 句柄集合，不能拥有 worker 或业务状态。

### 9.2 三类信号对应的问题与 API



* **Logs / Logger**：回答 “发生了什么”；结构化事件、级别、字段、错误细节。独立过滤、批量 / 文件输出、滚动与保留策略。不是 durable conversation history 的替代。

* **Metrics / Meter**：回答 “整体是否健康”；counter、gauge、histogram。典型观测为请求 / 工具失败率、执行耗时分布、活跃 turn、队列深度。聚合窗口与 reader 独立配置，不能从采样后的 traces 简单还原准确计数。

* **Traces / Tracer**：回答 “这次操作慢 / 错在哪”；turn → model request → tool → 子任务等 span 关系与耗时。采样、span 限制、processor/exporter 独立配置；这是可观测链路，不是模型私有思维链，也不是完整 prompt 自动归档。

共同资源字段包括 service.name、service.version、运行实例与插件名；logs/spans 可关联 trace\_id/span\_id 与 session\_id/run\_id。**不要将 session\_id/run\_id/trace\_id、原始 URL 或任意模型返回内容作为无界 metrics label**。指标采用 provider/operation/status 等受控维度，必要时用 exemplar 关联 trace，而非高基数标签。

**TelemetryContext 与 plugin-context 不同**：前者是观测传播上下文，后者是持久化 agent 历史 / 知识上下文；都不等于 Nucleus Context。spawn/fan-out、恢复任务与跨进程边界要显式传播 / 链接；超长 session 不默认维持永不结束的 trace，优先按 turn/run 建 trace，恢复批次通过 link 关联。

### 9.3 场景预设（建议，不是强制部署依赖）



* 本地 CLI / 开发：结构化 logs + 本地 metrics；trace 可选，诊断时才提高采样。无远端服务也可运行。

* 常驻个人 daemon：logs + metrics，trace 按诊断需求启用或抽样。保留当前 /metrics JSON 兼容面，不擅自变成 Prometheus 文本格式。

* 服务化 / 跨进程排障：三信号全开，统一 resource/context；可选 OTLP/Collector 后端。具体 exporter、远端地址和采样比例不是本次已确定配置，不新增未经授权的遥测外发。

### 9.4 生命周期与故障隔离



* 全局 Rust tracing subscriber 只 bootstrap 一次；使用共享 `TELEMETRY_ROUTER` 控制面，log 与 trace 分别挂 layer，不由两插件各装一次全局 subscriber。bootstrap helper 可以保留于 plugin-log 的无 sink 初始化面，helper 调用不等于挂载 log pipeline；禁用 log 仍不影响 trace 接入。

* 信号插件自行提供实现，effect 持有 generation-owned 撤销 token。业务通过 API 稳定句柄使用当前实现，未启用信号明确使用 no-op；重新挂载由 owner 重新绑定，不让旧句柄悬空或累计重复记录。

* 对 “观测可选” 的业务，不能硬 inject exporter / 信号 pipeline 后让 exporter 卸载级联取消正在运行的任务。组合在 bootstrap 提供长期存活的 API/no-op handle；信号插件只替换后端，边界退化为 no-op 而非业务失败。当前会话计数兼容 API 由 METRICS handle 保持。

* 三套有界队列、独立批量 / 重试 / 丢弃与 flush；远端观测故障不得无限阻塞模型或工具执行。显式必需的观测配置错误启动时报错；已运行后的 exporter 故障进入可见降级，不能递归记录自身错误造成风暴。

* 业务先停止新任务并完成最后 span/event/ 计数，再 flush 三信号、关闭 exporter，最后释放 router；框架与内层清理超时需一致。配置中声明信号 disabled 和 exporter failed 不能混淆。

* 脱敏前置：默认不记录 API key、Authorization、完整 prompt、工具输入输出正文。只允许经过审定的结构化字段；出站传播 baggage/trace header 按目标信任策略，不能向任意第三方注入用户敏感上下文。

**TaskBroker 从 observability 移出到&#x20;**`plugin-tasks`：它是任务状态 / 订阅与控制接口；观测插件只消费任务事件、计数或 span，不拥有任务真相。原有任务 API 保持。

### Session



* 自己拥有 SessionRuntime、SessionAgent、turn JoinSet、idle cleanup、cancel/drain。

* 通过契约调用 run/context/memory，不传整个 Runtime 给 AgentFactory。

* SSE 断连不自动取消业务 turn；显式 cancel 与现有失败 / 预算语义保留。

* 不因为拆分变成异步 “最终再补写” 历史；完整工具调用 / 结果仍先持久化，模型窗口仍走既定有界视图。

### Context



* 自己拥有原始历史、来源 pin、checkpoint、write-intent replay、action binding registrations。

* Memory 与原始 context 共享已打开数据库，不再独立 open。

* Store 的 Weak 回指改为 `Weak<dyn HistoryProjectionReader>`，具体实现由 context 的本地 newtype 提供，绑定 token 由 context effect 管理；store 初始化不反向 inject context，避免运行时依赖环。

* checkpoint 只有提交并读回后才能替换窗口；恢复中未确认工具 dispatch 保持 `effectUnknown`；绝不因 “缺结果” 自动再次执行。

* 离线 reset/bootstrap 工具保留既有安全入口，不能把 “唯一打开者” 的静态扫描写成连测试 / 离线操作都一律禁止。

## 10. 迁移顺序与每阶段退出条件



| 阶段          | 工作                                                                              | 退出条件                                                            |
| ----------- | ------------------------------------------------------------------------------- | --------------------------------------------------------------- |
| 0 基线        | 记录当前 workspace 状态、现有测试失败、序列化样本、bundle 组合                                        | 已有失败与重构引入失败可区分；不污染用户数据根                                         |
| 1 契约与解环     | core/contracts/storage-contracts；HistoryProjectionReader；模型 session bridge 编译原型 | crate DAG 可编译；模型流 /usage/tool-call/ 多模态保真；不改变 durable 格式        |
| 2 基础插件      | config/store/context/tools/sandbox/prompts/log/metrics/trace/tasks/runs         | 每个插件独立最小 App 挂载 / 卸载通过；三信号独立启停且不影响业务；失败回滚无遗留 lease/worker/token |
| 3 模型与 agent | LLM registry/router、各 provider、agents/sessions，迁移 generic driver                | provider 不依赖 agent 实现；取消、预算、checkpoint 和工具快照回归通过                |
| 4 可选能力      | memory/graph/skills/MCP/delegate/workflow/extensions                            | Standard/Minimal/Research 保持既有能力；feature 缺失给显式错误                |
| 5 启动归属与装配 | 各插件内部恢复子插件、贡献者 ready 条件、瘦 bundle/daemon | 关闭 workflow 仍由 context 恢复 action binding；工具未就绪不跑 workflow 恢复；bundle 只读检查，不执行业务恢复；无 Pending 死锁 |
| 6 客户端与收尾    | wire/client/CLI/TUI/desktop；去掉根实现聚合与临时 facade                                   | wire 兼容；客户端无实现依赖；全量构建 / 测试；旧入口行为保持                              |

允许阶段间临时 re-export 帮助保持可编译，但最终必须删除反向依赖根包的捷径。不删用户数据，不发布，不启动真实外部副作用任务作为无隔离测试。

## 11. 验收清单

### 架构



* [ ] 每个 plugin crate 独立导出 Nucleus Plugin factory，有显式 inject、资源 acquire 和 effect cleanup。

* [ ] 普通 plugin package 不依赖其他 plugin 实现，不依赖根 miumiu/bundle/daemon。

* [ ] contracts 中没有数据库 open、registry 实现、turn loop、调度器或大 Runtime。

* [ ] storage-contracts 的 MMDB 耦合显式且不流入 daemon-client/TUI。

* [ ] 大 Runtime/CoreComposition 不再作为服务集合；daemon 没有 memory wakeup、workflow reconciliation、turn task 等业务状态。

* [ ] provider 不回调整个 agent runner；rig-bridge 没有 run/checkpoint 业务。

* [ ] feature/profile/bundle 依赖闭包由同一组合描述生成，未知 provider/instance 在打开业务 stores 前失败。

### 生命周期与组合



* [ ] 缺依赖、重复 provider、apply 部分失败、重复 dispose、依赖卸载、重挂与旧 token 删除新 generation 的用例通过。

- [ ] 所有 required root fibers/services 与所选贡献者未完成时，`miumiu-bundle::boot()` 不返回成功；不存在中央就绪协调服务。

* [ ] 不启用 workflow 时 action binding 恢复仍执行；不启用 memory 时历史仍记录。

* [ ] 启用 memory 的 session 依赖中确有 MEMORY，关停顺序可验证。

* [ ] MCP 断开、memory drain、workflow driver/turn 取消后都 await；框架超时覆盖内部清理预算。

* [ ] 统一 telemetry bootstrap 一次安装；logs/metrics/traces 可独立启停，禁用 trace 不丢 metrics、禁用 logs 不破坏 trace context。

* [ ] Exporter 失败 / 队列满 /flush 超时有界降级，不取消正常业务、不引起递归日志；不新增未经授权的遥测外发。

* [ ] Resource 与 trace/span 关联一致；async spawn/fan-out/ 恢复 link 测试通过；metrics 标签基数受控；敏感字段脱敏。

* [ ] plugin-tasks 独立拥有 TaskBroker，observability 不拥有任务状态。

* [ ] custom 多实例不覆盖、协议不支持明确报错；旧 zai-anthropic 配置映射与 route / 模型 / 鉴权保持等价。

### 安全与持久化



* [ ] child feature 只能衰减；scope/digest 校验覆盖工具描述与 dispatch。

* [ ] tool\_snapshot\_digest/feature digest/CAS/effectUnknown 保持既有格式与规则。

* [ ] registry generation 不作为新的跨重启持久化身份。

* [ ] 完整工具输入输出先持久化；checkpoint read-back 前不换窗口。

* [ ] 未决副作用不自动重复执行；action 撤销和 redaction 不被旧 Arc 绕过。

* [ ] SSE 断连不取消正在执行的 turn；显式 cancel 可用。

### 构建与行为



* [ ] `cargo fmt --all -- --check`。

* [ ] `cargo test --workspace`。

* [ ] `cargo clippy --workspace --all-targets --all-features -- -D warnings`。

* [ ] Standard/Minimal/Research 各自独立 `cargo check`；每个 provider feature 的最小组合检查。

* [ ] 新插件最小 App 测试、组合就绪 / 关停测试、mock provider/MCP 测试。

* [ ] desktop feature 编译；CLI/TUI 使用真实 daemon 协议完成启动、历史翻页、流式回放和取消的隔离 smoke test。

* [ ] 当前 HTTP/wire fixtures 与重构输出逐字段对照；mmdb / 持久数据根未变。

## 12. 本轮验证范围与仍需实施验证的内容

本轮核对了交付材料、关键源码依赖、固定 Nucleus 的 typed key/inject/effect/mount/shutdown API，以及 provider cfg、driver 调用链、graph 摘要校验和 unconditional action binding 恢复位置。

交付前检查结果：



* verifier-hub 对 Markdown 与 HTML 的格式检查通过（该工具将两者作为文本检查，不代表目标代码已经编译）。

- 独立脚本按本轮修订后的插件清单现算：16 host/协调/观测 + 7 provider + 10 feature = 33；另 11 个非 plugin packages，总计 44；无重复项，HTML 覆盖全部插件名。

* 浏览器实际打开本地 HTML，查看依赖图左右两侧、启动流程和插件清单；窄屏采用图内横向滚动，整页无横向溢出。两张 SVG 共 41 个文字节点的包围盒均在各自 viewBox 内。

* 本轮未修改业务源码 / Cargo/lock；保留仓库原有未跟踪 `.trae/`，未清理或覆盖。

**未完成也未声称完成**：目标 packages 尚未生成，模型 session bridge 未编译，插件 DAG 未跑真实 Nucleus 启动测试，未运行 MiuMiu/MMDB 全量 cargo 测试，也未测试远端模型 / MCP 服务。因此本文是可审定架构与验收方案，不是 “重构已经通过” 的证明。

需要你审定的是边界选择：独立 plugin crate、契约/存储集成边界、业务恢复归属各插件，以及不顺带重做 agent scope/UI/存储协议的范围。事件通知具体实现、trait 命名和行数不是需要你承担的技术选择。

架构图：同目录 `PLUGIN-CRATE-ARCHITECTURE.html`，用浏览器直接打开；文档：本文件，可在编辑器预览 Markdown。