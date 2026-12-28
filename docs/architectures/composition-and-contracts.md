# 组合根与生命周期

`src/composition/application.rs` 的 `Composition` 持有内核、模型路由、工具宿主所需的服务和后台任务。`Drivers` 汇集执行所需的端口，定义见 `src/kernel/mod.rs`。启动顺序决定服务不可用时会影响哪些路径。

1. `start_with_alignment` 读取配置和默认授权，建立模型目录、沙箱、工具、技能和提示，调用 `bindings` 组装驱动。默认 `FactCard` 由 `start_with_providers` 注入。见 `src/composition/application.rs`、`src/composition/tools.rs`。
2. `start_kernel` 先校验格式并独占打开数据库，再连接通用 MCP、同步工具并启动内核。同步或内核启动失败会尝试断开 MCP。见 `src/composition/application.rs`、`src/composition/reset.rs`。
3. `start_background` 跟踪 MCP 重连、获授权的记忆维护，以及配置和授权同时存在时的本体发现。慢速本体握手不阻塞启动。见 `src/composition/application.rs`、`src/composition/application/tests/ontology.rs`。

## 会话边界

`src/composition/application/session.rs` 将项目、工作区、模式和模型选择转换成 `OpenSession`。`crates/miumiu-core/src/profiles.rs` 定义 standard 修订 4。授权快照决定可选能力，可信路由与记忆授权共同决定 `disclose_memory`。外部智能体和委派子会话关闭个人记忆披露，见 `src/kernel/tree/children.rs`。

## 停机

`shutdown_shared` 取消宿主令牌，关闭并等待任务跟踪器，检查组合根与内核是否仍被持有，再关闭内核、断开通用 MCP。若后两项均失败，保留两份错误。RPC 服务先停止接收请求并回收任务，释放顺序见 `src/rpc/server.rs`。停机实现见 `src/composition/application.rs`。
