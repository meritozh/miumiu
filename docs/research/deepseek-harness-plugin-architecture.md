# DeepSeek Harness Plugin Architecture
## Executive summary
研究对象固定为官方仓库 `deepseek-ai/deepseek-harness` 的 commit
[`b150a551b8d465e31e418e1b2eaf5e79bbb7d28e`](https://github.com/deepseek-ai/deepseek-harness/tree/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e)
（2026-08-21，`0.1.1-rc.2`）。以下结论只使用该 commit 的源码、仓库内文档、
YAML 配置和 `package.json`。
1. “Everything is a plugin”不是单一动态 ABI，而是 **npm 包边界 + Cordis
   运行时 fiber + YAML entry + domain registry** 四层机制。仓库有 227 个
   `packages/*/*/package.json` 叶包，分属 50 个领域目录，但“包”“插件入口”
   和“配置实例”不是一一对应：同一包可导出多个入口，同一入口也可按不同配置
   挂载多次。
2. 真正可迁移的核心不是 TypeScript 的 `Context` proxy，而是：稳定 service key、
   声明式依赖、所有注册均返回撤销句柄、插件树生命周期、带短路语义的 typed
   waterfall，以及 service definition/provider/consumer 三分法。
3. agent loop、LLM、tool、sandbox、session、skills、subagent、workflow 均拆成
   “契约/注册表 + provider + consumer/policy”；UI/transport 另有 Host、wire、
   browser plugin 三层。memory 是例外：仓库没有一等长期记忆 service；官方只
   提供默认关闭的第三方 MCP memory 示例。
4. 一键组合由 profile 的有序 bundle 列表完成。bundle 以 manifest 中
   `dsh.bundle.patch` 指向 patch 文件；按 bundle、profile、home、`--patch`、
   启动器派生层的顺序覆盖。patch 按稳定 row `id` 操作，`config` 是整块替换，
   不是深合并。
5. 没有一个统一的“所有业务插件 registry”。`ctx.registry` 只登记 Cordis
   callback/fiber；Loader 保存配置 entry；工具、LLM adapter、skill provider、
   subagent provider 各自有领域注册表；Web 的 plugin inventory 只是 Loader
   entry 的只读投影。
6. 对 MiuMiu + Rust Nucleus，建议迁移 **typed capability registry、RAII
   registration token、host/agent scope、ordered interceptor chain、profile
   composition**；不建议照搬 JS module loader、Proxy/declaration merging、
   npm peer dependency、运行时 `!!js` 配置和进程内任意代码热加载。
## Repository facts
### 固定快照与规模
- 根 workspace 明确纳入 `vendor/*`、`packages/*/*`、`apps/*` 等路径，运行环境为
  Node 22.19+ 或 24+，包管理器为 pnpm 11.7.0
  ([`package.json:1-26`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/package.json#L1-L26),
  [`pnpm-workspace.yaml:1-21`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/pnpm-workspace.yaml#L1-L21))。
- 本次按 manifest 实测：`packages/*/*` 下有 227 个叶包、50 个一级领域目录；
  其中 `packages/client/*` 有 40 个包。这个计数包含库、契约包、测试支持和
  bundle，不应直接解释成“227 个运行时插件”。
- 官方基础组合实际插入 78 个稳定 row；Web patch 有 84 个带 `id` 的 row；
  Headless patch 有 6 个。基础组合中的 agent、LLM、session、sandbox、
  tools、skills、subagent、workflow 等均是平级 Loader entry
  ([`base/cordis.patch.yml:15-73`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/bundle/base/cordis.patch.yml#L15-L73),
  [`base/cordis.patch.yml:292-341`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/bundle/base/cordis.patch.yml#L292-L341),
  [`base/cordis.patch.yml:420-438`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/bundle/base/cordis.patch.yml#L420-L438))。
### “Plugin”实际有四种粒度
| 粒度 | 身份与边界 | 例子 |
|---|---|---|
| npm package | 发布、静态依赖、构建边界 | `packages/llm/llm-deepseek` |
| plugin entrypoint | function、class 或 `{ apply }` object | `@deepseek-ai/dsh-tool-subagent-control/list-agents` |
| Loader entry | 有稳定 `id`、`name`、`config`、`disabled`、`inject` | 两个 row 可用不同配置挂载同一 `tool-subagent` |
| fiber | 某 entrypoint 的一次运行时实例，拥有依赖快照和 effects | service 消失时 unload，恢复后 reload |

Cordis 源码定义三种入口形态，并把 `name/Config/inject/provide/intercept`
作为入口元数据
([`registry.ts:91-145`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/registry.ts#L91-L145))。
`ctx.plugin()` 为每次挂载创建新 fiber，因此 callback identity 只聚合 runtime，
不限制实例数
([`registry.ts:316-335`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/registry.ts#L316-L335))。

目录通常按“能力族”组织，再按角色拆叶包：
```text
packages/<domain>/
  <contract-or-registry>/       # Service Definition
  <provider-a>/ <provider-b>/   # Service Provider
  tool-* / command-* / ui-*     # Consumer / presentation
packages/bundle/{base,headless,web-app}/
apps/cli/config/agent-presets/
```
这不是绝对规则。`core/agent-loop` 同时是具体 factory 和 driver；
`bundle/base` 只有静态 patch、没有业务 runtime API；Web client 包通常同时产出
Node loader half 与 browser bundle。
## Plugin inventory
下表是与问题直接相关的实际包划分，不枚举 227 个叶包中的工具库和测试包。
| 能力 | 定义/注册表 | Provider / implementation | Consumer / policy / surface |
|---|---|---|---|
| agent | `core/agent`, `core/session`, `core/system-prompt` | `core/agent-loop` | presets、Host API、UI、hooks |
| model/provider | `llm/llm` | `llm/llm-deepseek`, `llm/llm-pi-ai`, replay test provider | agent-loop、compaction、title |
| tool | `core/tools` | 每个 `tool-*` 自注册 definition；可选 `code-runtime-*` | agent-loop 调度、policy waterfall、UI presenter |
| sandbox | `sandbox/sandbox`, `sandbox/sandbox-policy` | `sandbox-local`, `sandbox-windows-acl`; E2B variants | sandboxed shell/fs/terminal |
| session/log | `core/session`, `session/session-persistence` | `session-persistence-jsonl`, `-sqlite` | query、projection、telemetry、title、checkpoint |
| memory | 无一等 service package | 默认关闭的第三方 MCP servers | `mcp-client` 将其暴露为普通工具 |
| skills | `skill/skill` | `skill-filesystem`, `skill-badge`, runtime registration | `tool-skill` + UI skill |
| subagent | `subagent/subagent` | spawn/fork in-process、ACP、Codex、Claude Code、DSH SDK | `tool-subagent`, control, report, workflow |
| workflow | `workflow/workflow` | `workflow-worker-thread` | `tool-workflow`, `tool-ralph`, UI workflow-run |
| UI/transport | `host/webserver`, `api/gateway`, `host/apiproxy`, `client/modules` | `client/connection` 的 Host/browser 双面实现 | 40 个 client leaf packages |
| composition | Loader + Include | `bundle/base`, `bundle/headless`, `bundle/web-app` | profile、agent preset、CLI |

长期 memory 的边界尤其需要避免误读：官方文档明确说三个 memory 配置是
default-off interoperability examples，DSH 只启动/连接 MCP 并暴露工具，不负责
数据库、模型、迁移或服务安装
([`examples/mcp-memory/README.md:1-13`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/examples/mcp-memory/README.md#L1-L13),
[`README.md:23-33`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/examples/mcp-memory/README.md#L23-L33))。
## Services, inject, events, waterfall, effects
### Core services
`Context` 是带 proxy 的服务容器。`Service` 子类调用 `super(ctx, name)` 后，经
`ctx.reflect.provide()` 发布 `ctx.<name>`，并自动绑定当前 fiber 生命周期
([`context.ts:9-40`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/context.ts#L9-L40),
[`service.ts:5-59`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/service.ts#L5-L59))。
`isolate(name)` 为某个 service key 创建子 realm；`intercept(name, config)` 向
后代服务合并配置
([`context.ts:109-145`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/context.ts#L109-L145))。

核心 service 可分三类：
- spine/core registry：`sessions`、`agents`、`tools`、`systemPrompt`、Typert；
- swappable seam：`llm` adapters、`sandbox`、`sessionPersistence`、`subprocess`、
  `skills` providers、`subagents` providers、`workflowEngine`；
- composition/host service：Loader、WebServer、ClientModules、API gateway。
### inject 与所谓 coeffects
源码中没有名为 `coeffect` 或 `coeffects` 的公开 API、类型或文档术语。若问题中
coeffects 指“插件运行所需的外部能力”，对应机制是 `inject`：
- array/object 形式声明 service key；object 值还能携带 service intercept config
  ([`registry.ts:12-24`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/registry.ts#L12-L24))；
- `ctx.inject(deps, callback)` 只是带 `inject` 的子插件简写
  ([`registry.ts:164-185`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/registry.ts#L164-L185))；
- 缺依赖时 fiber 为 `PENDING`；service 实例变化会改变 dependency epoch，触发
  unload/reload，而不是只在启动时检查一次
  ([`fiber.ts:611-638`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/fiber.ts#L611-L638))；
- 未声明依赖而直接读 `ctx.foo` 会报错；可选依赖应显式用 `ctx.get()`
  ([`reflect.ts:135-169`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/reflect.ts#L135-L169))。

例：`AgentLoop` 硬依赖 `agents/sessions/llm/tools/systemPrompt`，可选地等待
`sessionPersistence`
([`agent-loop/index.ts:295-380`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/agent-loop/src/index.ts#L295-L380))。
### events 与 waterfall
Cordis 有五种 dispatch mode：同步广播 `emit`、并行等待 `parallel`、顺序 bail
的 `serial`、同步 `bail`、around-middleware `waterfall`
([`events.ts:24-32`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/events.ts#L24-L32))。
`ctx.on()` 本身也是 effect，监听器随 fiber 自动移除
([`events.ts:245-301`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/events.ts#L245-L301))。

`waterfall` 把最后一个参数作为内层 default，每个 listener 收到同一个 `next`；
调用 `next()` 才继续，不调用就是短路/否决
([`events.ts:224-243`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/events.ts#L224-L243))。
实际用途包括：
- `llm/stream` 包装 provider stream
  ([`llm/index.ts:974-998`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/llm/llm/src/index.ts#L974-L998))；
- tool pipeline 的 `pre-execute -> guards -> execute -> post-execute -> result`
  ([`tools/index.ts:1463-1505`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/tools/src/index.ts#L1463-L1505),
  [`tools/index.ts:1562-1595`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/tools/src/index.ts#L1562-L1595))；
- `agent/pre-step` 注入 skill 内容，而无需修改 agent loop
  ([`tool-skill/index.ts:163-204`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/skill/tool-skill/src/index.ts#L163-L204))。
### effect 与 dispose
`ctx.effect(setup)` 立即执行 setup，收集其返回的一个或多个 disposer；显式调用
返回句柄或 fiber unload 都会按逆序释放，重复 dispose 是 no-op
([`fiber.ts:402-441`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/fiber.ts#L402-L441))。
插件 fiber 的 disposer 同时由父 fiber 持有，故父卸载会递归清理子插件
([`fiber.ts:265-297`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/fiber.ts#L265-L297))。

一个重要细节：普通 fiber unload 用 `Promise.all` 并发运行其顶层 disposers；
若资源存在严格拆除顺序，必须放进同一个 disposer 内显式 await
([`fiber.ts:675-695`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/fiber.ts#L675-L695))。
领域注册 API 也把注册动作包装为 effect，例如 LLM route
([`llm/index.ts:357-393`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/llm/llm/src/index.ts#L357-L393))
和 skill provider
([`skill/index.ts:380-424`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/skill/skill/src/index.ts#L380-L424))。
## 各子系统如何插件化
### Agent loop
`dsh-agent` 定义 public `Agent`、registry 与事件；`dsh-agent-loop` 是唯一默认具体
factory/driver。loop 注册到 `ctx.agents.setFactory()`，外部插件只依赖 agent
contract，不依赖 loop 包。loop 自身依赖 sessions、LLM、tools 和 system prompt，
并用 effect 绑定 factory ownership
([`agent-loop/index.ts:295-353`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/agent-loop/src/index.ts#L295-L353))。
### Model/provider
`LlmRuntime` 是 provider-name 到 adapter 的注册表，也是统一 streaming API；
adapter package 注入 `llm` 后注册 route。DeepSeek adapter 的实际入口只声明
`inject = ['llm']`，再调用 `registerConfigurableProviders` 和 `registerAdapter`
([`llm-deepseek/index.ts:75-81`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/llm/llm-deepseek/src/index.ts#L75-L81),
[`llm-deepseek/index.ts:434-458`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/llm/llm-deepseek/src/index.ts#L434-L458))。
### Tool
`ToolRuntime` 同时是 scoped registry 和执行流水线；tool leaf package 不提供新
service，而是注入 `tools` 并注册 definition。注册可落到 global 或 agent scope，
scope-local 同名项覆盖 global
([`tools/index.ts:783-837`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/tools/src/index.ts#L783-L837),
[`tools/index.ts:1031-1061`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/tools/src/index.ts#L1031-L1061))。
### Sandbox
`dsh-sandbox` 定义抽象 `SandboxProvider.confine(argv, policy)`，要求无法执行约束时
fail closed；`sandbox-local` 实现平台 runner，并把 ACL 临时授权撤销放入 effect
([`sandbox/index.ts:146-176`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/sandbox/sandbox/src/index.ts#L146-L176),
[`sandbox-local/index.ts:270-316`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/sandbox/sandbox-local/src/index.ts#L270-L316))。
### Session/log
`SessionStore` 只管进程内 append-only session 与事件，不实现持久化；持久化插件
监听 `session/event`，响应 `session/flush`，并在 dispose 时 drain
([`session/index.ts:786-840`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/session/src/index.ts#L786-L840))。
`SessionPersistence` 是抽象 service，JSONL/SQLite 是独立 provider
([`session-persistence/index.ts:78-96`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/session/session-persistence/src/index.ts#L78-L96))。
### Memory、skills、subagent、workflow
- memory：无内建 domain seam；通过 `dsh-mcp-client` 变成普通工具。
- skills：`SkillRegistry` 聚合 global + scoped provider；filesystem/badge 是 provider，
  `tool-skill` 负责模型可见 catalog、加载工具和 pre-step 注入
  ([`skill/index.ts:350-424`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/skill/skill/src/index.ts#L350-L424),
  [`tool-skill/index.ts:24-83`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/skill/tool-skill/src/index.ts#L24-L83))。
- subagent：`SubagentRuntime` 是 named multi-provider registry，provider 可共存；
  注册是 effect-scoped，删除 provider 只阻止新 start，不撤销已返回 run
  ([`subagent/index.ts:170-200`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/subagent/subagent/src/index.ts#L170-L200),
  [`subagent/index.ts:378-400`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/subagent/subagent/src/index.ts#L378-L400))。
- workflow：definition 是单实例抽象 `WorkflowEngine`，不像 subagent 那样支持多个
  named provider；worker-thread 实现注入 `subagents`，脚本中的 `agent()` 经该
  registry 路由
  ([`workflow/index.ts:150-168`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/workflow/workflow/src/index.ts#L150-L168),
  [`workflow-worker-thread/index.ts:107-127`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/workflow/workflow-worker-thread/src/index.ts#L107-L127))。
### UI/transport
Web 被拆成：
1. `host-webserver`：无业务语义的 HTTP carrier 和 route registry；
2. Typert/API gateway 与 `host-apiproxy`：transport-neutral dispatch；
3. `client-connection`：Host 侧注册 `/api`，browser 侧实现 fetch/SSE；
4. `client-modules`：扫描 Loader entries 对应 package 的 `dsh.client` manifest，
   生成 `window.__DSH_BOOT__` 图并提供 `/plugins/<id>/client.js`；
5. 40 个 UI 叶包：通过 client-side services/slots 组合页面。

`ClientModuleRegistry` 的扫描、route 注册和 boot injection 均由 lifecycle effect
管理
([`client/modules/index.ts:275-345`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/client/modules/src/index.ts#L275-L345),
[`client/modules/index.ts:429-463`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/client/modules/src/index.ts#L429-L463))。
## Dependency graph
```mermaid
flowchart LR
  Profile --> BundlePatch
  BundlePatch --> LoaderEntry
  LoaderEntry --> Fiber
  Fiber --> Service
  Fiber --> Effect
  Service --> DomainRegistry
  Provider -->|inject service| DomainRegistry
  Consumer -->|inject service| DomainRegistry
  Consumer --> Waterfall

  AgentLoop --> Agents
  AgentLoop --> Sessions
  AgentLoop --> LLM
  AgentLoop --> Tools
  DeepSeekAdapter --> LLM
  ToolPlugin --> Tools
  SandboxImpl --> Sandbox
  PersistenceImpl --> SessionPersistence
  SkillProvider --> Skills
  ToolSkill --> Skills
  SubagentProvider --> Subagents
  WorkflowWorker --> WorkflowEngine
  WorkflowWorker --> Subagents
```
### “直接依赖其他插件”的准确答案
需要区分两种直接依赖：
1. **静态包依赖**：manifest 的 `dependencies/peerDependencies`。例如
   `dsh-agent-loop` peer-depends on agent、LLM、session、persistence、prompt、
   tools、settings；这些是编译契约和共享类型依赖
   ([`agent-loop/package.json:35-46`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/agent-loop/package.json#L35-L46))。
2. **运行时 service 依赖**：entry/class 的 `inject`。例如 DeepSeek adapter 只需
   `llm`；tool-skill 需 `agents/tools/skills`；worker workflow 需 `subagents`。
   它们依赖 service contract，不绑定具体 provider。

例外是 **bundle**：它必须在自身 manifest 直接列出 patch 中挂载的所有插件，以便
Node 从该 layer anchor 解析。`dsh-base` 的依赖表就是 78-row 基础闭包
([`base/package.json:36-123`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/bundle/base/package.json#L36-L123))；
`dsh-web-app` 同样直接列出 Host 与 UI roster
([`web-app/package.json:41-122`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/bundle/web-app/package.json#L41-L122))。
### 是否有聚合 registry
- 有框架级 `ctx.registry`，但它按 callback 保存 runtime 及其 fibers，只用于
  生命周期和检查，不是业务能力目录
  ([`registry.ts:189-197`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/registry.ts#L189-L197),
  [`registry.ts:269-290`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/cordis/src/registry.ts#L269-L290))。
- 有 Loader entry tree，Web plugin inventory 每次直接投影 entry id、module name、
  enabled 和 fiber phase，不维护第二份 catalog
  ([`plugin-inventory/index.ts:42-69`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/host/plugin-inventory/src/index.ts#L42-L69))。
- 有多个领域 registry：LLM adapters、tools、skills、subagents、routes、client
  modules、Typert。没有把这些统一成一个 `PluginRegistry` 的业务抽象。
## Composition mechanism
### Bundle
bundle 是 npm package，其 manifest 通过
`"dsh": {"bundle": {"patch": "./cordis.patch.yml"}}` 导出 patch。`dsh-base`
就是纯 patch carrier
([`base/package.json:25-40`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/bundle/base/package.json#L25-L40))；
Headless/Web bundle 还导出各自 runtime glue entrypoint
([`headless/package.json:16-44`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/bundle/headless/package.json#L16-L44))。
### Profile
profile 位于 `$DSH_HOME/profiles/<name>`，其 `package.json` 的
`dsh.profile.bundles` 是有序 bundle 名单，另有自己的 `cordis.patch.yml`。
官方模板为：
```text
web      = dsh-base + dsh-web-app
headless = dsh-base + dsh-headless
```
来源：
[`profile.ts:1-21`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/boot/app-boot/src/profile.ts#L1-L21)、
[`profile.ts:113-125`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/boot/app-boot/src/profile.ts#L113-L125)。
### Patch/config
最终顺序是：
```text
empty root
  -> bundles in profile order
  -> profile cordis.patch.yml
  -> $DSH_HOME/cordis.patch.yml
  -> repeated --patch overlays
  -> launcher-derived patches
```
CLI 的实际组合代码将 bundle patches、profile、home、overlay 依次交给
`composeEntries`
([`profile-boot.ts:121-170`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/apps/cli/src/profile-boot.ts#L121-L170))；
后者调用 Include 唯一的 `applyEntryPatches`
([`profile.ts:405-419`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/boot/app-boot/src/profile.ts#L405-L419))。

patch 可插入 row，或按 `id` 替换 `config/disabled/inject/isolate` 等字段；实现逐字段
赋值，因此目标 `config` 整体被替换，不做 deep merge。新增 row 会立即进 id map，
允许同一 patch 序列的后项继续修改它
([`include/index.ts:43-127`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/include/src/index.ts#L43-L127))。
`!!js` 只作为 expression node 解析，直到 entry 依赖满足后才在其 context 插值
([`include/index.ts:9-23`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/include/src/index.ts#L9-L23),
[`loader/index.ts:92-101`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/vendor/loader/src/index.ts#L92-L101))。

`dsh plugin --profile ... add` 本质是 profile 目录内的 pnpm 操作；安装后只有声明
`dsh.bundle` 的 dependency 才自动加入 bundle list
([`apps/cli/src/plugin.ts:1-9`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/apps/cli/src/plugin.ts#L1-L9),
[`plugin.ts:47-90`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/apps/cli/src/plugin.ts#L47-L90))。

agent preset 是第二层组合：Web 把 per-agent tools/prompt/workflow 从 host base
禁用，再按 session scope 挂载 `agent.cordis.yml`。process-wide registry 留在 host，
agent-specific contributions 进入 scope；真正提供 service 的 preset row 必须放在
`isolate` realm
([`web-app/cordis.patch.yml:297-355`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/bundle/web-app/cordis.patch.yml#L297-L355),
[`standard/agent.cordis.yml:1-18`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/apps/cli/config/agent-presets/standard/agent.cordis.yml#L1-L18))。
## Lessons for MiuMiu + Rust Nucleus
### 当前对应关系
MiuMiu 已有可承接这些机制的真实边界：集中装配点
[`ChatRuntime`](../../src/runtime/chat_runtime.rs)，LLM 与
[tool](../../src/tools/registry.rs) 注册表，独立的 [run/graph](../../src/runtime/graph)
持久执行模型，以及一等 [memory domain](../../src/memory/system.rs)。但
[`providers/mod.rs`](../../src/llm/providers/mod.rs) 仍静态 `match ProviderId`；
[`plugins/mod.rs`](../../src/plugins/mod.rs) 只适配外部 skills/MCP，不是内部
Nucleus runtime。迁移必须保留前述 durable run/effect 与 memory 语义。
### 可迁移机制
1. **Nucleus capability key + typed registry**
   用 Rust trait/object 或 enum-backed typed handles 表示 `LlmService`、
   `ToolService`、`SessionStore`、`MemoryService`、`WorkflowEngine` 等稳定契约；
   consumer 只依赖契约，不依赖实现 crate。先改 LLM 的静态 `match`，收益最大。
2. **RAII registration token**
   `register_*` 返回拥有唯一撤销权的 token，`Drop` 做同步注销，显式
   `shutdown().await` 处理异步 drain。它对应 Cordis effect，但更符合 Rust
   ownership，且应禁止“token 已 drop 后再 replace”。
3. **Host scope 与 agent scope**
   process singleton：LLM registry、durable store、memory、subagent provider
   registry、transport；agent scope：tool visibility、prompt contributions、
   workflow engine、skill view。可借鉴 scoped overlay，而不是复制整个 runtime。
4. **显式 interceptor pipeline**
   为 LLM stream、agent pre-step、tool pre/around/post/result 定义有序 typed
   middleware。短路结果必须是 enum decision，不能依赖“忘记调用 next”的隐式语义。
5. **Definition/provider/consumer 包结构**
   每个需要多实现或独立演化的能力才拆三角色；单实现能力不要为了形式拆 crate。
   优先候选是 LLM、sandbox/process、session persistence、subagent、workflow。
6. **Profile/bundle composition**
   用纯数据 TOML/YAML profile 选择 feature modules 和 provider，稳定 instance id
   支持 override/disable；启动前完整 validate、构建依赖 DAG、检测 duplicate
   providers/cycles，再原子发布 runtime。
7. **领域 registry，而非万能 registry**
   保留 ToolRegistry、LLM registry、skill catalog、subagent providers 各自的不变量；
   Nucleus registry 只负责实例、依赖和生命周期观测。
### 不应迁移
1. **JS Proxy + declaration merging**：Rust 用 trait、newtype key、associated type 和
   编译期模块边界即可；复制动态 `ctx.foo` 会丢失 Rust 的主要优势。
2. **任意 npm/ESM 进程内插件**：MiuMiu 的不可信扩展继续走 MCP/Agent Plugins
   子进程边界；原生插件宜静态链接或使用稳定 RPC/WASI ABI，不能直接加载 Rust
   dylib 并承诺 ABI 稳定。
3. **`!!js` 配置表达式**：它把配置变成代码执行和隐式时序。Rust Nucleus 应采用
   schema 化静态配置、环境变量引用和有限条件表达式。
4. **PENDING 永久静默**：构建 DAG 时缺 provider 应启动失败；只有明确声明
   `optional`/late-bound 的依赖可等待，并应暴露诊断。
5. **顶层 disposer 并发语义**：MiuMiu 的 runtime/store/memory/worker 存在严格
   durability 顺序，应使用结构化 shutdown phases，而非默认 `Promise.all` 等价物。
6. **照搬 session 模型**：MiuMiu 已有 durable run、graph CAS、effect receipts、
   `effectUnknown` 和 memory outbox；这些安全语义比上游 session plugin 生命周期
   更强，重构时必须保持，不能退化为仅靠 event listener drain。
7. **把 portable Agent Plugin 等同 Nucleus plugin**：前者是外部目录包，仅承载
   skill/MCP；后者应是内部 capability composition。两者可以共享 inventory，
   但信任级别、ABI 和生命周期不同。
### 建议的最小落地顺序
1. 定义 `NucleusModule`、typed dependency、RAII token 和 inventory；先静态注册。
2. 将 `ChatRuntime` 拆为 validate/activate/ordered-shutdown 三阶段。
3. 先迁移 LLM provider 与 tool policy，保持 run/memory/graph 数据模型不变。
4. 再增加 host/agent scope 和 profile；最后才评估热替换。
5. Agent Plugins v1 保持受限外部 adapter，不直接获取内部 service registry。
## Risks / unknowns
- 上游处于 developer preview，README 明示会有 breaking changes；该 commit
  只能作为设计样本，不应作为稳定兼容目标
  ([`README.md:9-15`](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/README.md#L9-L15))。
- 227 是 package manifest 数，不是可挂载入口数。subpath exports、多实例 rows、
  browser half 和纯库使“插件总数”没有单一正确数字。
- `inject` 解决 availability 与 restart，不表达业务 readiness、版本约束或迁移；
  这些仍由各 service 自己验证。
- waterfall 的结果依赖 listener 顺序和 `next()` 纪律；Rust 迁移若保留动态排序，
  必须定义稳定 priority、冲突规则与可观测 trace。
- profile patch 的整块 `config` 替换易于推理，但用户升级时会漏掉新增默认字段；
  MiuMiu 需要在可预测覆盖与配置演进之间明确取舍。
- 上游 Web 动态 client bundle 依赖同一版本的 Host/Client contracts；它不是
  跨版本插件协议。MiuMiu 若支持独立 UI 插件，需要另行设计 wire-version
  negotiation。
- 本报告未执行上游测试或构建；研究目标是固定源码架构，不是验证该 commit 的
  可运行性。
## Sources
正文的 66 个 permalink 是完整引用清单，均固定到 commit
`b150a551b8d465e31e418e1b2eaf5e79bbb7d28e`；来源类型仅包括官方源码、仓库内
docs、YAML 配置和 package manifests，未采用二手文章。
