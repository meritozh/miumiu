# MiuMiu 架构

一次输入沿原生桥、私有 RPC、核心子进程、会话内核到达纯决策函数。内核负责执行和提交，客户端通过快照与增量观察结果。入口依次见 `crates/miumiu-client/src/rpc/commands.rs`、`src/rpc/sessions.rs`、`src/kernel/tree.rs`、`crates/miumiu-core/src/decide.rs`。

| 开发问题 | 负责模块 |
| --- | --- |
| 谁选择实现、冻结能力、回收任务？ | [组合根](composition-and-contracts.md) |
| 输入、工具调用和外部智能体怎样运行？ | [执行与模型](execution-and-llm.md) |
| 谁持有会话、记忆和恢复依据？ | [内核与存储](runtime-and-storage.md) |
| 桌面端如何启动核心、订阅更新、处理冲突？ | [桌面端与核心](daemon-and-clients.md) |
| 如何接入工具、本体和对齐实现？ | [扩展边界](extending.md) |

`crates/miumiu-core/Cargo.toml` 给出纯领域层的依赖边界。`crates/mmdb/src/store/mod.rs` 封装数据库，`src/kernel/ports.rs` 定义宿主能力，`src/composition/application.rs` 将适配器组装成应用。依赖与授权检查见 `tools/verify-architecture.sh`。
