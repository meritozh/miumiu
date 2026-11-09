# 插件运行时与桌面复验

产品沿用本地 `d4eca65` 的工作数据格式、执行租约和 gpui-kit 0.9。对照的远端提交为 `0bcbd01`（拆分插件并记录运行上下文）和 `e5337ae`（原生桌面与协议验收）。MMDB 使用 `9d9a57f`，Nucleus 使用 `3045f6c`。

生产 daemon 通过同一份有序清单取得插件工厂与挂载顺序。配置验证先于存储打开。图日志与工作拥有者在同一事务提交子图和格式版本。普通聊天通过受会话和来源检查的端点读取工作上下文。桌面的模型路由、上下文、记忆和工具面板消费 daemon 的数据。Custom Responses 从显式配置的服务地址发出请求。

工作区沿用本地的职责边界。文件读写共享 `plugin-workspace` 和路径约束，各工具保留自己的权限类别。存储接口跟随持有数据的模块。远端 `plugin-log` 仅登记日志消费者，还没有接入 `tracing` 事件。本地保留原有日志输出，模型派发记录由 `plugin-trace` 提供。各组件入口见[架构说明](../../../WIKI.md)。

## 验证结果

[测试记录](tests.json)按 Cargo 测试目标列出通过、失败、忽略数量和原始日志摘要。MiuMiu 标准桌面工作区 804 项通过、2 项忽略，minimal 和 research 的装配测试各 4 项通过。MMDB 工作区 344 项通过，Nucleus 工作区 43 项通过、2 项忽略，五个套件均为 0 失败。MMDB 的子进程测试只计入所属套件一次。

源码提交 `4b28c3c` 的 daemon 和桌面可执行文件已离线重建。daemon 与八个协议场景使用的文件、桌面与隔离 app 包内的文件均逐字节匹配。各场景使用本机模型服务，全部通过。[协议回执与二进制 SHA-256](protocol.json)

最终原生窗口已验证键盘发送、取消和退出。已核对持久回合、窗口进程和独立 daemon 的状态。早期构建上的界面观察和最终候选的覆盖范围见[原生窗口记录](native/README.md)。

## 复现

在同一父目录检出三个仓库。运行 `bash tools/verify-architecture.sh` 会先对照[源码与锁文件清单](composition.json)，再执行独立库测试、带桌面的工作区测试，以及 minimal 和 research 各自的启动回归。协议与窗口复验的二进制需要同时构建，可运行 `cargo build --locked --offline --features desktop --bins`。八个协议场景的临时数据根、夹具模型和启动方法见[桌面验收说明](../../../../scripts/desktop-validation/README.md)。

本机 MMDB 的 `target` 符号链接指向已清除的缓存。首次启动该套件时 Cargo 无法创建构建目录。实际复验通过 `CARGO_TARGET_DIR` 指向独立的临时目录，使用仓库指定的 Rust 1.97.1。

## 故障样本

整合中，daemon 的工具原文测试曾在第 8192 字节遇到 JSON 提前结束。该测试读取仓库的 Cargo.toml；新增插件后，完整工具回执超过了一页。用例已通过生产原文读取接口取回全部分页，再验证持久事件类型和成功状态。

Custom 路由的首次启动测试也曾失败。它只指定了模型，缺少 Custom Responses 必需的服务地址，该配置被拒绝。普通提供方、Custom 的显式配置及模型选择分别通过其真实入口检查。

另一次完整桌面测试中，`provider_navigation_and_rendering_offer_only_compiled_choices` 仍按内部路由名 `custom` 查找可见文本，而启动界面已经显示 `Custom Responses API`。修订后的用例按真实标签断言，并继续检查每个提供方只在对应功能已编译时出现。
