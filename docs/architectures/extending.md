# 扩展 MiuMiu

先判断现有配置能否表达需求。Rust 实现在编译期由 [组合根](../../src/composition/root.rs) 装配，没有运行时插件加载器。遵循[开发准则](../../CONTRIBUTING.md)，只在真实变化处增加接口。

## 无需重新编译

- 技能包放在默认 skills 目录或 `config.json` 的 `skills.roots` 下。用 `SKILL.md` 的 YAML 头声明 `name` 和 `description`，正文写操作步骤。可执行的 `scripts/` 文件各注册为一个工具，进程受沙箱约束。外部工具服务在 `mcp.servers` 配置 stdio 命令或 HTTP URL。分别用 `extension/skills` 和 `extension/mcp` 授权模型访问。
- 接入受支持的 ACP CLI 时，在 `config.harnesses` 增加对应条目，核对命令与权限模式映射。新增协议才需要驱动。
- 用 [HarnessProfile](../../crates/miumiu-contracts/src/harness.rs) 组合模型、模式和工具策略，通过 API 管理 `runtime.harness_profiles_v1`，每回合用 `HarnessSelection` 选择。省略 `tools` 继承已授权集合，空列表禁用全部，显式白名单只能收窄权限。

## 编译期接入

1. 工具实现 [ToolHandler](../../src/tools/types.rs)，声明唯一名称、输入输出 schema、FeatureId 和真实副作用。在组合根调用 [ToolRegistry::register_scoped](../../src/tools/registry.rs)，把返回的 ToolRegistration 留在 cleanup 中，释放即撤销注册。
2. 需要模型指引时调用 [PromptRuntime::add](../../src/agent/prompt.rs)，传唯一 id、优先级、System 或 Ephemeral 目标、同一能力标识及渲染函数。重复 id 会失败，片段与组合实例同寿命。
3. 新的回合执行方式实现 [HarnessDriver](../../src/harness/driver.rs)，加入 Drivers 和 [路由](../../src/harness/routing.rs)，验证选择、取消和恢复。新模型服务实现 [ModelClient](../../crates/miumiu-contracts/src/model.rs)，在 [ProviderId](../../crates/miumiu-contracts/src/llm.rs) 及其 `ALL` 列表中声明，在 [mount](../../src/llm/providers/mod.rs) 匹配连接函数。
4. 新增能力时在[能力清单](../../crates/miumiu-core/src/profiles.rs) 声明标识，核对标准授权和模板修订号。在组合根启动服务并安排清理。用同一构建分别验证授予和未授予该能力的 profile。

## 桌面面板约束

按[面板蓝图 L1–L2](../research/2026-12-harness-customization-prior-art.md) 在桌面注册单实例 kind、默认位置、可关闭性和双语标题键，重复 kind 在启动时失败。用 `requires` 对照 bootstrap 的 `featureSnapshot.grants`，缺能力时跳过面板。面板只接收 PanelContext 的只读投影、`run(commandId, args)` 和 `t`，禁止导入 bridge 或可写 store。每个面板独立使用 ErrorBoundary 和本地化重置入口。停止、审批、队列、对账、投影、设置和重置入口留在布局外。布局只描述几何，不能触发执行或授予权限。

## 引入 hook 的前提

目前没有 hook。出现两个具体使用方后，先在 ledger 提交点提供只读观察。若需权限拦截，必须无条件执行 `builtin_gate`，合并结果只能要求确认或拒绝，不能放行或改写工具参数，以保持审批摘要与回执一致。错误或 panic 必须中止调用并报告。hook 编译进程序，配置或作用域不能移除它，顺序由组合根显式指定。
