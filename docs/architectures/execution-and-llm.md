# 执行与模型

同一会话树接收内置和 ACP 驱动的观察。驱动通过端口报告结果，不能直接写会话。见 `src/kernel/ports.rs`、`src/kernel/tree.rs`。

## Magpie 发现与路由

`plugin-config` 规范化网关地址，保留反向代理前缀，去掉尾部斜线和一层版本后缀。显式配置优先，之后依次检查环境变量、网关文件和回环默认地址。配置加载只校验结构。密钥和模型可用性由运行期检查。

`src/llm/magpie.rs` 请求模型列表，连接超时 2 秒，整个请求超时 5 秒。只读取第一页，按模型的原生接口选择 Messages 或 Responses，两者都有时优先 Messages。缺少输出限制时沿用窗口预算。发现和生成都只在有网关密钥时发送 Bearer 鉴权。

`src/llm/registry.rs` 在同一次读取中解析模型和上游信任。会话将网关目的地、上游归属、模型 ID、推理等级、接口和信任决定冻结，固定模型的 ID 允许包含斜线。每次调用使用当前网关和当前令牌预算。本机回环端口或限制变化允许续接，网关地址（非回环主机/端口、协议或路径前缀）、上游归属、接口、信任或所选路由变化会要求新开或分叉会话。失败的生成不会自动改投其他模型。

## 内置轮次

`src/kernel/builtin.rs` 在有披露资格的轮次先请求记忆增量，再请求生成。`crates/miumiu-core/src/render.rs` 根据冻结头与已提交窗口生成请求，`src/kernel/compaction.rs` 管理窗口预算。压缩时仅在摘要模型的输入中缩短过长的历史工具输出，检查点的 `references` 列表只保留在该输入中逐字核对过的标识符。Responses 用网关端点和密钥的摘要、会话作用域、模型、指令、工具及推理配置计算提示缓存键，Messages 在请求中设置缓存断点。编码与跨轮回归见 `src/llm/providers/openai_responses.rs`、`src/llm/providers/anthropic.rs`、`src/composition/application/tests/wire.rs`。

派发工具时仍检查当前模式。审批、派发记录和停止由 `src/kernel/tree/control.rs` 处理，权限规则见 `crates/miumiu-core/src/permission.rs`。`delegate` 走 `src/kernel/tree/children.rs`，子级移除再次委派的授权，不能提高运行模式。记忆工具另走 `src/kernel/tree/memory.rs`。

## ACP 轮次

`ExternalAgent` 端口见 `src/kernel/ports.rs`，适配器见 `src/agents/acp/mod.rs`。`src/kernel/external.rs` 构造首次披露和子任务简报，按原生绑定判断续接，发送前经过宿主许可。`src/agents/acp/session.rs` 执行打开、恢复和模式选择。恢复依赖原生会话身份，不能假定每次请求都是全新对话。

每轮打开或恢复原生会话后，适配器从 `config_options` 读取可选项。权限模式（`Mode`）由宿主单独管理，排除在通用选项之外。适配器先应用模型选择，再按 ID 顺序用最新返回的选项核对其余选择。若选项消失、值失效或智能体未确认所选值，本轮以 `NotStarted` 结束，不发送 `session/prompt`。

智能体接受提示后，若有可记录的选项，内核在该轮写入 `ExternalUpdate::ConfigOptions`，包含已确认的值和候选项。分叉不继承保存的选择。桌面端只读取序号大于 `forkedFrom.at` 的最近一条选项记录，避免将父会话的确认值用于新分支。

外部结果未明时，恢复判断由 `src/kernel/recovery.rs` 和 `crates/miumiu-core/src/restart.rs` 作出。客户端通过[收件箱](../features/clients-and-daemon.md)提供核对证据。
