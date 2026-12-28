# daemon 与客户端

`crates/miumiu-client/src/lib.rs` 定义 API 4 与 `x-miumiu-api-version`。`/v2` 是路由前缀。`src/daemon/auth.rs` 在健康探测中处理 nonce 与身份证明，对受保护路由验证本地 capability、版本及配置的 bearer。客户端实现见 `crates/miumiu-client/src/daemon.rs`、`crates/miumiu-client/src/connection.rs`。

| 操作 | HTTP 入口 | 服务端 |
| --- | --- | --- |
| 初始化、设置、模型目录 | `/v2/setup/status`、`/v2/bootstrap`、`/v2/settings` | `src/daemon/v2/control.rs` |
| 项目与桌面布局 | `/v2/projects`、`/v2/ui/layout` | `src/daemon/v2/projects.rs` |
| 会话、历史、输入与审批 | `/v2/sessions`、`/v2/sessions/{id}/history`、`/v2/sessions/{id}/input`、`/v2/gates/{id}` | `src/daemon/v2/sessions.rs` |
| 记忆与确认 | `/v2/memory`、`/v2/memory/{id}/confirm` | `src/daemon/v2/memory.rs` |
| SSE | `/v2/sessions/{id}/watch`、`/v2/inbox/watch` | `src/daemon/v2/streams.rs` |

内核未启动时只装配初始化路由。运行时，过期修订或审批冲突返回 409，权限拒绝返回 403。记忆和设置冲突携带当前修订，调用方应重新取值再决定。见 `src/daemon/v2/mod.rs`。

`crates/miumiu-client/src/stream.rs` 按消费速度拉取 SSE。会话流检查身份与连续性，无法续接时取新快照。收件箱重连主动刷新，覆盖 daemon 重启后设置修订变化。丢弃流会释放连接及退避计时器。CLI 见 `src/transport/cli/chat.rs`，桌面端经 `crates/miumiu-native/src/v2.rs` 接到 `desktop/WatchApp.tsx`。
