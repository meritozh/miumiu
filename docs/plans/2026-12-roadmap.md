# MiuMiu 基础架构路线图 · 2026-12-28

从 main 的 `a679b7e` 起，P0 至 P3 的基础代码已落地。当前入口是 [API 4 客户端](../features/clients-and-daemon.md)、[会话内核与单库](../architectures/runtime-and-storage.md)和[对齐端口](2026-12-p3-alignment-port.md)。下表记录实现范围，采用 Git 的左开右闭区间。P3 的终点是本体实现提交，后续文档与里程碑验收单列。

| 阶段 | 已落地的提交范围 | 结果与当前代码入口 |
| --- | --- | --- |
| P0 缓存 | `a679b7e..bf1f25d0` | 稳定模型请求前缀、区分缓存作用域、限制 ACP 续接披露。见 `src/llm/providers/openai_responses.rs`、`src/llm/providers/anthropic.rs`、`src/kernel/external.rs`。 |
| P1a 解耦 | `bf1f25d0..9d135323` | 独立装配 MCP，验证工具效果和子任务中断。现行入口为 `src/composition/application.rs`、`crates/miumiu-core/src/tool.rs`、`src/kernel/tree/children.rs`。 |
| P1b 删减 | `9d135323..df8eaeb9` | 移除 Work、Graph、Topic 和 Bundle，保留项目、线性会话与运行时授权。见 `src/daemon/v2/projects.rs`、`src/daemon/v2/sessions.rs`、`crates/miumiu-core/src/profiles.rs`。 |
| P2a 内核 | `df8eaeb9..425f93bd` | 纯 Rust 决策、单库事务、会话树恢复、ACP ExternalAgent。见 `crates/miumiu-core/src/decide.rs`、`crates/mmdb/src/store/commit.rs`、`src/kernel/recovery.rs`、`src/kernel/ports.rs`。 |
| P2b 切换 | `425f93bd..e983f696` | daemon、CLI、NSH 桌面统一使用 `/v2` 和共享客户端，移除旧执行栈。见 `src/daemon/v2/mod.rs`、`crates/miumiu-client/src/commands.rs`、`src/transport/cli.rs`、`crates/miumiu-native/src/v2.rs`。 |
| P3 对齐与本体 | `e983f696..c8e194f0` | MMDB v9、分级复核、冻结卡片与增量、受限记忆工具、独立的可选本体绑定。见 `crates/mmdb/src/store/mod.rs`、`src/kernel/memory.rs`、`src/kernel/memory/model.rs`、`src/ontology/mod.rs`。 |

## 后续研究与明确留出的能力

依照[蓝图与 Owner 批注](../research/2026-12-agent-foundation-architecture.md)和[开发准则](../../CONTRIBUTING.md)，以下内容不计入本轮交付。

- **个人对齐研究先行。** 审美、个性和风格的提取与演进没有预定算法。Reflect 与每日复核摘要等研究后再定。现有入口是 `src/memory/fact_card.rs`、`src/memory/distill.rs` 与 `desktop/src/components/MemoriesView.tsx` 的逐条复核。
- **检索范围。** 延后自动注入 `Context(Recall)`、时间线树与原始日志召回。当前 `src/kernel/memory/model.rs` 只按事实检索，并经事实来源展开原文。`src/kernel/tree/memory.rs` 处理会话内记忆增量。
- **出处与专家披露。** 延后从蒸馏逐字引文生成 OwnerStated。Q6 保持禁止，专家简报不得附带个人 Feedback。见 `crates/miumiu-core/src/alignment.rs`、`crates/miumiu-core/src/brief.rs`、`src/kernel/tree/children.rs`。
- **本体互通。** 暂不向 ACP 的 `session/new.mcpServers` 或 Codex 配置转发本体 URL，不提供 `miumiu mcp-proxy`，不做 Reflect 自动桥接草稿。已审查的内置草稿工具仍需显式授权。见 `src/agents/acp/session.rs`、`src/transport/cli.rs`、`src/ontology/tools.rs`。

## 验收与历史

实现范围和里程碑验收分开记录。跨协议前缀、记忆撤回与本体缺席的回归入口分别在 `src/composition/application/tests/wire.rs`、`src/kernel/tests/memory.rs` 和 `src/composition/application/tests/ontology.rs`。不以模拟测试推断真实供应商的缓存命中率。

早期决策可查 [H 线](2026-12-h-line.md)、[H 后续](2026-12-h-followups.md)与 [M3 记忆](2026-12-m3-memory.md)。完整旧路线图可用 `git show c8e194f0:docs/plans/2026-12-roadmap.md` 追溯。
