# 桌面端与核心

NSH 桌面端独占一个核心子进程。两端通过匿名 Unix socketpair 通信，连接随进程创建，没有可供其他客户端连接的监听地址。模型、远程 MCP 与本体服务各自使用的出站 HTTP 保持独立。设计依据见[桌面端与核心架构决策](../research/2026-12-desktop-daemon-architecture.md)。

## 启动与所有权

1. `crates/miumiu-native/src/host/resolver.rs` 在应用包内只接受 `Contents/Helpers/miumiu`。解析符号链接后，目标须为包内可执行文件。包外优先使用 `MIUMIU_BIN`，仅调试构建可回退到仓库的 `target/debug/miumiu`、`target/release/miumiu`。
2. `crates/miumiu-client/src/rpc/spawn.rs` 创建 socketpair，只在子进程把连接端映射到 fd 3。核心的唯一入口是 `miumiu --rpc-fd <fd>`。`src/rpc/host.rs` 在 Tokio 启动前把描述符复制到带 CLOEXEC 的高位槽，关闭原槽，并将标准输入指向空设备。
3. 核心在数据目录上持有独占状态租约。握手核对协议版本和数据根。格式不兼容时进入 Recovery，确认重置后转入 Setup。缺少有效配置时进入 Setup。配置完成后，同一连接进入 Ready。只有 Ready 持有运行中的组合根。见 `src/rpc/phase.rs` 与 `src/composition/reset.rs`。

## 命令和订阅

`crates/miumiu-client/src/rpc/` 定义带长度前缀的 postcard 帧，每帧上限 16 MiB。请求按 ID 配对，订阅按流 ID 分发。流由消费端发放额度，控制回复优先写出。`src/rpc/server.rs` 管理连接与任务，`src/rpc/dispatch.rs` 分派设置、项目、布局、会话、审批和记忆命令。

`crates/miumiu-native/src/rpc.rs` 在 NSH 边界转换 JSON 视图和类型化错误。修订冲突携带 `Conflict` 与可用的当前修订号，调用方重新读取后再决定是否提交。会话与收件箱订阅检查游标连续性，出现缺口就重新请求快照。桥接队列有界，只有连续的草稿预览可以合并。关闭订阅不取消轮次。实现见两端的 `rpc/watch.rs`。

## 生命周期

`crates/miumiu-native/src/host.rs` 串行处理状态转换。首次请求把 Idle 转为 Spawning，同代调用者等待同一次握手。Running 记录当前阶段。重启先进入 Draining，回收子进程后再增加代号。旧代响应和订阅不能提交给新代，写入不会自动重放。只有重启交接窗口内的租约冲突可短暂退避一次。持续占用、其他启动失败和运行时崩溃都进入 Failed，由用户决定何时再试。

桌面端处于 `ready` 且任一会话（包括子会话）处于 `running` 或 `stopping` 时，`desktop/App.tsx` 通过 `crates/miumiu-native/src/power.rs` 持有一个 IOKit `PreventUserIdleSystemSleep` 断言。显示器仍可休眠，合盖仍可使系统睡眠。所有会话空闲、核心失败、开始退出或界面卸载时释放断言。桌面进程退出时，系统也会清理其断言。

`desktop/App.tsx` 每次挂载都注册退出请求并启用系统退出拦截。退出时停止订阅，调用 `shutdownCore()`，最后调用 `Application.quit()`。卸载只释放界面资源。核心收到 Shutdown、EOF、SIGINT 或 SIGTERM 后共用排空路径，独立线程默认在 10 秒后强制退出。监督器给正常退出 12 秒，超时关闭连接并向仍在运行的子进程发送 SIGKILL，总共最多等待 15 秒。见 `crates/miumiu-native/src/host/process.rs` 与 `tests/rpc_helper.rs`。
