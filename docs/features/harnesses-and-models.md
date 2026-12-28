# 内置模型与外部智能体

用 `miumiu harness profiles` 查看已配置的执行配置，`miumiu harness candidates` 查看候选。模型目录命令见 `miumiu catalog --help`。入口见 `src/transport/cli.rs`、`src/daemon/v2/control.rs`。

| 选择 | 会话打开时发生什么 |
| --- | --- |
| 内置 | 按路由或指定的 provider 与模型建立绑定，组装项目指令，检查记忆披露资格。 |
| 外部 ACP | 按 profile 启动外部智能体，由它选择模型。宿主不注入内置系统提示、个人卡片或本体服务配置。 |

见 `src/composition/application/session.rs`、`src/llm/router.rs`、`src/agents/acp/session.rs`。外部会话交接和恢复由 `src/kernel/external.rs` 处理。

`miumiu session mode <UUID> approval-required --plan` 可请求只读规划，不能突破创建时的模式上限。宿主只能直接拒绝交给它审批的操作，外部进程自身权限仍需单独约束。见 `src/transport/cli.rs`、`crates/miumiu-core/src/permission.rs` 和 `src/tools/confinement.rs`。

调用次数、token 和截止时间是独立预算。缺失的用量不能补回硬额度。预算规则见 `crates/miumiu-core/src/budget.rs`，执行循环见 `src/kernel/builtin.rs`。
