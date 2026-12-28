# 扩展边界

| 要替换的行为 | 接入点 | 保留的约束 |
| --- | --- | --- |
| 工具实现 | `src/composition/tools.rs`、`src/tools/registry.rs` | 用 `crates/miumiu-core/src/tool.rs` 描述效果，模式与审批沿用 `crates/miumiu-core/src/permission.rs`。 |
| 外部执行 | `src/kernel/ports.rs` 的 `ExternalAgent`，参考 `src/agents/acp/mod.rs` | 由 `src/kernel/external.rs` 管理披露和派发。 |
| 个人对齐 | `crates/miumiu-core/src/alignment.rs` 的 `AlignmentProvider`，默认 `src/memory/fact_card.rs` | 宿主决定候选、字节预算和撤回。提议生成另见[研究交接](../plans/2026-12-p3-alignment-port.md)。 |
| 桌面命令 | `crates/miumiu-client/src/rpc/`、`src/rpc/dispatch.rs`、`crates/miumiu-native/src/lib.rs`、`crates/miumiu-native/src/rpc.rs`、`desktop/src/bridge.ts` | 共用客户端协议。文案同时维护 `locales/en.yml` 和 `locales/zh.yml`，检查见 `crates/miumiu-native/tests/desktop_locales.rs`。 |

## 本体绑定为何单独审查

`src/mcp/bridge.rs` 对通用导入工具采用保守写入策略。`src/ontology/tools.rs` 将独立服务返回的定义与 `src/ontology/schemas.json` 核对，仅为审过的读操作授予只读语义。搜索强制只查已发布内容、最多五条。资产非首片必须给出上一片的 `expected_revision`，宿主移除该参数并检查响应版本。

草稿写入非幂等，需要明确同意。所有本体工具在规划模式隐藏，输出按不可信证据处理且不可蒸馏。策略与集成用例见 `src/ontology/tools.rs`、`src/composition/application/tests/ontology.rs`。

`src/ontology/transport.rs` 在 HTTP 层加凭据。`src/ontology/mod.rs` 将发现限制为十秒，连接失败按一至六十秒退避，断线释放注册，定义不符则停止本次绑定。修复定义后需重启，发现完成后需新开会话取得工具。
