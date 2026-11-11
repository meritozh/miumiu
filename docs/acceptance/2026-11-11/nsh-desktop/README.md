# NSH 桌面验证

2026-11-11，macOS arm64，Rust 1.99.1，NSH 0.4.0。两个二进制都由默认 standard bundle 加 `desktop` 构建。普通聊天和工作使用独立数据根中的真实 daemon 与本地模型夹具。

## 最终构建

| 文件 | SHA-256 |
| --- | --- |
| 原生窗口验收用 app 内的 `miumiu-desktop` | `53c4b5cb9ddd97ba1fa44d5604d4fe14bb111c60f57cfbcd20665355d4bade6c` |
| 八个协议场景使用的 `miumiu` | `9e7dd4d6df2072057d0b57da22213bb4d38625e66d7d900482756b495ea6bd95` |

`python3 tools/composition-manifest.py` 可核对源码输入。验证结束时 MiuMiu 工作树基于 `05b8957`，310 个输入的 `inputs_sha256` 为 `bd288c1a61a2a50256b414191fef1333a5831e18f1a5ae58ab9ade6cd3b2a115`，包含本次未提交的源码及回归测试。MMDB 使用干净的 `9d9a57f`，Nucleus 使用干净的 `3045f6c`。

## 原生窗口

最终夹具运行编号为 `20261111-021747-27682`。

| 操作 | 观察 |
| --- | --- |
| 在聊天中粘贴两行中文，切到工作，再切回 | 工作页的 AppKit 辅助功能树中没有聊天输入框；返回后焦点在聊天输入框，两行文字仍在。按 Return 后，窗口显示回复。daemon 中该回合为 `completed`，原文保留换行。 |
| 按 ⌘K，再按 Esc | 命令面板出现，搜索框取得焦点，列表含命令和当前供应商模型；关闭后可切到工作。 |
| 用表单创建工作，再从详情确认取消 | 工作 `43d61149-7a7b-40d3-a636-db121e5d6383` 收到创建及取消回执。列表显示已取消，daemon 回读为版本 6、`ended_without_delivery`。 |
| 在通知列表单独标记已读 | 未读数从 1 变为 0，未读列表清空。 |
| 按 ⌘Q | 测试 app 退出。独立 daemon 仍返回健康状态，聊天和工作均可回读，随后关闭夹具。 |

早一版窗口的运行编号为 `20261111-015913-11277`，app 内可执行文件 SHA-256 为 `ccc3adfac519860a17426cd49280b56185701a0e98b93f3646f5c8317126c815`。在慢回复期间点击“停止”，daemon 保存了 `cancelled` 回合。该构建还观察到旧版本取消被 409 拒绝，以及切页后隐藏聊天输入框仍暴露在辅助功能树中。后者在最终构建完成上述复验。

## 自动验证

- `cargo test --locked --offline --workspace --features desktop` 共 810 项通过、2 项忽略、0 项失败。忽略项为需要显式数据根的历史兼容性辅助测试。NSH headless 用例覆盖首次配置到聊天、密钥掩码、重试期间的草稿、表单重开和延迟回包，以及通知已读范围。
- `python3 scripts/desktop-validation/run.py` 的 8 个协议场景全部通过，运行编号为 `20261111-021756-27800`。运行方式见[桌面夹具说明](../../../../scripts/desktop-validation/README.md)。
- minimal 装配的 4 项启动回归通过。其 Cargo 生产依赖树不包含 NSH，macOS 桌面生产依赖树包含原生 macOS 后端。
- 首轮工作区测试有一项首次配置用例超时。测试夹具当时只启动了 setup server，缺少保存后由生产客户端等待的 runtime bootstrap；改用完整隔离 daemon 后，最终套件通过。

原生中文输入验证使用粘贴。输入法候选确认、交付导出和 Linux、Windows 原生窗口本轮未实测。
