# 内置模型与外部智能体

在输入框旁选择执行方式和本次聊天的模型，在设置中保存默认模型。外部智能体在 `config.json` 的 `harnesses` 中配置。见 `desktop/src/components/HarnessControls.tsx`、`src/rpc/control.rs`。

| 选择 | 会话打开时发生什么 |
| --- | --- |
| 内置 | 按聊天路由或指定的 Magpie 模型 ID 建立绑定，组装项目指令，检查记忆披露资格。 |
| 外部 ACP | 按 profile 启动外部智能体，由它选择模型。宿主不注入内置系统提示、个人卡片或本体服务配置。 |

见 `src/composition/application/session.rs`、`src/llm/router.rs`、`src/agents/acp/session.rs`。外部会话交接和恢复由 `src/kernel/external.rs` 处理。

在输入框旁选择计划模式可请求只读规划，不能突破创建时的模式上限。宿主只能直接拒绝交给它审批的操作，外部进程自身权限仍需单独约束。见 `desktop/src/components/HarnessControls.tsx`、`crates/miumiu-core/src/permission.rs` 和 `src/tools/confinement.rs`。

调用次数、token 和截止时间是独立预算。缺失的用量不能补回硬额度。预算规则见 `crates/miumiu-core/src/budget.rs`，执行循环见 `src/kernel/builtin.rs`。

## 选择 Magpie 模型

引导页的「刷新」只测试连接。设置页有未保存的地址或密钥改动时，「刷新」只预览候选网关的模型。没有改动时会刷新当前网关，输入框旁的模型列表也随之更新。

**测试新地址也会使用已保存的密钥**，除非输入新密钥或明确清除原密钥。要试用无鉴权连接，请先点「清除已保存的密钥」。保存后更改才会生效。请只测试可信网关。

输入框旁的「刷新」重新获取运行中网关的模型。每个选项显示模型名和接收内容的上游。可选推理等级取自该模型，切换模型时优先沿用原等级。若该等级缺失，就选择低于它的最高等级，若仍找不到就选最低等级。未选择等级时保留自动设置。

`llm.routing` 可以为空。配置路由时须同时提供 `chat` 和 `general`，可另设 `memory`。第一次选择聊天模型时会补上缺少的 `general`。记忆提炼优先用 `memory`，缺省时用 `general`。聊天模型所属的上游默认可信，其他上游须列入 `llm.memoryInference.trustedOwners`。上游取自 Magpie 的 `owned_by`，缺失时使用完整模型 ID。请只授权可以接收对话内容的上游。

网关暂时离线时，可以继续浏览历史和使用外部 ACP 智能体。请检查 Magpie 是否已启动、地址是否正确，以及网关是否接受密钥。网关在线但没有可选模型时，检查模型是否支持文本输入、工具调用和 Messages 或 Responses 原生接口。模型还需要至少 2,048 个令牌的上下文。
