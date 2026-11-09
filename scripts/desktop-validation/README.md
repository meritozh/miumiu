# 桌面验收：本地 daemon、协议与原生窗口

从仓库根运行。Python 驱动使用标准库，以临时模型服务代替外部供应商；所有产品状态、模型路由、上下文、执行回执均由实际 MiuMiu daemon 产生。

```sh
cargo build --locked --features desktop --bins
python3 scripts/desktop-validation/run.py --list
python3 scripts/desktop-validation/run.py
python3 scripts/desktop-validation/run.py s03_model_config
```

默认从本仓库的 `target/debug` 或 `target/release` 查找可执行文件；自定义构建目录时使用 `MIUMIU_BIN` 和 `MIUMIU_DESKTOP_BIN`。驱动分配两个 loopback 端口，在 `.runs/<时间>-<pid>/` 创建隔离的 HOME、数据根、工作目录与日志，通过真实 `POST /v1/setup` 指向本地 SSE fixture。daemon 子进程不继承模型密钥、用户配置或登录凭据。结束时只终止本次启动的进程。`result.json` 记录每项断言的运行结果、实际二进制摘要和 fixture 调用；默认保留失败样本。该目录包含隔离 daemon 的授权文件，整目录不纳入版本管理。

| 场景 | 核对的行为 |
| --- | --- |
| s01_send_cancel | 发送包含换行的中文原文、收到首批文本后中断、检查 daemon 的取消回执及持久会话终态。 |
| s02_sessions | 两个会话各自保存原文，列表包含两者，互不串线。 |
| s03_model_config | 修改聊天路由，核对重新读取的配置及下一次 fixture 收到的模型 ID。 |
| s04_states | 新会话、上游错误、半途断流后的再次请求，以及慢响应尚未结束时的会话状态。 |
| s05_long_scroll | 长回复的流式分块及持久化内容。滚动交互单独通过窗口验证。 |
| s06_details_data | 运行详情使用的后台任务、子代理、供应商和工具摘要。 |
| s07_context_memory | 记忆查询、当前 run 的工作上下文、跨会话访问拒绝，以及 MMDB 原文分页。 |
| s08_tools_catalog | 模型清单、真实工具调用 ID 与 daemon 中可查回的工具记录。 |

查看真实原生窗口时先运行：

```sh
python3 scripts/desktop-validation/start_persistent.py --slow-after-first
```

加上 `--slow-after-first` 时，首轮正常回复，后续回复每十秒产生一段，便于手动按下停止。脚本打印带唯一 bundle ID 的隔离 app 路径，在 macOS 用 `open -n <该路径>` 启动。应用从同一隔离数据根连接已启动的 daemon。检查会话搜索（⌘⇧F）、命令面板（⌘K）、各详情面板（⌘B）、长消息滚动、草稿切换、输入法候选确认、工作/通知页与 ⌘Q 的后台所有权。窗口退出后可再次从该路径重开；再在脚本终端按 Ctrl-C 收尾。窗口可见、协议通过和实际人工输入是不同的验收证据，按观测结果分别记录。
