# 用 ACP v2 统一外部 harness

## 目标与边界

遵循[项目开发准则](../../CONTRIBUTING.md)，按业务事实的归属划分职责。MiuMiu 决定一次尝试能读什么、何时需要本人同意、如何记账和结算。[acp-universe](https://github.com/meritozh/acp-universe/tree/39eee3d2d6f4b88b713afb22ed25d2dc2699ee5f) 负责具体 CLI 的协议、进程组与关闭。根包只直接引入该修订的 `acp-core` 和 `acp-router`。保留内置执行循环、模型 provider、会话与 Work 契约。

## 接口与取舍

1. `plugin-config` 在配置边界解析 `harnesses`，拒绝未知条目字段、非法 id、空命令与空映射。默认只有 `builtin`。外部 id 可自定，因此不能据 id 推断能力。组合根检查本地 profile 重名。旧的分散配置不迁移，启用方法见[客户端与 daemon](../features/clients-and-daemon.md)。
2. `drivers/acp/harnesses.rs` 将条目装配为 `AgentSpec` 和 `Connect`。前者描述模式、版本绑定、用量解释和 Work 能力，后者创建实现 `ConnectTo<Client>` 的对端。新增 CLI 时在装配处提供这两部分，路由和审批只读能力。需要记录或注入 MCP 时可以在连接交给客户端前包裹对端。
3. MiuMiu 直接创建 ACP v2 客户端。审批可能只带工具调用 id，必须先处理同一连接中更早到达的路径和类型。通知与请求因此共用一条有序队列。扩展 `fs/*`、`terminal/*` 或 `_` 开头的请求时，同步增加回调、能力声明和权限判定。`_meta` 只读取已知、可归属本次尝试的字段。
4. Codex 与 Claude 在启动时决定权限。Codex 需要 shell 授权并自行隔离，版本至少为 0.179.0。计划模式新建线程并限制 MCP 配置。Claude 复用本机登录，在计划和逐次审批下使用 `Ask`，其他档位只使用 `AcceptEdits`。其余三类通过 `NativeAcpBridge` 接入原生 v1 stdio，以 `Ask` 启动并在 v2 会话中选择模式。除 Codex 外的进程使用保护 daemon 数据的沙箱。所有进程只继承允许的变量。agent 没有请求权限的操作，宿主只能记录它报告的活动。
5. 外部尝试都在授权目录运行。去掉聊天审阅的固定检出和 Git 摘录后，交接传递获准共享的回答与效果记录。`review_evidence` 沿用来源可见性检查。Work 继续拥有 Git 基线与报告验证，只有 Codex 和 Claude 可以接手计划模式下的研究回合。

## 一次尝试的生命周期

- 路由按声明的能力、授权和预算筛选，再检查工作区和命令。配置与工作区修订一致才允许恢复。打开会话之前丢弃回放并取消请求，选项未确认就不发提示。
- 提示受理后才记 `Accepted`。收到 `Running` 之后的终态 `Idle` 才结束。按消息 id 合并草稿和完整回答，限制为 1 MiB。权限只答单次选项，缺少选项时取消。会话模式变宽立即写入待核对状态。
- 停止时先取消待答请求，发送取消通知，最多等待 10 秒，再关闭连接并等待对端清理。调用方丢弃尝试时，通道关闭仍能触发对端清理。启动前失败、只读失败、已取消和可能产生写入的未知结果分别处理。
- 所有 ACP 驱动都不声明重启后可观察。已保存的回答照常投影。未完成的计划按中断处理，可能写入的未决尝试保留租约，等待本人核对。恢复原生会话不证明上次尝试的结果。

## 验证

用内存中的 `BackendAgent` 测试受理与完成的区别、恢复回放、审批与路径顺序、模式变宽、超限、停止和丢弃。用临时可执行文件检查版本门槛、环境与替换后的重新探测。所有回归测试无需向在线模型发送提示。

- `tools/verify-architecture.sh core minimal research` 覆盖 harness 边界、工作区测试及精简装配。
- `mise exec -- nsh check && mise exec -- nsh test` 检查候选、模式和不可用原因的桌面展示。
- `cargo test --locked --offline -p miumiu-native --test desktop_locales` 与 `cargo check --locked --offline -p miumiu --features desktop --bins --tests` 检查文案和桌面宿主。
