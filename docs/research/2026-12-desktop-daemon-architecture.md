# MiuMiu Desktop 的 daemon 进程架构：决策（2026-12-28）

macOS 上的 MiuMiu Desktop 随 App 交付同一个 `miumiu` 二进制作为独立子进程，由 App 启动、持有、停止；不把内核嵌进 GUI 进程，也不用自重执行、XPC 或 SMAppService。

- **Run：** `00bd437a37c1f7f38932f7fbb64f378e`，synthesize 节点（planner）初稿 + review 节点（[review.md](/Users/gaowanqiu/.t3/flow-runs/00bd437a37c1f7f38932f7fbb64f378e/review.md)）复核修订，2026-12-28。
- **输入：** [research-1.md](/Users/gaowanqiu/.t3/flow-runs/00bd437a37c1f7f38932f7fbb64f378e/research-1.md)（S1）、[research-2.md](/Users/gaowanqiu/.t3/flow-runs/00bd437a37c1f7f38932f7fbb64f378e/research-2.md)（S2）、[research-3.md](/Users/gaowanqiu/.t3/flow-runs/00bd437a37c1f7f38932f7fbb64f378e/research-3.md)（S3），以及 [CONTRIBUTING.md](../../CONTRIBUTING.md)、[AGENTS.md](../../AGENTS.md)。
- **席位：** 按 `~/.t3/flow-models.json` 中 `researcher.council = ["opus", "astra", "neon"]` 的顺序，S1 = Opus，S2 = Astra，S3 = Neon。
- **仓库：** MiuMiu `main` @ `872af387`，NSH `0.11.0 (02c8f4f)`。本节点只新增本文件，不改源码、配置或其他文档，没有运行 Cargo、NSH、打包、签名或公证。
- **性质：** 架构决策与实施计划，待 Owner 对 §0.3 的待定项表态后拆成提交。

## 如何读引用

| 标签 | 含义 |
| --- | --- |
| **[R]** | 综合者在本节点重新读过所引行或重新运行过命令。 |
| **[S1] / [S2] / [S3]** | 由该席位报告，综合者未复核。多个标签表示多席一致。 |
| **【实测·Sx】** | 该席位在本机运行并观察到的结果。 |
| **[INF]** | 推断。 |
| **[U]** | 无人验证。 |

文中新出现的类型、标志、方法名都是**提议**，不是现有符号。现有符号都带 `path:line`（按 `872af387`）。

---

## 0. 决定与输入

### 0.1 决定

1. **进程形状：随包独立子进程（方案 A）。** Desktop 在 `MiuMiu.app/Contents/Helpers/miumiu` 携带与 CLI 同一提交构建的 `miumiu`，以 `service start --foreground --exit-on-stdin-eof` 启动它。API 4、HTTP/SSE、能力证明、`state_lease` 一律不变。
2. **生命周期绑定：stdin 生命线。** App 独占管道写端（close-on-exec）。daemon 读到 EOF 后走与 SIGTERM 相同的取消路径，所以 Cmd+Q、App 崩溃、`engine_thread_lost`、SIGKILL 都会触发有序停机。
3. **正常退出：先停服再退出。** TSX 根在 `quitRequest` 里调用监督器的停机，等待子进程退出，再调 `Application.quit()`。生命线只是崩溃路径和兜底。
4. **所有权：谁创建谁停止。** Desktop 只停止、重启自己 spawn 的 daemon（`Owned`）；遇到 CLI 已启动的 daemon 就以 `Attached` 连接并明确标出，退出时只断开。
5. **退役旧宿主。** 删除 `src/bin/miumiu-desktop.rs`、`src/transport/desktop/`、根包 `desktop` feature 与 `miumiu desktop` 子命令。
6. **打包走 apple-ship。** helper 由 `apple-ship.toml` 的 `pre_build` 构建、嵌入、由内向外签名，不另写发布脚本。

### 0.2 固定输入

- **Owner 偏好：** daemon 归 App 所有：随 Desktop 启动，随 Desktop 退出；默认没有后台常驻或登录启动。
- **工作区约定**（`~/Develop/CLAUDE.md`）：
  - 应用用 NSH 构建，由 apple-ship 管理签名、构建与分发；
  - 不手工维护零散的签名或发布脚本；
  - 工具版本与项目锁定版本不一致时先问 Owner。
- **项目状态 `startup`：** 可以破坏兼容，数据可重置。
- **现有不变量：** MMDB 单写者；CLI 与 Desktop 共用 `miumiu-client`（AGENTS.md Layout）。

### 0.3 待定（Owner 决定前按默认执行）

| # | 问题 | 默认 | 备选 |
| --- | --- | --- | --- |
| Q1 | helper 位置 | 先给 apple-ship 加 `Contents/Helpers` 目标，再落 `Contents/Helpers/miumiu` | 先用 apple-ship 现有 `[assets]` 落 `Contents/Resources/bin/miumiu`，之后再迁（S1） |
| Q2 | Cmd+Q 时 owned daemon 有在途回合或 CLI 流 | 不询问，直接停机（回合取消，状态持久） | 有运行中回合时弹确认（S1 Q7、S2） |
| Q3 | 启动时已有 CLI 启动的 daemon | 自动 `Attached`，界面常驻标注「外部服务，退出不会停止」 | 弹窗让用户选只连接或由原所有者停服（S2） |
| Q4 | owned daemon 意外退出 | 不自动重启，显示退出原因、日志路径和「重启服务」按钮 | 退避自动重启，加崩溃循环保护（S1） |
| Q5 | `miumiu desktop` 子命令 | 删除 | 改成 `open -b <bundle id>` 的薄启动器（S1、S2） |
| Q6 | 「安装命令行工具」（把 `/usr/local/bin/miumiu` 链到 helper） | 不在本次范围 | 后续做，对齐 Ollama 做法（S1、S3） |

---

## 1. 第一性原理

### 1.1 隐含前提

| 前提 | 实际 |
| --- | --- |
| 「进程隔离」意味着 UI 与 daemon 互不连带死亡 | App 所有时，UI 死亡**必须**带走 daemon。隔离只在一个方向保活：内核崩溃时 UI 仍在。另一方向换来的是**有序**停机，而不是被一起杀掉（S1、S3）。 |
| 嵌入能减少复杂度 | CLI 仍要连到持有租约的那个进程，嵌入版因此要保留 HTTP 服务，再加第二个内核宿主和访客模式（S1、S2、S3）。 |
| 打包后的 App 已带 daemon | 不成立。已安装的 `/Applications/MiuMiu.app` 只有 `Contents/MacOS/MiuMiu` 与 `Resources/nsh`，可执行文件里烤进了仓库路径（【实测·S1】）。 |
| daemon 已归 App 所有 | 不成立。spawn 的 daemon 调用 `setsid()`、stdin 接 `/dev/null`（`crates/miumiu-client/src/daemon.rs:62-98` [R]），没有任何东西把它绑到 App；`LocalDaemonHost` 只缓存 `Client`（`crates/miumiu-native/src/host.rs:8-54` [S1][S2][S3]）。 |
| helper 可以放 `Contents/MacOS/miumiu` | 不成立。默认 APFS 不区分大小写，`miumiu` 与 NSH 生成的 `MiuMiu` 是同一个文件：`stat -f '%i %N' Cargo.toml cargo.TOML` 两行 inode 相同 [R]，S1 也在已安装 App 上验证过 `canonicalize`（【实测·S1】）。 |
| NSH 允许在退出时做任意耗时的清理 | `quit` 监听器总共只有 `QUIT_TIMEOUT = 200 ms`（`nsh-core-0.11.0/src/element/quit.rs:29` [R]）；可以延迟的是 `quitRequest`（`desktop/.nsh/types/nsh/desktop.d.ts:606-646` [R]）。 |

### 1.2 不可约约束

- **C1 单写者。** `run_daemon_loop` 第一步取 `reset::state_lease`（`src/daemon/loop.rs:13` [R]），它对 `.mmdb-store-lease-*.lock` 做 `try_lock`，第二个持有者拿到 `Busy`（`crates/mmdb/src/store_format.rs:171-210` [S1][S2][S3]）。PID、端口、`/health` 都不裁决写权。
- **C2 CLI 经 loopback 到达写者。** `Client` 用 nonce 与绑定能力文件、API 版本、数据根的 BLAKE3 证明确认 daemon 身份（`crates/miumiu-client/src/connection.rs:75-189`、`daemon.rs:24-56` [S1][S2]）。证明**不**绑定 PID、可执行文件或启动者（S2）。
- **C3 两端都能启动 daemon。** 连接失败且 PID 文件里没有存活进程时才 spawn（`connection.rs:104` [R]），之后最多等 45 s（S1）。
- **C4 停机需要秒级预算。** `run_foreground` 把 SIGINT/SIGTERM 汇入一个 `CancellationToken`（`src/daemon/service.rs:14-27` [R]）；CLI 等 `DAEMON_STOP_TIMEOUT = 25 s` 后发 SIGKILL（`service.rs:10-11` [R]、`:102-165` [S1][S2]）。`shutdown_shared` 等任务、关内核、断 MCP（`src/composition/application.rs:206-225` [S1][S2]）。
- **C5 NSH 拥有 `main`。** 生成的 `.nsh/rust/macos-app/main.rs:3-9` 直接调用 `nsh_macos_app::main()`（S1、S2、S3）。`quitMode: "platform"` 下关最后一个窗口时 App 留在 Dock（S1、S2）。
- **C6 内核的子进程各自成组。** shell 工具用 `process_group(0)` 加 `kill_on_drop`（`src/tools/process.rs:200-204`），ACP（`acp-core/src/process.rs:234-236`）与 rmcp 3.17 的 stdio MCP 也各建进程组（S1、S2、S3）。`kill_on_drop` 只在 `Drop` 时生效，进程被杀时不会运行。
- **C7 PID 文件写的是宿主自身。** `run_daemon_loop` 把 `std::process::id()` 写进 `run/miumiu.pid`（`src/daemon/loop.rs:20-23` [R]），`miumiu service stop` 按它发 TERM 再发 KILL（S1、S3）。
- **C8 分层规则。** `tools/verify-architecture.sh:39-40` 禁止 `miumiu-native` 依赖 `miumiu` [R]。

### 1.3 从空白推导

一个数据根只允许一个写者，又有两种客户端（GUI 与终端），所以写者必须是可经网络端点到达的单一服务。宿主框架拥有 `main` 并把退出清理限在 200 ms，所以写者不应住在宿主进程里。App 所有的生命周期要求写者能在父进程消失时自行察觉，macOS 没有 `PR_SET_PDEATHSIG`，管道 EOF 是最直接的事件。结论：**一个写者进程，一份协议，两种启动者，一条由父进程持有的生命线。** 方案 A 就是这个形状，现有系统缺的只是生命线、监督器、打包和一条干净的解析路径。

---

## 2. 现状缺陷

- **D1 打包产物不自洽。** 解析顺序（`crates/miumiu-native/src/host.rs:57-160` [R]）：
  1. `MIUMIU_BIN`；
  2. 当前可执行文件同目录的 `miumiu`，以及 `Contents/Resources/miumiu`；
  3. 编译期 `CARGO_MANIFEST_DIR` 推出的仓库 `target/{release,debug}/{miumiu,miumiu-desktop}`，取 mtime 最新的一个；
  4. `PATH`、`~/.cargo/bin`、Homebrew。

  所以 release App 在本机跑的是最新的开发构建，在别的机器上取决于 launchd 的 `PATH`（S1 [INF]）。
- **D2 版本漂移真实存在。** 已安装 App 里仍有 v1 时期的绑定字符串，而仓库已是 API 4（【实测·S1】）。
- **D3 Desktop 启动的 daemon 会在 Cmd+Q 后继续运行**（S1、S2、S3 [INF]，未观察）。Apple 要求 App 退出时终止后台处理，并在 Dock 标示不这样做的 App（S1 抓取 Apple 文档）。
- **D4 `restart_required` 走到死胡同。** `save_profile` 总是返回 `true`（`src/daemon/v2/control.rs:249-251` [R]），`update_settings` 在工作区变化或重载失败时返回 `true`（`control.rs:150` [R]）。Desktop 只显示横幅（`desktop/src/components/SettingsView.tsx:107` [S1][S2][S3]），native 模块没有重启方法。
- **D5 两套桌面宿主。** 旧宿主 `src/bin/miumiu-desktop.rs` 加 `src/transport/desktop/` 在运行时从编译期路径 bundle TSX，绕过 `nsh.json` 与 NSH updater，并把 5 个 `nsh-*` crate 与 `miumiu-native` 拉进根包（`Cargo.toml:34-40` [R]）。

---

## 3. 方案

方案名由本文定义（S1 与 S3 对「3a」的编号相反）。

### A · App 所有的随包 helper（选定）

- **机制：** 见 §0.1 与 §6。
- **得到：**
  - C1–C3 原样满足；
  - 一条停机路径覆盖正常退出与各种死亡；
  - 停机预算不受 NSH 200 ms 约束；
  - 内核致命停机时 UI 仍在，可以诊断、重启；
  - helper 与 App 同一包，updater 一起替换（S1、S2、S3）。
- **代价：** 多一个要签名的 Mach-O；需要监督器状态机；Owned 模式下 Cmd+Q 会打断挂在上面的 CLI；helper 位置需要 apple-ship 配合（§8）。
- **何时正确：** 有第二个客户端、UI 框架拥有 `main` 和退出窗口、内核派生子进程。MiuMiu 当前三条都满足。

### B · 单二进制自重执行（Chromium `--type=` / 旧 `miumiu-desktop`）

- **机制：** App 可执行文件以 `service start` 参数重执行自身。`src/bin/miumiu-desktop.rs:6-30` 今天就这么做（S1、S2）。
- **得到：** 只有一个 Mach-O，版本必然一致。
- **代价：**
  - NSH 生成的 `main` 没有预分派钩子（C5）。要么在 `miumiu-native` 里放 pre-main 构造器并把整个内核链进 native，违反 C8；要么放弃 `nsh package`、NSH updater 与 apple-ship 的 NSH 流程，自管宿主。
  - CLI 仍需要 PATH 上的 `miumiu`。
- **何时正确：** MiuMiu 自己拥有入口，或 NSH 提供受支持的预分派入口，且合并制品的收益经过测量。

### C1 · 进程内 loopback 服务（S3 认为的最强次选）

- **机制：** 把 `run_daemon_loop` 抽成库，`miumiu-native` 在自己的 runtime 上运行它，UI 和 CLI 都走 HTTP。
- **得到：** 不用额外打包；进程内不可能留下孤儿 daemon；CLI 照常。
- **代价：**
  1. PID 文件写的是 App 的 PID（C7），`miumiu service stop` 会 SIGTERM/SIGKILL 整个 App，必须重做停止协议。
  2. 正常退出只有 200 ms 加 `run_app` 返回后进程结束（C5），排空需要秒级（C4）；崩溃时直接丢掉内核，ACP/MCP/shell 进程组成为孤儿（C6）。
  3. 内核致命错误要在进程内重建 `Composition`，`Arc::try_unwrap` 失败就只能重启整个 App（S3）。
  4. 违反 C8；NSH 在 `.nsh/rust/` 第二个工作区重新编译整个后端（S3：约 789 个包）。
- **何时正确：** 可以接受共享崩溃域、有单进程部署硬约束，并能证明关闭与重启不留任务、视图或写者（S2）。

### C2 · 进程内直接 Rust 调用

- **机制：** native 直接调用 `Composition`，不走 HTTP。
- **代价：** Desktop 打开时 CLI 拿到 `Busy`（C1），除非同时保留 HTTP，那就成了 API 4 之外的第二套命令面，绕开版本、修订、权限、重连语义（S1、S2、S3）。
- **何时正确：** 不再有并发 CLI，或测出 IPC 瓶颈且愿意证明两个适配器语义等价。

### D · App 内嵌 XPC Service

- **机制：** `Contents/XPCServices/*.xpc`，launchd 按客户端管理。
- **代价：**
  - 只对宿主 App 可见（`man xpcservice.plist`【实测·S1】；Apple 文档 [S3]），CLI 连不上，所以仍要 HTTP，等于两套控制通道。
  - launchd 会在空闲时 SIGKILL 服务（S1），与独占租约和有序排空冲突。
  - NSH 与 apple-ship 都不支持 `.xpc`（S1、S3）。
- **何时正确：** 有明确的最小权限隔离和短事务边界，且解决了 CLI 的发现问题。

### E · SMAppService LaunchAgent

- **机制：** 由系统按登录项管理的长期服务。
- **代价：** 按设计活过 App，需要用户在「登录项」里批准，与 Owner 的 App 所有偏好相反（S1、S2、S3）。
- **何时正确：** 将来要做用户单独开启的「登录时在后台运行」。A 的 helper 可以直接作为它的 `BundleProgram`，协议不变（S1 [INF]）。

---

## 4. 决策矩阵

| 维度 | A 随包 helper | B 自重执行 | C1 进程内 HTTP | C2 进程内直调 | D XPC | E SMAppService |
| --- | --- | --- | --- | --- | --- | --- |
| C1/C2 CLI 能到达唯一写者 | ✅ 不变 | ✅ | ✅ | ❌ Busy，或成为第二套命令面 | ❌ 私有，需另开 HTTP | ✅ |
| 随 App 停止 | ✅ 生命线 | ✅ 生命线 | ✅ 天然 | ✅ | ✅ | ❌ |
| 正常退出能有序排空 | ✅ `quitRequest` + 独立预算 | ✅ | ❌ 200 ms | ❌ 200 ms | ❌ 空闲 SIGKILL | ✅ |
| App 崩溃/SIGKILL 后有序收尾 | ✅ EOF 触发排空 | ✅ | ❌ 内核随之消失 | ❌ | ⚠️ | n/a |
| 内核崩溃时 UI 存活并可重启 | ✅ 监督器 | ✅ | ❌ | ❌ | ✅ | ⚠️ |
| `service stop` 不会杀 App | ✅ | ✅ | ❌ 需重做 | ❌ | ✅ | ✅ |
| 保留 NSH 标准 runner 与 updater | ✅ | ❌ | ✅ | ✅ | ⚠️ 无工具 | ⚠️ |
| 分层（native 不依赖 `miumiu`，C8） | ✅ | ❌ | ❌ | ❌ | ✅ | ✅ |
| `nsh test` 的假 daemon 边界仍有效 | ✅ | ✅ | ⚠️ | ❌ | ⚠️ | ✅ |
| 打包成本 | 中：apple-ship `pre_build` + 嵌入 + 签名 | 高：自管宿主 | 低 | 低 | 高 | 中 |

C1 唯一的明显优势是打包成本低。apple-ship 已经提供 `pre_build` 钩子（`~/Develop/apple-ship/src/manifest.rs:90-94` [R]）、嵌入资源、嵌套 Mach-O 由内向外签名与 `codesign --verify --deep`（`src/bundle.rs:812-841` [R]），所以 A 的打包差距收窄到一个目标目录（§8）。C1 的另外几项缺陷都要改协议或接受崩溃耦合。

---

## 5. 三席分歧与裁决

三席都选了方向 A、同一二进制、API 4 不变、stdin 生命线、Owned/Attached 两种模式和删除旧宿主。分歧如下。

### 5.1 helper 放哪

- **S1：** 现在用 apple-ship `[assets]` 放 `Contents/Resources/bin/miumiu`，以后迁到 `Contents/Helpers/`。
- **S2：** `Contents/Helpers/miumiu`，拒绝放 Resources，也拒绝放 MacOS（大小写冲突）。
- **S3：** `Contents/MacOS/miumiu`，并称 Helpers 主要用于 `.app` 型 helper，可能触发 `-67028`。
- **裁决：`Contents/Helpers/miumiu`。**
  - S3 的位置在本机**不可能存在**（§1.1）。S3 的解析步骤「同目录 `<exe_dir>/miumiu`」在 bundle 里会解析回 `MiuMiu`，今天靠 canonical 比较才避免自启动（`host.rs:99-108` [R]）。
  - Apple 的布局表把「helper app、helper tool」都放在 `Contents/MacOS/` 或 `Contents/Helpers/`（S1 抓取，S2 引用）。S3 关于 `-67028` 和「Resources 必然公证失败」的说法没有来源，本文不采信；Ollama 实际把 helper 放在 Resources 也能分发（S1、S2）。
  - apple-ship 的 `[assets]` 固定落在 `Contents/Resources`（`assets.rs:32-35` [R]），`normalize_asset_dest` 拒绝 `..`（`manifest.rs:432-450` [R]），所以 Helpers 需要改 apple-ship（Owner 自己的仓库）。
  - 若 Owner 不想先改 apple-ship，就走 S1 的过渡路径（Q1 备选）。解析器只接受一个 bundle 内路径，换位置只改一行。

### 5.2 正常退出由谁驱动

- **S1：** 不需要退出钩子。进程退出关闭写端，daemon 在 App 退出后自行排空，内部上限 10 s。
- **S2、S3：** 在 `quitRequest` 里先停服、等待并回收，再 `Application.quit()`。
- **裁决：S2/S3 为主路径，S1 的生命线为兜底。** 理由：
  1. App 退出后还有进程在排空，正是 Apple 要标示的后台残留（S1 自己也把这列为 [U] 风险）。
  2. 更新与重启要求旧 daemon 在新 App 启动**之前**释放租约，否则新 App 会连上即将退出的旧代并把它当成 `Attached`（§7.2 更新行）。
  3. 只有在退出前停服，Q2 的确认才有地方放。
- **API 依据：** `Application.on("quitRequest", …)`、`setQuitRequestOptions({ system: true })` 覆盖登出/关机，批准时显式 `Application.quit()`，系统请求 110 s 未答复自动取消（`desktop/.nsh/types/nsh/desktop.d.ts:606-646` [R]）。`quitRequest` 监听器返回的 Promise 不被等待，但只要有监听器，Cmd+Q 就不再直接退出，由 App 在停服完成后调用 `quit()`；被等待的只有 `quit` 监听器，总共 200 ms。S3 写的 `Application.onQuitRequest({...})` 在 0.11.0 类型里不存在。
- **退出契约：**
  - `shutdownDaemon()` 在 Rust 里自带上限（§7.3 的 15 s），不依赖 JS 计时；
  - 处理器在 `finally` 里调用 `Application.quit()`，停服失败也照样退出，残留由生命线收尾；
  - 重复按 Cmd+Q 加入正在进行的停机，不另起一次。
- **绕过 `quitRequest` 的路径：** App 内部主动调用的 `quit()`、`restart()` 与显式更新安装（`installAndRestart()` / `installOnQuit()`）都不经过 `quitRequest`，必须先调用同一个 `shutdownDaemon()`。注意 NSH 内置的 `promptForUpdate()`（`desktop/.nsh/types/nsh/updater.d.ts:142` [R]）会直接从原生对话框触发安装与重启，不提供 JS 预安装钩子，因此更新应由自绘 UI 显式编排（或在未来启用 `promptForUpdate()` 时允许新 App 的 `Probing` 等待旧代排空，见 §7.2）。
- **JS 引擎卡死时：** Cmd+Q 不会有任何反应，因为监听器存在就取消了默认终止。只有 Force Quit 能结束 App，之后由生命线收尾（§11.1）。

### 5.3 已有 CLI daemon 时怎么办

- **S1、S3：** 自动以访客身份连接，并加以说明。
- **S2：** 默认进入 `Existing`，由用户选只连接或由原所有者停服，不静默附着。
- **裁决：默认自动 `Attached`，界面常驻标注（Q3）。** 用户先手动启动 CLI daemon 本身就是意图；连接不改变它的生命周期，S2 担心的「悄悄接管」由常驻标注和「不停止、不重启」规则排除。S2 的弹窗方案留作备选。

### 5.4 `miumiu service stop` 作用于 Owned daemon

- **S1、S3：** 允许。daemon 以 0 退出，监督器识别为外部停止，不自动重启，提供「启动」。
- **S2：** 受管实例拒绝外部 stop；PID 文件降为诊断；状态查询返回所有者种类与代次，停服请求携带代次，可能需要升协议版本。
- **裁决：允许（S1、S3）。** 同一用户本来就有权停自己的服务；S2 的方案要改 wire 和 PID 语义，换来的只是防止用户停掉自己的进程。只保留 S2 的一点：监督器停止或发信号只依据自己持有的 `Child` 句柄，绝不依据 PID 文件。若以后出现「误停」的真实问题再按 S2 加代次。

### 5.5 daemon 意外退出

- **S1：** 退避自动重启，例如 60 s 内 3 次就进入 `Failed`。
- **S2：** 不自动重启；致命存储错误给稳定的退出分类，等待用户操作。
- **S3：** 重启（未细化）。
- **裁决：不自动重启（S2，Q4）。** 致命存储错误多半在下次启动时重现，自动重启只会循环；按「Errors stop where someone can act」，UI 显示退出码、日志路径与「重启服务」。`loop.rs:104-177` 的测试已固定「重新启动能读回持久状态」（S1、S2），手动重启是安全的。

### 5.6 Owned spawn 是否保留 `setsid`

- **S1：** 保留。绑定来自生命线，而不是会话；独立会话还能让 dev 终端的 Ctrl+C 不直接打到 daemon。
- **S2：** 去掉，可单建进程组。
- **S3：** 必须去掉，因为 `setsid` 让子进程「活过父进程」。
- **裁决：保留独立会话（S1）。** S3 的理由不成立：父进程退出时子进程被收养，本来就不会被杀，会话与此无关（S1 引 `_exit(2)`）。保留它还能让两种生命期共用一个 spawn 函数，只在 stdin 与一个标志上不同。监督器只向自己的子 PID 发信号，从不向组广播。TCC「responsible process」是否受会话影响未验证 [U]。

### 5.7 预算数字

S1 给 10 s，S2 给 20 + 5 s，S3 给 8 s / 15 s，都没有测过。本文取 §7.3 的一组初值，全部标为待测，由实施阶段按实测调整。

### 5.8 父死的第二信号

- **S1：** 拒绝 kqueue `NOTE_EXIT`，因为与 EOF 重复，且有 ESRCH 竞态。
- **S2、S3：** 列为可选补强。
- **裁决：首版不加。** S2 的实验表明 EOF 能覆盖「注册前父进程已死」的时序（【实测·S2】）。

### 5.9 发布工具

- **S2：** 自行组装：`nsh package` 不签名，复制 helper，再签名、公证、打更新归档。
- **S3：** 约 80 行的 `tools/package-macos.sh`。
- **S1：** 用 apple-ship。
- **裁决：apple-ship（S1）。** 工作区约定禁止零散发布脚本（§0.2）。S2、S3 列出的步骤（由内向外签名、`--verify --deep --strict`、公证、装订后重打更新归档）apple-ship 已经覆盖（`bundle.rs:812-893` [R]），缺的只有 Helpers 目标。

### 5.10 发布版的解析回退

- **S3：** 保留 `PATH`、`~/.cargo/bin`、Homebrew 回退。
- **S1、S2：** bundle 模式只接受包内固定路径。
- **裁决：S1/S2。** 回退正是 D1、D2 的成因。

### 5.11 「JIT 权限隔离」论据

- **S3：** 分进程让 daemon 不必带 QuickJS 的 JIT 权限。
- **S1：** QuickJS 是解释器。
- **复核：** `codesign -d --entitlements - /Applications/MiuMiu.app` 输出空字典 [R]，但 `.nsh/rust/Cargo.lock` 确实含 `quickjs-jit` [R]。是否需要 `allow-jit` 未验证 [U]。这条只算附带收益，不参与决策。

### 5.12 先例里的事实冲突

- **Tauri：** S3 说 sidecar 有父死保护；S1 引用重新打开的孤儿 sidecar issue，S2 说打包声明本身不提供父死清理。本文按 S1/S2：Tauri 证明「只靠父端清理会在崩溃时泄漏」。
- **Ollama 的 helper 位置：** S3 断言放 Resources 不合规，S1、S2 指出 Ollama 实际就放在 Resources。

### 5.13 Attached 的 daemon 退出后是否自动拉起 Owned

- **S1：** 连接断开后重新探测，若 `Absent` 则 spawn 自己的 helper，转为 `Owned`。
- **S2：** 已验证的 daemon 后来拒绝连接时，只能重探或报告已停止，绝不在后台静默 spawn（`research-2.md`）。
- **裁决：不自动 spawn（S2）。** 否则用户在终端执行 `miumiu service stop && miumiu reset` 时，开着的 Desktop 会立刻重新 spawn 并抢走 `state_lease`，导致 `retire_state` 报 `state is in use`（`src/composition/reset.rs:42-44,52` [R]），也与 `Owned` 被外部停止后进入 `StoppedExternally` 的规则自相矛盾。确认 `Absent` 后统一进入 `StoppedExternally`，由用户点击「启动」再切回 `Owned`。

---

## 6. 目标架构

### 6.1 Bundle 布局

```text
MiuMiu.app/Contents/
  Info.plist                 CFBundleExecutable = MiuMiu（NSH 生成）
  MacOS/MiuMiu               NSH runner：AppKit + QuickJS + miumiu-native（最后签名）
  Helpers/miumiu             与 CLI 同一提交的 miumiu，release，无 desktop feature
                             Hardened Runtime + secure timestamp，无 entitlements（先签名）
  Resources/nsh/             bundle.nshc、assets（不放可执行文件）
```

### 6.2 进程拓扑

```text
MiuMiu (GUI 进程)
  └─ miumiu-native::LocalDaemonHost（监督器，唯一 owner）
        │ spawn: Helpers/miumiu service start --foreground --exit-on-stdin-eof
        │        env MIUMIU_DAEMON_DATA_ROOT=<Desktop 解析出的根>，独立会话
        │ 持有: Child 句柄 + stdin 写端（CLOEXEC），代次 g
        ▼
miumiu daemon（helper 进程）── state_lease → setup 或 Composition → Kernel → Committer → MMDB v9
        ▲  127.0.0.1:<port> API 4（HTTP + SSE）       └─ MCP / ACP / shell，各自进程组
        │
外部 CLI（miumiu chat / inbox / memory / service）── 同一 miumiu-client
```

### 6.3 领域模型

- **Daemon 生命期**（提议 `DaemonLifetime`，`miumiu-client`）：
  - `Detached`：CLI 启动，stdin 接 `/dev/null`，活到 `service stop`；
  - `Owned`：父进程启动，stdin 接生命线，活到 EOF。
  - 两者都 `setsid`，只差 stdin 与 `--exit-on-stdin-eof`。spawn 参数、环境变量、日志路径仍只有 `daemon.rs` 一处。
- **连接关系**（Desktop 视角）：
  - `Owned`：本代 spawn 的 `Child` 仍存活，且握手得到的 `Health.pid`（`crates/miumiu-client/src/wire.rs:16` [R]）等于 `Child::id()`；
  - `Attached`：其余所有经过验证的 daemon。
  - PID 只用于相关性检查，停止权限只来自 spawn 句柄与私有管道（S2）。
- **代次 g：** 每次 spawn 加一。迟到的旧代响应与订阅一律丢弃（S2）。

### 6.4 模块职责与接口

| 模块 | 持有的事实 | 接口与契约（提议） |
| --- | --- | --- |
| `crates/miumiu-client/src/daemon.rs`、`connection.rs` | spawn 契约；身份验证 | 连接与启动拆成两件事：`probe(paths)` 返回 `Ready{client, pid}`、`Absent`（连接被拒且无存活 PID）、`Starting/Draining`（PID 存活但不可连或 503），身份/版本/鉴权错误一律报错，不 spawn。`spawn(paths, exe, DaemonLifetime)` 在 `Owned` 时返回 `OwnedDaemon { child, lifeline: ChildStdin }`。CLI 的 `connect_or_start` 内部组合二者，行为不变。客户端不按调用者名字分支。 |
| `src/daemon/service.rs::run_foreground`、`src/daemon/loop.rs`，标志定义在 `src/transport/cli.rs:184` 附近，分派在 `src/main.rs:181` | 停机触发源、租约与 PID 清理 | `--exit-on-stdin-eof`（显式标志，不从「stdin 是管道」推断）。打开后：将继承来的 fd 0 经 `F_DUPFD_CLOEXEC` 复制到独立的高位私有 fd，并把 fd 0 重定向到 `/dev/null`（避免以后有子进程继承 stdin 时踩到被关闭的 fd 0）；独立 OS 线程阻塞读该私有 fd，读到 EOF 或出错就 `shutdown.cancel()`，与 INT/TERM 同一路径；同一线程在取消后启动单调计时的看门狗，超时前先调用 `try_remove_pid_file_if_matches` 再 `process::exit` 并写日志（S2：不依赖可能卡住的 tokio runtime）。同时：`run_daemon_loop` 为 `state_lease` 的 `Busy` 竞争返回稳定、可区分的退出码（区别于配置错误、旧格式拒绝或 bind 失败）；一旦拿到独占 `state_lease`（`loop.rs:13` [R]），直接原子覆写过期的 `run/miumiu.pid`，不再因 PID 复用（`is_pid_alive` 将 `EPERM` 视为存活，`daemon.rs:226-237` [R]）而误判退出。`CancellationToken` 往下的内容不变。 |
| `crates/miumiu-native/src/host.rs` | Desktop 与 daemon 的关系 | 用串行处理的状态机替换 `OnceCell<Client>`（§7.1）。一个任务负责启动、重启、停机与子进程退出事件，并发请求合并成同一个 future，调用方的 future 被取消也不会丢失已 spawn 的进程（S2）。在 `SIGKILL` 并回收自己的 `Child` 后，调用 `try_remove_pid_file_if_matches` 清理可能残留的 PID 文件。解析器分两种模式，见 §8.3。 |
| `crates/miumiu-native/src/lib.rs`（`MiuMiuNative`） | TSX 可见的面 | `daemonStatus()` / `watchDaemon(cb)` 返回 `{ ownership: "owned" \| "attached" \| "none", phase, reason?, logPath? }`；`restartDaemon()` 只在 Owned 有效；`shutdownDaemon()` 幂等，Owned 时停服并回收，Attached 时只断开。TSX 不接触 PID、路径、信号或令牌。 |
| `desktop/App.tsx`、`SettingsView.tsx`、`locales/{en,zh}.yml` | 退出意图与展示 | 根组件注册 `quitRequest` 并调用 `setQuitRequestOptions({ system: true })`（热重载重建根组件时两者都需重新注册，因为替换 App 会恢复默认 quit 选项并取消未决请求，`desktop/.nsh/types/nsh/desktop.d.ts:636` [R]）；`cleanup` 只释放 UI 资源（热重载不能停 daemon，S3）。`restartRequired` 在 Owned 时变成「重启服务」按钮，在 Attached 时变成说明。新增文案中英同改。 |
| `apple-ship.toml`（新增）+ apple-ship | 制品组装 | `pre_build_macos` 构建 `miumiu`，嵌入 helper 并签名，见 §8。 |

**错误语义：**

- 身份不符（不同根、旧版本 `Error::Version`）：进入 `Failed`，显示根、端口、对方 PID 和 `miumiu service stop` 提示，不带凭证（S2）。不 spawn，不 kill。
- helper 缺失、不可执行或路径逃出 bundle：报「安装已损坏」，不回退。
- spawn 后在预算内握手失败：回收自己的 `Child`，显示 `daemon.log` 路径。

---

## 7. 生命周期

### 7.1 监督器状态机

```text
Idle ──launch──▶ Probing
Probing ──Ready(pid)──────────────▶ Attached(Setup|Ready)
Probing ──Absent──────────────────▶ Spawning(g)
Probing ──Starting/Draining───────▶ Probing（等待，受启动预算约束）
Probing ──身份/版本/鉴权错误──────▶ Failed(reason)
Spawning(g) ──握手成功 且 pid==Child.id──▶ Owned(g, Setup|Ready)
Spawning(g) ──Child 以 Busy 退出码退出（租约竞争失败）──▶ 回收 → Probing（至多复探一次，胜者 → Attached）
Spawning(g) ──Child 其他早期退出（配置/旧格式/启动失败）──▶ 回收 → Failed(exit, log)（不重试）
Spawning(g) ──超时──────────────────────▶ 回收 → Failed(log)
Owned(g) ──restartDaemon────────▶ Draining(g) ──Reaped──▶ Spawning(g+1)
Owned(g) ──shutdownDaemon───────▶ Draining(g) ──Reaped──▶ Idle
Owned(g) ──Child 退出码 0，非本方发起──▶ StoppedExternally（提供「启动」→ Probing）
Owned(g) ──Child 非零退出或被信号杀──▶ Failed(exit, log)（提供「重启服务」→ Probing）
Attached ──连接持续失败──▶ Reprobing（仅探测，不 spawn）──Ready──▶ Attached / ──Absent──▶ StoppedExternally（提供「启动」→ Probing）
Attached ──shutdownDaemon──▶ Idle（只断开）
任一启动阶段收到 shutdownDaemon ──▶ 关闭启动入口 → 回收已建 Child → Idle
```

`Setup → Ready` 在同一 daemon 进程内完成（`src/daemon/setup.rs:210-223`、`loop.rs:29-56` [S1][S2]），不换代。

### 7.2 场景

| 场景 | 行为 |
| --- | --- |
| **正常启动，无 daemon** | 先探测，`Absent` 后 spawn helper，握手确认 `pid == Child.id`，进入 `Owned`。启动预算沿用 45 s（C3）。 |
| **启动时已有 CLI daemon** | 验证通过后进入 `Attached`，常驻标注（Q3）。不停止、不重启它。 |
| **冷启动竞争**（CLI 与 Desktop 同时启动） | 由租约与 bind 仲裁。Desktop 的子进程拿不到 `state_lease` 时以专用的 `Busy` 退出码退出；监督器回收它后至多复探一次并连到胜者，标为 `Attached`，绝不把胜者标成 `Owned`。其他早期非零退出（如 `UnknownFeature` 配置错误 `loop.rs:33-39` [R]、旧格式状态 `reset.rs:35-38` [R]）不复探、不重试，直接进入 `Failed(exit, log)`，保留现有 `connect_or_start` 的快速失败语义（`connection.rs:117-125` [R]）。 |
| **Desktop 运行中，CLI 发命令** | CLI 的 `connect_or_start` 连到 Owned daemon（同根同端口），只有一个写者。CLI 退出不影响服务。 |
| **关闭最后一个窗口** | 不是退出。`quitMode: platform` 下 App 留在 Dock，daemon 不动。 |
| **`nsh dev` 热重载** | 只重新挂载 TSX。监督器在 native 静态宿主里，写端仍在，daemon 不动；根组件重新挂载时必须重新注册 `quitRequest` 监听器并再次调用 `setQuitRequestOptions({ system: true })`（NSH 替换 App 会恢复默认 quit 选项并取消未决请求，`desktop/.nsh/types/nsh/desktop.d.ts:636` [R]），处理器幂等。 |
| **Cmd+Q / 菜单退出 / 登出** | `quitRequest`：停止接收新工作，取消本代订阅，调用 `shutdownDaemon()`，即关闭写端、等待退出、超时后升级（§7.3），然后在 `finally` 里调用 `Application.quit()`。JS 引擎卡死时 Cmd+Q 无效，只能 Force Quit，见下一行。Attached 时只断开。挂在上面的 CLI 流会收到断开，下一个 CLI 命令自己 spawn `Detached` daemon（C3）。在途回合是否先确认见 Q2。 |
| **App 崩溃、`engine_thread_lost`、Force Quit、SIGKILL** | 内核关闭进程的 fd，写端随之关闭，daemon 读到 EOF，走同一取消路径排空，看门狗兜底。S1、S2 都在本机用一次性进程验证过「父进程 SIGKILL 后子进程读到 EOF」，S2 还验证了「监听注册前父进程已死」（【实测·S1】【实测·S2】）。 |
| **写端泄漏** | S1 第一次实验失败，原因是另一个后代继承了写端；S2 用 `dup` 复现了「多一份写端时不会有 EOF」（【实测·S1】【实测·S2】）。所以写端必须 CLOEXEC、只在 App 进程里；daemon 侧立刻把生命线 `F_DUPFD_CLOEXEC` 到高位私有 fd 并将 fd 0 重定向到 `/dev/null`，避免任何子进程继承生命线或踩到关闭的 fd 0。 |
| **daemon 致命停机或异常退出** | 监督器作废旧代的 `Client` 与订阅，进入 `Failed`，显示退出码和日志路径。不自动重启（Q4），不自动 reset，不重放写操作（S2）。 |
| **终端执行 `miumiu service stop`** | Owned daemon 按 PID 文件收到 SIGTERM，排空后以 0 退出，监督器进入 `StoppedExternally`，提供「启动」。 |
| **配置要求重启**（`restart_required`） | Owned：显示「重启服务」，走 `Draining(g) → Spawning(g+1)`，重新握手，重新 bootstrap 并读取设置。会话流按 era/cursor 续接或取快照，inbox 重连强制快照（`crates/miumiu-client/src/stream.rs:34-40` [S3]）。Attached：说明服务由外部启动，需要由所有者重启。 |
| **Attached 的 daemon 退出** | 连接失败后只做只读复探（不自动 spawn）；若确认 `Absent`，进入 `StoppedExternally` 并提供「启动」按钮，用户显式点击后才走 `Probing → Spawning` 成为 `Owned`（见 §5.13）。 |
| **App 更新** | 显式安装路径（`checkForUpdate` → `downloadUpdate` → `shutdownDaemon()` → `installAndRestart()` / `installOnQuit()`）在安装前先停服并确认回收；旧 helper 停不下来就不安装、不重启，显示失败（S2）。禁用 NSH 原生内置的 `promptForUpdate()`（`updater.d.ts:142` [R]），因其直接触发安装与重启且无 JS 预安装钩子（若未来改用它，则需依赖生命线及新 App 在 `Probing` 中等待旧代 PID 排空）。nsh-updater 原子替换整个 `Contents` 并做 `codesign --verify --deep --strict`（S1、S2、S3），helper 与 App 同时换代。`nsh.json` 目前没有更新源（S2），首版不启用自动更新，只固定这条顺序。 |
| **`Application.restart()`**（例如切换语言） | 与更新同一顺序：先停服，再重启。 |
| **版本不一致的外部 daemon**（PATH 上的旧 `miumiu`） | 握手得到 `Error::Version`，进入 `Failed`，显示对方 PID 与 `miumiu service stop`。不替换、不 kill。 |

### 7.3 停机预算（初值，全部待测）

| 阶段 | 初值 | 依据 |
| --- | --- | --- |
| daemon 看门狗：取消后到强制 `exit` | 10 s | S1。任何触发源都计时，覆盖卡住的 MCP 服务器；退出前调用 `try_remove_pid_file_if_matches` 清理自身 PID 文件。 |
| 监督器：关闭写端后等待 | 12 s | 比看门狗长，正常情况下由 daemon 自己的收尾先完成。 |
| 监督器：之后 SIGKILL 自己的 `Child` 并 `wait` | 共 15 s | 只对未回收的本代子进程；`wait` 回收后调用 `try_remove_pid_file_if_matches` 清理其 PID 文件。 |
| CLI `service stop` | 25 s（不变） | `service.rs:10-11` [R]。 |

`quitRequest` 期间界面要显示「正在停止服务」。上面这些预算都远低于系统请求的 110 s 自动取消。

### 7.4 子进程的子进程（残余风险）

daemon 排空时，shell、ACP、MCP 进程组由各自的关闭路径回收（C6）。daemon 自己被 SIGKILL，或看门狗 `exit` 时，`kill_on_drop` 不会运行：stdio MCP 服务器读到 EOF 一般会退出，但忽略 stdin 的 shell 后代可能残留（S1、S2）。

- 首版接受这个残余风险。
- 后续缓解：把子进程组 ID 记在 `run/`，下次启动时回收（S1，Ollama 式兜底）。
- 若要求恶意脱组的后代也一定消失，需要独立的作业监管，另立目标（S2）。

---

## 8. 打包、签名、更新与开发

### 8.1 apple-ship 现状（[R]）

- `apple-ship ship --channel developer-id` 的无 profile 路径：
  1. 运行 `nsh package`，不带 `--sign`；
  2. 写版本号；
  3. `embed_bundle_assets` 把 `[assets]` 放到 `Contents/Resources/<dest>`；
  4. `sign_embedded_assets` 先签嵌套 Mach-O（hardened）；
  5. 签 App，并在有嵌入物时 `codesign_verify_deep`；
  6. 出 DMG，公证并装订；
  7. 有 updater 时把装订后的 App 重打归档（`src/bundle.rs:812-893`、`src/assets.rs:32-35,86-169`）。
- `[hooks] pre_build` / `pre_build_macos` 已存在（`src/manifest.rs:90-94`）。
- 仓库没有 `apple-ship.toml` [R]。

### 8.2 需要的变更

1. **apple-ship（Owner 的仓库）：** 允许嵌入目标落在 `Contents/Helpers/`，签名沿用 `sign_embedded_assets` 的内向外流程。具体配置形状由 apple-ship 决定（例如 `[assets]` 的目标基目录选项）。这是 Q1 的默认路径；备选是先放 `Contents/Resources/bin/miumiu`。
2. **本仓库 `apple-ship.toml`：**
   - `pre_build_macos` 运行 `cargo build --locked --release --bin miumiu`（不带 desktop feature；该 feature 本来也要删）；
   - 嵌入 `target/release/miumiu` 为 helper；
   - helper 不要 entitlements（`write_helper_entitlements` 在 App 没有 `cs.*` 键时不生成，S1）。
3. **universal 构建：** helper 的架构必须与 `nsh package --arch` 一致，universal 需要 `lipo`。待实施时确认 apple-ship 的做法 [U]。
4. **不用 NSH `macos.assets` 装 helper：** 它落在 `Resources/nsh/assets`，在 apple-ship 的无 profile 流程里不会被签名；而且 OTA 的 TSX 包可以追加资源目录，daemon 二进制只能来自经过代码签名的 bundle（S1）。

### 8.3 解析器

- **bundle 模式**（`current_exe` 位于 `*.app/Contents/MacOS/`）：只接受 `<bundle>/Contents/Helpers/miumiu`，要求存在、可执行、canonical 后仍在 bundle 内。不读 `MIUMIU_BIN`、PATH、HOME、仓库路径或 mtime（S2）。
- **开发模式**（非 bundle，例如 `.nsh/rust/macos-host`）：`MIUMIU_BIN`，然后是仓库 `target/{debug,release}/miumiu`。编译期仓库路径只在 `cfg(debug_assertions)` 下存在，不再烤进 release（S1）。
- **删除：** `miumiu-desktop` 候选、`Contents/Resources/miumiu`、同目录 `miumiu`、PATH、`~/.cargo/bin`、Homebrew（`host.rs:91-160` [R]）。

### 8.4 开发与测试

- **`nsh run` / `nsh dev`：** 先 `cargo build --locked --bin miumiu`（AGENTS.md 已写）。dev 宿主退出时写端关闭，daemon 照样排空，Owned 语义在开发中同样成立。
- **`nsh test` 与 `crates/miumiu-native/tests/desktop_mvp.rs`：** 继续用 loopback 假 daemon（S1、S2）。模块注册与 TSX 测试里严禁拉起真实 daemon。

### 8.5 签名与分发

- **分发渠道：** Developer ID + Hardened Runtime + 公证；不考虑 Mac App Store，因为 `sandbox-exec` 与用户配置的 MCP/ACP 程序同 App Sandbox 不兼容（S3）。
- **签名顺序：** helper 与 App 都由内向外签名，不用 `--deep` 递归签名（S1、S2、S3）。
- **helper identifier：** 给 helper 单独设 identifier 需要 apple-ship 支持 [U]。

---

## 9. 旧入口退役

删除下列内容（S1、S2、S3 一致）：

- `src/bin/miumiu-desktop.rs`；
- `src/transport/desktop/`；
- `Commands::Desktop`（`src/main.rs:30,111` [R]）；
- 根包的 `[[bin]] miumiu-desktop`、`desktop` feature 与 `nsh-*`、`miumiu-native` 可选依赖（`Cargo.toml:34-40` 及 `:112` 起 [R]）；
- CI 的「Check desktop Cargo target」（`.github/workflows/ci.yml:82-83` [R]）；
- `tools/verify-architecture.sh` 的 `desktop` 套件（`:72-74` [R]）；
- AGENTS.md 与 CONTRIBUTING.md 中的 `--features desktop` 命令。

理由：

- 它是第二条宿主链和第二个 daemon 入口；
- 运行时从编译期路径 bundle TSX，无法分发；
- 解析器按 mtime 在两个二进制间挑选，掩盖了实际服务的是哪一个；
- 违反「应用用 NSH 构建」的约定。

`miumiu-native` 仍是工作区成员（`Cargo.toml:3` `members = ["crates/*"]` [R]），`cargo test --workspace` 照常覆盖它。S2 建议等 NSH 路径完成验收后再删；本文把删除提前到第 3 步，放在解析器重写之前。原因是旧宿主靠解析器的「自身名为 `miumiu-desktop`」规则（`host.rs:91-97` [R]）拉起 daemon，先删旧宿主，重写解析器时就不必再照顾它。NSH 路径（`nsh run`）早已是 AGENTS.md 推荐的启动方式，不依赖旧宿主。

---

## 10. 实施阶段

每步一个或几个可独立验证的提交。【并行】表示文件不相交，可在各自 worktree 里进行。

| 步 | 范围 | 依赖 | 验证 |
| --- | --- | --- | --- |
| 1 | `src/daemon/service.rs`、`src/daemon/loop.rs`、`src/transport/cli.rs`、`src/main.rs`：`--exit-on-stdin-eof`、高位 CLOEXEC 私有 fd + fd 0 重定向 `/dev/null`、读线程、看门狗（退出前清理匹配 PID 文件）、`Busy` 专用退出码、持有 `state_lease` 后覆写过期 PID 文件。进程级测试：临时根与空端口，用管道启动 daemon，杀掉父端（或关闭写端）后断言 PID 文件消失、租约可重新获取、在看门狗上限内退出；另测看门狗强退路径清理 PID 文件、持有租约时覆盖指向存活非 daemon PID 的过期 PID 文件、`Busy` 退出码可与配置错误区分。 | — | `cargo test --locked --offline -p miumiu` 相关测试 |
| 2 【并行于 1】 | `crates/miumiu-client`：`DaemonLifetime`、`probe` / `spawn` 拆分、`OwnedDaemon`（关闭写端 → 等待 → KILL → wait → 清理匹配 PID 文件）。CLI 的 `connect_or_start` 行为不变，`tests/identity.rs` 保持通过。 | 标志名与第 1 步一致 | `cargo test --locked --offline -p miumiu-client` |
| 3 【并行于 1、2】 | 删除旧宿主（§9），同步 AGENTS.md、CONTRIBUTING.md 的验证入口、CI 与 `tools/verify-architecture.sh`。 | — | `cargo test --locked --offline --workspace`；`tools/verify-architecture.sh core profiles` |
| 4 | `crates/miumiu-native`：监督器状态机、bundle/开发两种解析模式、`daemonStatus` / `watchDaemon` / `restartDaemon` / `shutdownDaemon`。测试：用假 daemon 覆盖 `Busy` 竞争失败转 Attached、非 `Busy` 早期退出直达 Failed 不重试、Attached 断连转 StoppedExternally 不自动 spawn、身份错误不 spawn、外部停止、非零退出、重启换代后丢弃旧代回调。 | 1、2、3 | `cargo test --locked --offline -p miumiu-native`；`tools/verify-architecture.sh core profiles` |
| 5 | `desktop/`、`locales/`：`quitRequest` + `system: true`、服务状态标注、`restartRequired` 动作、停止中提示；同步 `docs/architectures/daemon-and-clients.md`、`docs/features/clients-and-daemon.md`。 | 4 | `mise exec -- nsh check`、`mise exec -- nsh test`、`cargo test --locked --offline -p miumiu-native --test desktop_locales`；`nsh run` 下手工验收 Cmd+Q、`kill -9` 宿主、外部 `service stop`、重启服务 |
| 6a 【并行于 1–5】 | apple-ship：Helpers 目标（另一仓库）。 | Q1 | apple-ship 自身测试 |
| 6b | 本仓库 `apple-ship.toml`。 | 5、6a（或走 Q1 备选） | `apple-ship ship --channel developer-id`；`codesign --verify --deep --strict --verbose=2`；`spctl --assess`；安装后冒烟：Finder 冷启动（无仓库、无 PATH 上的 CLI）、Cmd+Q 后 `pgrep miumiu` 为空、`kill -9` App 后看门狗上限内 daemon 退出、登出、Attached 场景、重启服务 |

第 6b 步同时测量冷启动到可用的耗时、包体积、退出延迟，并据此调整 §7.3 的预算（S2）。

---

## 11. 风险与改判条件

### 11.1 风险

| 风险 | 状态 |
| --- | --- |
| JS 引擎卡死时 Cmd+Q 无效（`quitRequest` 监听器取消了默认终止，处理器又不会运行） | 已知，用户只能 Force Quit，之后生命线收尾。NSH 是否有不经 JS 的退出兜底未查 [U]。 |
| App 进程内其他线程在 `pipe()` 与设置 CLOEXEC 之间 fork/exec，继承写端，导致不再出现 EOF | [INF]。实施时确认 std 在 macOS 上建管道的方式，第 1 步的测试要覆盖「App 另有子进程」的情况。 |
| 看门狗 `exit` 绕过 `kill_on_drop`，残留子进程组 | 已知（§7.4）。 |
| Owned 模式下 Cmd+Q 打断 CLI 在途回合 | 按 Owner 偏好接受，见 Q2。需要长期后台的用户先运行 `miumiu service start`，Desktop 就会以 Attached 打开（S3）。 |
| Finder 启动时 `PATH` 很短，MCP stdio 配置需要绝对路径 | 与现状相同，写进文档（S3）。 |
| TCC 归属：Owned daemon 派生的工具以 MiuMiu 名义请求权限，CLI 启动的则算到终端名下 | [INF]（S1、S3）。 |
| helper 不带 entitlements 是否需要 `allow-jit` | 不需要：daemon 不含 QuickJS [INF]；App 本身是否需要另行验证 [U]。 |

### 11.2 改判条件

- **取消 CLI 并发共享**，或 CLI 改由 App 经 URL scheme 中转：C1 的主要障碍（两个宿主、`service stop`）减轻，但 200 ms 退出与崩溃耦合仍在。
- **NSH 提供 pre-main 分派入口**，或 NSH 自己支持 Helpers 与签名：重新比较 B，或简化 §8。
- **产品需要跨 Cmd+Q 的后台工作**（定时蒸馏与衰减、登录后的无人值守 Work）：加一个用户主动开启的 SMAppService LaunchAgent（E），运行同一个 helper。
- **实测发现后台进程指示器在停机期间触发**，或 `quitRequest` 停服让退出明显变慢：缩短预算，或调整停服起点。

---

## 12. 参考

### 本仓库（`872af387`）

- **Daemon 与客户端：**
  - `crates/miumiu-client/src/{daemon.rs,connection.rs,wire.rs,stream.rs,lib.rs}`
  - `crates/miumiu-native/src/{host.rs,lib.rs,v2.rs}`、`crates/miumiu-native/tests/desktop_mvp.rs`
  - `src/daemon/{loop.rs,service.rs,setup.rs,v2/control.rs,v2/mod.rs,v2/streams.rs}`
  - `src/composition/{application.rs,reset.rs}`、`crates/mmdb/src/store_format.rs`
  - `src/tools/process.rs`、`src/mcp/client.rs`
- **旧宿主：** `src/bin/miumiu-desktop.rs`、`src/transport/desktop/mod.rs`、`src/main.rs`
- **构建与配置：** `Cargo.toml`、`nsh.json`、`nsh.lock`、`mise.toml`、`.github/workflows/ci.yml`、`tools/verify-architecture.sh`
- **NSH 生成物：** `.nsh/rust/macos-app/main.rs`、`desktop/.nsh/types/nsh/{desktop.d.ts,updater.d.ts}`
- **文档：**
  - [daemon 与客户端](../architectures/daemon-and-clients.md)
  - [智能体基础架构](2026-12-agent-foundation-architecture.md) §4.9
  - [项目开发准则](../../CONTRIBUTING.md)
- **依赖源码：**
  - `nsh-core-0.11.0/src/element/quit.rs:29`
  - `nsh-platform-macos-0.11.0/src/app.rs`、`nsh-updater-0.11.0/src/install.rs`（S1、S2、S3）
  - `acp-universe@39eee3d/crates/acp-core/src/process.rs`
  - rmcp 3.17 `transport/child_process.rs`（S1、S2）
- **apple-ship：** `~/Develop/apple-ship/src/{assets.rs,bundle.rs,manifest.rs}` [R]

### 本节点运行的命令（[R]）

- `stat -f '%i %N' Cargo.toml cargo.TOML`：两行 inode 相同；
- `codesign -d --entitlements - /Applications/MiuMiu.app`：空字典；
- 读 `desktop/.nsh/types/nsh/desktop.d.ts` 中的 `ApplicationModule`。

### 外部

- **Apple：**
  - [Placing content in a bundle](https://developer.apple.com/documentation/bundleresources/placing-content-in-a-bundle)（S1 抓取）
  - [Managing ongoing background processes](https://developer.apple.com/documentation/appkit/managing-ongoing-background-processes-in-your-mac)（S1 抓取）
  - [TN2206 Code Signing In Depth](https://developer.apple.com/library/archive/technotes/tn2206/_index.html)
  - [Notarizing macOS software](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution)
  - [Creating distribution-signed code](https://developer.apple.com/documentation/xcode/creating-distribution-signed-code-for-the-mac)
  - [Creating XPC Services](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingXPCServices.html)
  - [SMAppService](https://developer.apple.com/documentation/servicemanagement/smappservice)
  - [NSApplication reply(toApplicationShouldTerminate:)](https://developer.apple.com/documentation/appkit/nsapplication/reply(toapplicationshouldterminate:))
  - [kqueue(2)](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/kqueue.2.html)
- **NSH：**
  - [packaging.md](https://nsh.dev/docs/packaging.md)（S1 抓取）
  - NSH 0.11.0 源码 [02c8f4f](https://github.com/longbridge/nsh/commit/02c8f4fbae450c705340178e1ce34e49a44961c8)（S2 固定版本）
- **先例**（均为席位转述，综合者未重新抓取）：
  - Tauri [sidecar](https://v2.tauri.app/develop/sidecar/)、[tauri#14360](https://github.com/tauri-apps/tauri/issues/14360)
  - [Electron utilityProcess](https://www.electronjs.org/docs/latest/api/utility-process)
  - [VS Code Extension Host](https://code.visualstudio.com/api/advanced-topics/extension-host)
  - [Chromium child_thread_impl.cc](https://chromium.googlesource.com/chromium/src/+/HEAD/content/child/child_thread_impl.cc)（管道断开即自终止）
  - Zed [#43864](https://github.com/zed-industries/zed/issues/43864)
  - Ollama [macOS 文档](https://docs.ollama.com/macos)、[app.go@6f1fe30](https://github.com/ollama/ollama/blob/6f1fe30200629b1fe58bd3307e698ba2cfef65da/app/cmd/app/app.go)
  - [LM Studio headless](https://lmstudio.ai/docs/developer/core/headless)
  - [OrbStack headless](https://docs.orbstack.dev/headless)
  - Docker [for-mac#6589](https://github.com/docker/for-mac/issues/6589)
  - [MCP 生命周期](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle)
- **先例归纳**（S1 [INF]）：
  - 活过 GUI 的后端都要用户显式开启（LM Studio、OrbStack）；
  - 可靠的生命期绑定在子进程一侧（Chromium、Docker 的管道看门狗）；
  - 孙进程清理依赖进程组（Zed 的反例）；
  - CLI 与后端同一二进制可以避免版本漂移（Ollama）。
