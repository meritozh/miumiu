# 会话与项目

用 `miumiu chat` 开始交互，或用 `miumiu chat --message "列出待办"` 发送一条消息。`miumiu session list` 列出会话，`miumiu chat --session <UUID>` 继续已有会话。CLI 向忙碌会话发送消息会被拒绝。命令定义和发送逻辑见 `src/transport/cli.rs`、`src/transport/cli/chat.rs`。

## 选择工作区

创建会话时，显式指定的工作区优先，其次是项目的工作区，最后使用应用默认值。项目 ID 还决定哪些项目记忆可见。项目的增删改见 `src/daemon/v2/projects.rs`，工作区与提示组装见 `src/composition/application/session.rs`，记忆范围见 `crates/miumiu-core/src/alignment.rs`。

## 从历史分叉

1. 用 `miumiu session show <UUID>` 查看条目，向前翻页可加 `--before <序号>`。
2. 选择已结束轮次的末尾条目，用 `miumiu session fork <UUID> --at <序号>` 保留截至该处的历史和原绑定。序号指条目位置，不是第几轮。
3. 用新会话 ID 继续。原会话仍可独立使用。需要更换绑定的客户端可在 `POST /v2/sessions` 同时传 `fork` 与 `options`，由内核重新冻结会话头。

实现见 `src/transport/cli.rs`、`src/daemon/v2/sessions.rs`、`src/kernel/history.rs` 和 `src/kernel/mod.rs`。

## 撤回、停止与清除

`withdraw` 撤回排队输入，`stop` 请求停止正在执行的轮次。已经发生的外部写入可能仍需在[收件箱](clients-and-daemon.md)核对。`miumiu session purge <UUID>` 先预览再确认，操作会影响有来源关系的记忆，独立分叉保留已复制的历史。详见 `src/daemon/v2/sessions.rs`、`src/kernel/tree/control.rs` 和 `crates/mmdb/src/store/purge.rs`。
