# 客户端与本地服务

用 `miumiu service status` 检查服务，`miumiu service start --foreground` 在前台运行，`miumiu service stop` 停止服务。macOS 使用 `miumiu desktop`。命令见 `src/transport/cli.rs`，桌面宿主与共享连接逻辑见 `src/transport/desktop/mod.rs`、`crates/miumiu-client/src/daemon.rs`。

## 处理收件箱

`miumiu inbox list` 显示待处理事项的 ID 与修订号。先核对会话和请求，再选择操作（`src/transport/cli.rs`、`src/kernel/tree/control.rs`）。

- 单次放行用 `miumiu inbox answer <gate> --revision <版本> accept`。拒绝用 `decline`，仅在愿意扩大授权时选 `accept-for-session`。
- 回答问题用 `miumiu inbox answer <gate> --revision <版本> --text "答复"`。版本冲突时先刷新。
- 写入结果未知时，先检查外部结果，再用 `miumiu inbox resolve <gate> applied --evidence "核对依据"`。也可按实情选择 `absent` 或 `abandoned-with-risk`。记忆提议另见[记忆复核](context-and-memory.md)。

## 接入本地服务

路径使用 `/v2`，客户端协议常量为 API 4。优先使用共享客户端完成身份校验和版本协商。首次配置通过 `/v2/setup/status` 和 `/v2/setup`，运行后从 `/v2/bootstrap` 取得初始视图。见 `crates/miumiu-client/src/lib.rs`、`src/daemon/auth.rs`、`src/daemon/v2/mod.rs`、`src/daemon/v2/control.rs`。

会话进度订阅 `GET /v2/sessions/{id}/watch`，全局待办订阅 `GET /v2/inbox/watch`。会话流断线后尝试按游标续接，收件箱重连时重新取快照。关闭订阅只停止接收更新，取消轮次要显式调用 `stop`。见 `src/daemon/v2/streams.rs`、`crates/miumiu-client/src/stream.rs` 与 `desktop/WatchApp.tsx`。

**重置会移走会话、项目、布局和记忆。** 仅在接受丢弃旧数据时停服后执行 `miumiu reset`。当前存储格式为 `mmdb-v9`，路径和重置逻辑见 `crates/plugin-config/src/paths.rs`、`src/composition/reset.rs`。
