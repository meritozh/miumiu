# MiuMiu Desktop 的 daemon 进程与 Typed RPC 架构：决策（2026-12-28）

macOS 上的 MiuMiu Desktop 随 App 交付独立的 `miumiu` 核心子进程，由 App 启动、持有、停止；不把内核嵌进 GUI 进程，也不用自重执行、XPC 或 SMAppService。进程间通信移除原有 CLI 入口与本地 HTTP/JSON/SSE（API 4），统一改为私有全双工 `socketpair` 上的**长度前缀多路复用 Typed RPC（`postcard` 二进制编解码）**，同一连接同时承担控制/数据通道与崩溃生命线。

- **Run：** `00bd437a37c1f7f38932f7fbb64f378e`（3 席调研综合 + [review.md](/Users/gaowanqiu/.t3/flow-runs/00bd437a37c1f7f38932f7fbb64f378e/review.md) 复核）+ Owner 通信层裁决（移除 CLI 接口、改用 `postcard` Typed RPC），2026-12-28。
- **输入：** [research-1.md](/Users/gaowanqiu/.t3/flow-runs/00bd437a37c1f7f38932f7fbb64f378e/research-1.md)（S1）、[research-2.md](/Users/gaowanqiu/.t3/flow-runs/00bd437a37c1f7f38932f7fbb64f378e/research-2.md)（S2）、[research-3.md](/Users/gaowanqiu/.t3/flow-runs/00bd437a37c1f7f38932f7fbb64f378e/research-3.md)（S3），以及 [CONTRIBUTING.md](../../CONTRIBUTING.md)、[AGENTS.md](../../AGENTS.md)。
- **席位：** 按 `~/.t3/flow-models.json` 中 `researcher.council = ["opus", "astra", "neon"]` 的顺序，S1 = Opus，S2 = Astra，S3 = Neon。
- **仓库：** MiuMiu `main` @ `872af387`，NSH `0.11.0 (02c8f4f)`。仅更新本文档，不改源码、配置或其他文档，没有运行 Cargo、NSH、打包、签名或公证。
- **性质：** 架构决策与实施计划，待 Owner 确认 §0.3 后按 §10 拆成提交。

## 如何读引用

| 标签 | 含义 |
| --- | --- |
| **[R]** | 直接核对过所引文件行或运行过命令。 |
| **[S1] / [S2] / [S3]** | 由该席位报告，未另行复核。多个标签表示多席一致。 |
| **【实测·Sx】** | 该席位在本机运行并观察到的结果。 |
| **[INF]** | 推断。 |
| **[U]** | 无人验证。 |

文中新出现的类型、字段、方法名都是**提议**，不是现有符号。现有符号都带 `path:line`（按 `872af387`）。

---

## 0. 决定与输入

### 0.1 决定

1. **进程形状：随包独立核心子进程（方案 A，不变）。** Desktop 在 `MiuMiu.app/Contents/Helpers/miumiu` 携带同一提交构建的核心二进制（无 `desktop` feature、无 CLI 交互子命令），由 App 独占启动、持有和停止。`state_lease` 独占租约保持不变。
2. **通信与生命线合一：私有 `socketpair` + `postcard` Typed RPC。** 移除 CLI 入口与本地 HTTP/JSON/SSE（`/v2`、`127.0.0.1:<port>`、`axum`/`reqwest`、capability/nonce 握手、PID 文件）。Desktop spawn 前创建私有 `socketpair(AF_UNIX, SOCK_STREAM)`，将一端通过专用继承 fd 交给子进程；同一全双工连接承载长度前缀多路复用 `postcard` 帧（请求/响应、取消、服务端推送流 + 信用背压），同时充当崩溃生命线（App 崩溃、`engine_thread_lost`、Force Quit、SIGKILL 时内核关闭写端，子进程读到 EOF 即触发有序停机）。
3. **编解码边界：`postcard` + `RawJson(Vec<u8>)`。** RPC 线协议只使用 `postcard` 友好的纯外部标签枚举与结构体（禁用 `#[serde(flatten)]` 和 `#[serde(tag = ...)]`）；MCP 工具参数/schema、桌面布局、快捷键映射等动态 JSON 载荷以 `RawJson(Vec<u8>)` 原样透传，避免跨进程反复解析。面向 TSX 的 JSON 形态收敛在 `crates/miumiu-native` 边界。
4. **正常退出：先发 RPC 停服再退出。** TSX 根在 `quitRequest`（`system: true`）中调用监督器的 `shutdownCore()`，先发送类型化 `Request::Shutdown` 并等待子进程排空回收，再调用 `Application.quit()`；socketpair EOF 与看门狗作为崩溃路径兜底。
5. **所有权单一，无 `Attached` 双模。** 移除 CLI 后不再存在外部后台 daemon 与 `Attached` 附着模式；每个 Desktop 实例只拥有自己的子进程，由 `state_lease` 防止同数据根双开。遇到不兼容旧库格式时，核心进入 `Phase::Recovery`，通过类型化 `Request::ResetState` 由 Desktop UI 确认重置，不再提示用户执行 CLI 命令。
6. **退役旧宿主、CLI 与本地 HTTP 层。** 删除 `src/bin/miumiu-desktop.rs`、`src/transport/desktop/`、`src/transport/cli*`、`src/daemon/{v2/,auth.rs,error.rs,service.rs}`、根包 `desktop` feature，以及 `crates/miumiu-client` 中的 `reqwest`/`blake3`/`axum` 依赖。
7. **打包走 apple-ship。** helper 由 `apple-ship.toml` 的 `pre_build_macos` 构建、嵌入、由内向外签名，不另写零散发布脚本。

### 0.2 固定输入

- **Owner 偏好：**
  - daemon 归 App 所有：随 Desktop 启动，随 Desktop 退出；默认没有后台常驻或登录启动；
  - 移除 CLI 接口，把完整能力收敛到轻量、快速、强类型的二进制 RPC（`postcard` + 长度前缀多路复用帧，动态 JSON 以原始字节透传），不改变进程隔离架构。
- **工作区约定**（`~/Develop/CLAUDE.md`）：
  - 应用用 NSH 构建，由 apple-ship 管理签名、构建与分发；
  - 不手工维护零散的签名或发布脚本；
  - 工具版本与项目锁定版本不一致时先问 Owner。
- **项目状态 `startup`：** 可以破坏兼容，协议与持久化数据可重置。
- **现有不变量：** MMDB 单写者（`state_lease`）；`miumiu-native` 不依赖根包 `miumiu`（`tools/verify-architecture.sh:39-40` [R]）。

### 0.3 待定（Owner 决定前按默认执行）

（原 Q3 已有 CLI daemon、Q5 `miumiu desktop` 子命令、Q6 CLI 符号链接均已随「移除 CLI 接口」一并取消。）

| # | 问题 | 默认 | 备选 |
| --- | --- | --- | --- |
| Q1 | helper 位置 | 先给 apple-ship 加 `Contents/Helpers` 目标，再落 `Contents/Helpers/miumiu` | 先用 apple-ship 现有 `[assets]` 落 `Contents/Resources/bin/miumiu`，之后再迁（S1） |
| Q2 | Cmd+Q 时有在途回合 | 不询问，直接停机（回合取消，状态持久） | 有运行中回合时弹确认（S1 Q7、S2） |
| Q3 | 核心子进程意外退出 | 不自动重启，显示退出原因、日志路径和「重启服务」按钮 | 退避自动重启，加崩溃循环保护（S1） |

---

## 1. 第一性原理

### 1.1 隐含前提

| 前提 | 实际 |
| --- | --- |
| 「进程隔离」意味着 UI 与核心互不连带死亡 | App 所有时，UI 死亡**必须**带走核心。隔离只在一个方向保活：内核致命停机或崩溃时 UI 仍在，可展示诊断并重启。另一方向换来的是**有序**停机，而不是随 GUI 瞬间被杀并留下孤儿进程组（S1、S3）。 |
| 移除 CLI 后把内核直接嵌进 GUI（C2）就更简单 | 移除了 CLI 的并发锁冲突后，嵌入的阻力确实缩小了；但三大硬约束仍在：NSH 拥有 `main` 且 `quit` 只有 200 ms（C3）、GUI 崩溃会直接杀死内核并孤儿化 ACP/MCP/shell 进程组（C4）、`miumiu-native` 引入后端会把约 789 个包拉进 `.nsh/rust` 第二工作区（C5）。 |
| 打包后的 App 已带核心二进制 | 不成立。已安装的 `/Applications/MiuMiu.app` 只有 `Contents/MacOS/MiuMiu` 与 `Resources/nsh`，可执行文件里烤进了仓库路径（【实测·S1】）。 |
| 现有 daemon 已归 App 所有 | 不成立。现有 spawn 调用 `setsid()`、stdin 接 `/dev/null`（`crates/miumiu-client/src/daemon.rs:62-98` [R]），无生命线；`LocalDaemonHost` 只缓存 `Client`（`crates/miumiu-native/src/host.rs:8-54` [R]）。 |
| helper 可以放 `Contents/MacOS/miumiu` | 不成立。默认 APFS 不区分大小写，`miumiu` 与 NSH 生成的 `MiuMiu` 是同一个文件：`stat -f '%i %N' Cargo.toml cargo.TOML` 两行 inode 相同 [R]（【实测·S1】）。 |
| NSH 允许在退出时做任意耗时的清理 | `quit` 监听器总共只有 `QUIT_TIMEOUT = 200 ms`（`nsh-core-0.11.0/src/element/quit.rs:29` [R]）；可以延迟的是 `quitRequest`（`desktop/.nsh/types/nsh/desktop.d.ts:606-646` [R]）。 |
| `postcard` 可以直接序列化现有 wire 结构体 | 不成立。`postcard` 非自描述，不支持 `deserialize_any`；现有 wire 与核心类型含 2 处 `#[serde(flatten)]`（`wire.rs:45`、`session.rs:271` [R]）、14 处 `#[serde(tag = ...)]`（`session.rs` 6 处、`model.rs` 4 处、`llm.rs` 3 处、`config.rs` 1 处 [R]）以及多处 `serde_json::Value`。必须在 RPC 边界定义 `postcard` 专用类型并将动态 JSON 包装为 `RawJson(Vec<u8>)`。 |

### 1.2 不可约约束

- **C1 单写者。** 启动核心第一步取 `reset::state_lease`（`src/daemon/loop.rs:13` [R]），它对 `.mmdb-store-lease-*.lock` 做 `try_lock`，第二个持有者拿到 `Busy`（`crates/mmdb/src/store_format.rs:171-210` [S1][S2][S3]）。即使没有 CLI，同数据根多开或快速重启期间仍由它裁决写权。
- **C2 停机需要秒级预算。** `shutdown_shared` 需要等待在途任务、关闭内核、断开 MCP 并回收子进程（`src/composition/application.rs:206-225` [S1][S2]），远超 NSH `quit` 的 200 ms 上限。
- **C3 NSH 拥有 `main`。** 生成的 `.nsh/rust/macos-app/main.rs:3-9` 直接调用 `nsh_macos_app::main()`（S1、S2、S3）。`quitMode: "platform"` 下关最后一个窗口时 App 留在 Dock（S1、S2）。
- **C4 内核的子进程各自成组。** shell 工具用 `process_group(0)` 加 `kill_on_drop`（`src/tools/process.rs:200-204`），ACP（`acp-core/src/process.rs:234-236`）与 rmcp 3.17 的 stdio MCP 也各建进程组（S1、S2、S3）。`kill_on_drop` 只在 `Drop` 时生效，进程被直接杀死时不会运行。
- **C5 分层与构建隔离。** `tools/verify-architecture.sh:39-40` 禁止 `miumiu-native` 依赖 `miumiu` [R]，避免 `.nsh/rust` 每次编译整套后端依赖（S3：约 789 个包）。
- **C6 快速扩展的功能面。** 未来核心会持续新增能力；通信层应是纯 Rust 强类型契约 + 轻量二进制编解码，新增能力只加枚举分支与处理函数，不再维护 HTTP 路由、状态码映射、URL 编码、SSE 文本协议或 CLI 子命令。

### 1.3 从空白推导

Desktop 是唯一客户端，核心需要独立的故障域、独立的秒级排空预算与干净的构建边界，且随 App 生灭。操作系统提供了最直接的 1 对 1 进程隔离原语：**`socketpair(AF_UNIX, SOCK_STREAM)`**。父进程创建一对匿名流套接字、将一端传给随包 helper，不需要端口、不需要套接字文件路径、不需要 PID 文件、不需要本地鉴权令牌、不需要单独的生命线管道——连接本身就是不可伪造的能力凭证与内核级父死探测器；在上面跑长度前缀多路复用 `postcard` 帧，即可同时支持强类型请求/响应、服务端实时推送与流取消。结论：**一个私有子进程，一条 `socketpair`，一套 `postcard` Typed RPC。**

---

## 2. 现状缺陷

- **D1 打包产物不自洽。** 解析顺序（`crates/miumiu-native/src/host.rs:57-160` [R]）会回退到编译期 `CARGO_MANIFEST_DIR` 下的 `target/`（按 mtime 选最新）及 `PATH`/`~/.cargo/bin`/Homebrew。release App 在本机跑的是开发构建，在别的机器上依赖外部 `PATH`（S1 [INF]）。
- **D2 版本漂移真实存在。** 已安装 App 里仍有 v1 时期的绑定字符串，而仓库已是 API 4（【实测·S1】）。
- **D3 Desktop 启动的 daemon 会在 Cmd+Q 后继续运行**（S1、S2、S3 [INF]）。Apple 要求 App 退出时终止后台处理，并在 Dock 标示不这样做的 App（S1 抓取 Apple 文档）。
- **D4 `restart_required` 走到死胡同。** `save_profile` 总是返回 `true`（`src/daemon/v2/control.rs:249-251` [R]），`update_settings` 在工作区变化或重载失败时返回 `true`（`control.rs:150` [R]）。Desktop 只显示横幅（`desktop/src/components/SettingsView.tsx:107` [S1][S2][S3]），native 模块没有重启方法。
- **D5 两套桌面宿主。** 旧宿主 `src/bin/miumiu-desktop.rs` 加 `src/transport/desktop/` 在运行时从编译期路径 bundle TSX，绕过 `nsh.json` 与 NSH updater，并把 5 个 `nsh-*` crate 与 `miumiu-native` 拉进根包（`Cargo.toml:34-40` [R]）。
- **D6 HTTP/JSON/SSE 与 CLI 样板沉重。** 每加一项能力都要同步改 `src/daemon/v2/` 的 axum 路由与 HTTP 状态码映射、`crates/miumiu-client/src/commands.rs` 的 reqwest 组装与路径转义、`stream.rs` 的 SSE 文本解析，以及 `src/transport/cli.rs` 和 `src/main.rs` 的命令参数（[R]）；同时 `crates/miumiu-native` 被迫携带整个 `reqwest` HTTP 客户端栈。

---

## 3. 方案

方案名沿用 3 席综合定义，但所有对比已按「移除 CLI、通信改为 Typed RPC」的新前提重新核算。

### A · App 所有的随包 helper + `socketpair` Typed RPC（选定）

- **机制：** 见 §0.1 与 §6。
- **得到：**
  - 完整进程隔离：内核致命错误或崩溃时 UI 存活并可诊断/重启；GUI 崩溃或 SIGKILL 时 socketpair EOF 触发核心有序排空，不孤儿化 ACP/MCP/shell 进程组；
  - 停机预算不受 NSH 200 ms 约束；
  - 零端口、零路径、零 PID 文件、零本地鉴权协议、零 `axum`/`reqwest` 本地 IPC 开销；
  - `crates/miumiu-native` 保持极薄（C5），且 `nsh test` 可直接用内存 `tokio::io::duplex` 跑假 RPC 服务；
  - helper 与 App 同一包，updater 原子替换；未来若需外部客户端，同一套帧协议可直接挂到 `0600` 命名 UDS，无需改 RPC 定义。
- **代价：** 多一个要签名的 Mach-O；需要监督器状态机与 `postcard` 线协议边界；helper 位置需要 apple-ship 配合（§8）。
- **何时正确：** 需要故障域隔离、UI 框架拥有 `main` 与短退出窗口、核心派生子进程且需要轻快的构建/测试循环。MiuMiu 全部满足。

### B · 单二进制自重执行（Chromium `--type=` / 旧 `miumiu-desktop`）

- **机制：** App 可执行文件以参数重执行自身作为核心进程。`src/bin/miumiu-desktop.rs:6-30` 今天就这么做（S1、S2）。
- **得到：** 只有一个 Mach-O，版本必然一致。
- **代价：** NSH 生成的 `main` 没有预分派钩子（C3）。要么在 `miumiu-native` 里放 pre-main 构造器并把整个内核链进 native，违反 C5；要么放弃 `nsh package`、NSH updater 与 apple-ship 的 NSH 流程，自管宿主。
- **何时正确：** MiuMiu 自己拥有入口，或 NSH 提供受支持的预分派入口。

### C1 · 进程内 loopback 服务

- **机制：** 把核心装进 `miumiu-native` 进程并继续走 loopback HTTP/RPC。
- **代价：** 移除 CLI 后已无「让外部终端连进来」的理由，既失去进程隔离、触发 C3（200 ms 退出）与 C5（789 个包进 `.nsh/rust`），又凭空保留了网络回环。无优势。

### C2 · 进程内直接 Rust 调用（移除 CLI 后的最强次选）

- **机制：** `miumiu-native` 直接持有 `Composition` 并调用其 Rust 方法，无子进程、无序列化。
- **得到：** 零 IPC 编解码、零多二进制打包与签名、无孤儿核心进程可能。
- **代价：**
  1. **失去崩溃隔离：** 内核/驱动/store 致命异常或 panic 与 GUI 共生死；GUI 崩溃、`engine_thread_lost` 或 Force Quit 时内核瞬间消失，无法排空 MMDB 与回收 ACP/MCP/shell 进程组（C4）。
  2. **退出与重启受限：** 正常退出卡在 NSH 200 ms 窗口或 `quitRequest` 同进程内等待；配置变更或致命存储错误后要在同进程内重建 `Composition`，只要仍有未释放的 `Arc` 引用就会失败，只能重启整个 App（S3）。
  3. **破坏分层与开发体验：** 违反 C5，`miumiu-native` 依赖 `miumiu` 会导致 `.nsh/rust` 工作区编译全量后端依赖（S3：约 789 个包），显著拖慢 `nsh dev`/`nsh check`/`nsh test`。
- **何时正确：** 可接受 UI 与内核共享崩溃域、接受更重的 NSH 编译、并解决 200 ms 外的进程内停机与 `Composition` 热重建。即便将来改选 C2，方案 A 沉淀出的 Typed RPC 服务边界也可直接退化为进程内 trait 调用。

### D · App 内嵌 XPC Service

- **机制：** `Contents/XPCServices/*.xpc`，launchd 按客户端管理。
- **代价：** launchd 会在空闲时 SIGKILL 服务（S1），与独占 `state_lease` 和有序排空冲突；ObjC/XPC 序列化在 Rust 中远不如 `postcard` 轻量；NSH 与 apple-ship 均不支持 `.xpc`（S1、S3）。
- **何时正确：** 有明确的 App Sandbox / 最小权限分拆和短事务需求。

### E · SMAppService LaunchAgent

- **机制：** 由系统按登录项管理的长期后台服务。
- **代价：** 按设计活过 App，需要用户在「登录项」批准，与 Owner 的 App 所有偏好相反（S1、S2、S3）。
- **何时正确：** 将来要做用户主动开启的「登录时后台运行」。届时同一个 helper 只需增加命名 UDS 监听入口即可复用全部 RPC 协议。

---

## 4. 决策矩阵

（按「无 CLI、Typed RPC」前提评估）

| 维度 | A 随包 helper + `socketpair` RPC | B 自重执行 | C1 进程内 loopback | C2 进程内直调 | D XPC | E SMAppService |
| --- | --- | --- | --- | --- | --- | --- |
| 随 App 启动与停止 | ✅ `Shutdown` RPC + EOF | ✅ 同左 | ✅ 天然 | ✅ 天然 | ✅ | ❌ 活过 App |
| 正常退出能有序排空 | ✅ `quitRequest` + 独立预算 | ✅ | ❌ 200 ms | ❌ 200 ms | ❌ 空闲 SIGKILL | ✅ |
| App 崩溃/SIGKILL 后有序收尾 | ✅ socketpair EOF 触发排空 | ✅ | ❌ 内核随之消失 | ❌ 内核随之消失 | ⚠️ | n/a |
| 内核崩溃/致命停机时 UI 存活并可重启 | ✅ 监督器重启子进程 | ✅ | ❌ | ❌ | ✅ | ⚠️ |
| 强类型扩展与零 HTTP/CLI 样板 | ✅ `postcard` Typed RPC | ✅ | ⚠️ 仍走回环 | ✅ 直接 Rust | ❌ XPC 字典 | ✅ |
| 保留 NSH 标准 runner 与 updater | ✅ | ❌ | ✅ | ✅ | ⚠️ 无工具 | ⚠️ |
| 分层（native 不依赖 `miumiu`，C5） | ✅ 甚至移除 `reqwest` | ❌ | ❌ | ❌ | ✅ | ✅ |
| `nsh test` 轻量隔离 | ✅ 内存 `duplex` 假 RPC | ✅ | ⚠️ | ❌ 需整套后端 | ⚠️ | ✅ |
| 打包成本 | 中：apple-ship `pre_build` + 嵌入 + 签名 | 高：自管宿主 | 低 | 低 | 高 | 中 |

apple-ship 已具备 `pre_build_macos` 钩子（`~/Develop/apple-ship/src/manifest.rs:90-94` [R]）、资源嵌入、嵌套 Mach-O 由内向外签名与 `codesign --verify --deep`（`src/bundle.rs:812-841` [R]），因此方案 A 的打包增量很小；相比 C2，方案 A 以极低运维复杂度换取了完整的崩溃隔离、干净重启与薄前端编译。

---

## 5. 三席分歧与裁决

三席一致支持方案 A、生命周期绑定、删除旧宿主与不改过程隔离方向。以下记录各分歧的最终裁决（含移除 CLI 与切换 Typed RPC 后的更新）。

### 5.1 helper 放哪

- **三席：** S1 建议先用 `[assets]` 放 `Contents/Resources/bin/miumiu` 再迁 `Helpers`；S2 主张 `Contents/Helpers/miumiu`；S3 提议 `Contents/MacOS/miumiu`。
- **裁决：`Contents/Helpers/miumiu`。** `Contents/MacOS/miumiu` 在默认大小写不敏感 APFS 上与 `Contents/MacOS/MiuMiu` 冲突（§1.1 [R]）。Apple 布局文档明确将 helper tool 放在 `Contents/Helpers/` 或 `Contents/MacOS/`（S1、S2）。apple-ship 的 `[assets]` 当前固定落在 `Contents/Resources`（`assets.rs:32-35` [R]）且 `normalize_asset_dest` 拒绝 `..`（`manifest.rs:432-450` [R]），因此默认先给 apple-ship 加 `Helpers` 目标（Q1 备选为先落 `Contents/Resources/bin/miumiu`，解析器只改一行）。

### 5.2 正常退出由谁驱动

- **裁决：TSX `quitRequest` 为主路径，`socketpair` EOF 为崩溃兜底（S2/S3 主路径 + S1 兜底）。**
  - `Application.on("quitRequest", …)` 与 `setQuitRequestOptions({ system: true })` 覆盖 Cmd+Q、菜单退出、登出/关机；系统请求 110 s 未答复自动取消（`desktop/.nsh/types/nsh/desktop.d.ts:606-646` [R]）。
  - `shutdownCore()` 在 Rust 侧自带上限（§7.3 的 15 s），不依赖 JS 计时；`quitRequest` 处理器在 `finally` 里调用 `Application.quit()`，停服失败也照常退出，由 EOF 生命线收尾；重复 Cmd+Q 复用进行中的停机。
  - **绕过 `quitRequest` 的路径：** 主动调用 `quit()`、`restart()` 与显式更新安装（`installAndRestart()` / `installOnQuit()`）前必须先 `shutdownCore()`。NSH 内置 `promptForUpdate()`（`desktop/.nsh/types/nsh/updater.d.ts:142` [R]）直接从原生 UI 触发安装且无 JS 预安装钩子，因此更新应由自绘 UI 显式编排（若未来启用 `promptForUpdate()`，新 App 在 `Spawning` 遇到旧代排空引起的 `Busy` 时按 §7.2 短暂等待一次）。
  - **JS 引擎卡死时：** Cmd+Q 不会响应，用户 Force Quit 后由 `socketpair` EOF 收尾。

### 5.3–5.4 原 CLI 共存与 `service stop` 分歧（已随移除 CLI 作废）

三席曾就「启动时已有 CLI daemon（自动 `Attached` vs 弹窗）」、「`miumiu service stop` 作用于 Owned daemon」、「`Attached` 断连后是否自动 spawn（复核发现的竞争 bug）」展开讨论。Owner 已决定**移除 CLI 接口**，外部 CLI 启动或停止 daemon 的路径不再存在，相关 `Attached` / `StoppedExternally` 状态与争论全部消除，系统收敛为单一 `Owned` 模型。

### 5.5 核心意外退出

- **裁决：不自动重启（S2，Q3）。** 致命存储错误重启动只会循环；UI 展示退出码、日志路径与「重启服务」按钮。`loop.rs:104-177` 已有测试证明重新启动可恢复持久状态。

### 5.6 是否保留 `setsid`

- **裁决：保留独立会话（S1）。** 生命周期绑定来自 `socketpair` EOF 而非进程会话；独立会话还能让 `nsh dev` 终端的 Ctrl+C 经由宿主有序停机，不直接撕裂子进程。监督器只对自己的 `Child` 发信号，不向进程组广播。

### 5.7–5.12 其余裁决（保持不变）

- **预算数字（§5.7）：** 初值见 §7.3，全部标为待测，实施阶段按实测调整。
- **父死第二信号（§5.8）：** 首版不加 kqueue `NOTE_EXIT`；`socketpair` EOF 已覆盖父进程在读取循环启动前死亡的时序（【实测·S2】）。
- **发布工具（§5.9）：** 走 `apple-ship`（S1），符合工作区约定，不另写发布脚本。
- **发布版解析回退（§5.10）：** bundle 模式严格只认包内唯一 helper 路径，绝不回退 `PATH`/Homebrew/仓库 `target/`（S1、S2）。
- **JIT 权限隔离（§5.11）：** 仅作附带观察（已安装 App 的 entitlements 为空字典 [R]，`.nsh/rust/Cargo.lock` 含 `quickjs-jit` [R]），不作为主决策依据。
- **先例核对（§5.12）：** Tauri sidecar 证明只靠父端清理会在崩溃时泄漏（S1、S2）；Ollama 将 helper 放 Resources 亦可公证，但 Apple 推荐位置仍是 `Contents/Helpers/`。

### 5.13 通信传输与编解码选择（新增）

1. **传输：`socketpair(AF_UNIX, SOCK_STREAM)` vs 命名 Unix Domain Socket (`run/miumiu.sock`)**
   - **选定：`socketpair` 作为默认 1:1 传输，同时把 RPC 服务器/客户端抽象建立在通用 `AsyncRead + AsyncWrite` 流之上。**
   - 理由：
     - 同一条连接兼任 RPC 与崩溃生命线，省去额外管道、PID 文件、套接字路径（规避 macOS `SUN_LEN` 104 字节路径上限，尤其在深路径测试目录中）、旧 `.sock` 文件清理与本地鉴权握手；
     - 持有继承 fd 本身就是内核级不可伪造访问控制；
     - 因为帧读写器与多路复用器只依赖 `AsyncRead + AsyncWrite`，`nsh test` / `desktop_mvp.rs` 可直接注入内存 `tokio::io::duplex` 假服务，将来若恢复外部本地工具或后台模式，也只需加一层 `0600` 命名 `UnixListener`，RPC 契约零改动。
2. **编解码：`postcard` + `RawJson(Vec<u8>)` vs `rmp-serde`（MessagePack）**
   - **选定：`postcard`（Owner 选定），动态 JSON 载荷以 `RawJson(Vec<u8>)` 原始字节透传。**
   - 核对现状的硬约束（[R]）：`crates/miumiu-client/src/{wire.rs,session.rs}` 与 `crates/miumiu-core/src/{model.rs,llm.rs}`、`crates/plugin-config/src/config.rs` 当前包含 2 处 `#[serde(flatten)]`、14 处 `#[serde(tag = ...)]` 与多处 `serde_json::Value`。`postcard` 是非自描述格式，遇到 `flatten`、`tag` 或 `Value` 会在反序列化时报错。
   - **边界解法：**
     - 在共享协议 crate 中，所有通过 RPC 传输的 `Request` / `Response` / `StreamEvent` / 领域 DTO 均使用外部标签枚举与扁平字段（零 `#[serde(flatten)]`、零 `#[serde(tag = ...)]`）；
     - 真正的开放 schema 载荷（MCP `input_schema`/`output_schema`/工具 `arguments`、`DesktopLayout`、`DesktopKeymap`、`Entry` 动态块等）封装为 `pub struct RawJson(pub Vec<u8>)`（UTF-8 JSON 字节切片），在线路上仅做长度前缀拷贝，零二次解析；
     - 面向 TSX 的 JSON 视图转换留在 `crates/miumiu-native`（或专用 `json_dto` 模块），互不污染。
     - **备选逃生阀：** 若实施第 1 步发现维护双套 DTO 成本明显高于预期，可局部评估将内部枚举改写为外部标签并在 TSX 侧适配（`startup` 状态允许破坏旧前端格式），或将编解码单点替换为 `rmp-serde`（帧格式不变，仅换序列化函数）。

---

## 6. 目标架构

### 6.1 Bundle 布局

```text
MiuMiu.app/Contents/
  Info.plist                 CFBundleExecutable = MiuMiu（NSH 生成）
  MacOS/MiuMiu               NSH runner：AppKit + QuickJS + miumiu-native（最后签名）
  Helpers/miumiu             与 App 同一提交的核心 RPC 二进制，release，无 desktop feature、无 CLI
                             Hardened Runtime + secure timestamp，无 entitlements（先签名）
  Resources/nsh/             bundle.nshc、assets（不放可执行文件）
```

### 6.2 进程拓扑

```text
MiuMiu (GUI 进程)
  └─ miumiu-native::LocalDaemonHost（监督器，唯一 owner）
        │ 1. 创建 socketpair(AF_UNIX, SOCK_STREAM)（父端设 CLOEXEC）
        │ 2. spawn Helpers/miumiu --rpc-fd 3
        │    env MIUMIU_DAEMON_DATA_ROOT=<Desktop 解析出的根>，独立会话
        │    fd 0 → /dev/null，fd 1/2 → daemon.log，fd 3 → socketpair 子端
        │ 3. 持有: Child 句柄 + 复用 RpcClient（代次 g）
        ▼
miumiu core（helper 进程）
  ├─ 启动立刻 F_DUPFD_CLOEXEC(3) → 私有高位 fd，close(3)
  ├─ 获取 state_lease（Busy → 专用退出码）
  ├─ 校验存储格式 → Recovery | Setup | Ready（Composition → Kernel → Committer → MMDB v9）
  └─ 同一 socketpair 双向帧循环：
       · 正常：Request/Response/Cancel/Subscribe/StreamItem/StreamCredit
       · 退出：Request::Shutdown → shutdown_shared() → Ok(()) → exit(0)
       · 崩溃兜底：socketpair 读到 EOF → shutdown.cancel() + 看门狗线程 → exit
                                              └─ MCP / ACP / shell，各自进程组
```

### 6.3 Typed RPC 协议契约（提议）

1. **分帧格式：**
   - 每帧 `[u32 little-endian payload_len][postcard(Frame)]`，单帧上限 `MAX_FRAME_BYTES = 16 MiB`（沿用 `crates/miumiu-client/src/lib.rs:19` [R]）。超限或解码失败直接视为协议错误并断开连接。
2. **连接握手（首帧强制）：**
   - Client 首帧发送 `ClientFrame::Hello { protocol_version: u32, data_root: String }`；
   - Server 验证版本与数据根匹配后回复 `ServerFrame::HelloAck { protocol_version: u32, pid: u32, phase: CorePhase }`，其中 `CorePhase` 为 `Ready` | `Setup { reason: String }` | `Recovery { reason: String }`。版本不匹配时回复错误并立即退出。
3. **多路复用帧信封：**

```rust
pub enum ClientFrame {
    Hello { protocol_version: u32, data_root: String },
    Request { id: u64, body: Request },
    Cancel { id: u64 },
    Subscribe { stream_id: u64, topic: StreamTopic },
    Unsubscribe { stream_id: u64 },
    StreamCredit { stream_id: u64, permits: u32 },
}

pub enum ServerFrame {
    HelloAck { protocol_version: u32, pid: u32, phase: CorePhase },
    Response { id: u64, result: Result<Response, RpcError> },
    StreamItem { stream_id: u64, item: StreamEvent },
    StreamEnd { stream_id: u64, reason: StreamEndReason },
}
```

4. **结构化错误（替代 HTTP 状态码映射 `src/daemon/v2/mod.rs:48-76`）：**

```rust
pub enum RpcError {
    NotFound(String),
    Denied(String),
    Gone(String),
    Conflict { message: String, revision: Option<u64> },
    InvalidInput(String),
    Unavailable(String),
    Internal(String),
}
```

   - `miumiu-native` 将 `RpcError` 映射为前端可识别的结构化 `JsError`（保留 `code` 与 `revision`，不再伪造 HTTP 状态码）。
   - **写操作不自动重试：** 非幂等请求（如 `SendInput`、`Remember`、`SubmitGate`、`PurgeSession`）与原 `commands.rs:1` 保持同一语义——断连时不自动重发。
5. **流背压与取消：**
   - 每个 `Subscribe` 携带独立 `stream_id`（`SessionWatch { session_id, from }` / `InboxWatch { from }`），由服务端按 `StreamCredit` 发放限额推送，防止高频 token 流阻塞 `StopTurn` / `SubmitGate` / `Shutdown` 等控制请求；
   - 客户端取消订阅发送 `Unsubscribe`，连接关闭自动释放所有服务端订阅与追踪令牌。
6. **能力覆盖（取代 `/v2/*` 与 CLI 全部命令）：**
   - **生命周期与恢复：** `Shutdown`、`ReloadProviders`、`ResetState { confirm: bool }`（仅 `Recovery` 阶段有效，调用 `retire_state` 后重新初始化并进入 `Setup`）；
   - **初始化与设置：** `SetupStatus`、`ApplySetup`、`SkipSetup`、`Bootstrap`、`GetSettings`、`UpdateSettings`、`SetChatRoute`、`ListCatalog`、`RefreshCatalog`、`DiffCatalog`、`ResetCatalog`、`ListProfiles`、`SaveProfile`、`ListCandidates`；
   - **项目、布局与工作区：** `ListProjects`、`CreateProject`、`UpdateProject`、`DeleteProject`、`ReadLayout`、`PutLayout`、`DeleteLayout`、`WorkspaceFiles`；
   - **会话、审批与二进制资源：** `ListSessions`、`OpenSession`、`GetSession`、`SetSessionTitle`、`SessionHistory`、`SendInput`、`WithdrawInput`、`StopTurn`、`ChangeMode`、`PreviewPurge`、`PurgeSession`、`ReadSessionBlob`（直接返回 `Vec<u8>`，消除 RPC 层的 base64 膨胀）、`SubmitGate`；
   - **记忆：** `ListMemories`、`GetMemory`、`Remember`、`ConfirmMemory`、`ReviseMemory`、`ForgetMemory`、`ClearMemory`。

### 6.4 模块职责与接口

| 模块 | 持有的事实 | 接口与契约（提议） |
| --- | --- | --- |
| `crates/miumiu-client`（精简为纯 RPC 协议 + 客户端 + 进程启动器） | 协议版本、帧编解码、`Request`/`Response`/`StreamEvent`/`RpcError`、多路复用器、`socketpair` spawn 契约 | 移除 `reqwest`、`blake3`、`axum`、PID/健康探测与 URL 构造；新增 `postcard` 依赖。提供 `RpcClient::connect(stream, data_root)`（支持任意 `AsyncRead + AsyncWrite`，供 `socketpair` 和测试 `tokio::io::duplex` 共用）与 `spawn_helper(paths, exe) -> Result<SpawnedCore { child, stream }>`。 |
| `src/rpc/`（替代 `src/daemon/v2/`、`auth.rs`、`error.rs`、`service.rs`）与 `src/main.rs` | helper 入口、租约获取、阶段切换（`Recovery` / `Setup` / `Ready`）、RPC 分派、EOF 生命线与看门狗 | `src/main.rs` 只接受 `--rpc-fd <fd>`（及 `MIUMIU_DAEMON_DATA_ROOT`）。启动立刻 `F_DUPFD_CLOEXEC` 把 `--rpc-fd` 复制到私有高位 fd 并关闭原槽位；获取 `state_lease`（`Busy` 返回专用退出码，例如 `EXIT_LEASE_BUSY = 75`）；执行 `check_store_formats`（不兼容时不崩溃，进入 `Recovery` 阶段服务 `ResetState`）；运行多路复用 RPC 循环。收到 `Request::Shutdown`、SIGINT/SIGTERM 或 socketpair 读到 EOF 均触发同一个 `CancellationToken`；取消瞬间由独立 OS 线程启动单调计时看门狗，超时写日志并 `process::exit`。 |
| `crates/miumiu-native/src/host.rs` | Desktop 与核心子进程的唯一所有者（监督器） | 串行状态机替换 `OnceCell<Client>`（§7.1）。并发请求合并为同一个启动 future，调用方取消不会丢失已 spawn 的 `Child`（S2）。支持测试注入自定义 `AsyncRead + AsyncWrite` 工厂（`install_test_transport`），`nsh test` 与 `desktop_mvp.rs` 全程零子进程、零端口。解析器分 bundle/开发两模式（§8.3）。 |
| `crates/miumiu-native/src/lib.rs`、`rpc.rs`（原 `v2.rs`） | TSX 可见桥接与 JSON DTO 边界 | 保持 `MiuMiuNative` 方法面向 TSX 清晰稳定；新增 `coreStatus()` / `watchCore(cb)`（返回 `{ phase, reason?, logPath? }`）、`restartCore()`、`shutdownCore()`、`resetState()`。TSX 不接触 fd、PID、路径或信号。 |
| `desktop/App.tsx`、`SettingsView.tsx`、`locales/{en,zh}.yml` | 退出意图、重启/恢复 UI 与多语言文案 | 根组件注册 `quitRequest` 并调用 `setQuitRequestOptions({ system: true })`（热重载重建根组件时两者均须重新调用，`desktop/.nsh/types/nsh/desktop.d.ts:636` [R]）；`cleanup` 只释放 UI 资源。`restartRequired` 显示「重启服务」按钮；`Recovery` 阶段展示旧数据重置确认页。新增文案中英同改。 |
| `apple-ship.toml`（新增）+ apple-ship | 制品组装 | `pre_build_macos` 构建 `miumiu`，嵌入 `Contents/Helpers/miumiu` 并由内向外签名（§8）。 |

**错误语义：**

- helper 缺失、不可执行或路径逃出 bundle：进入 `Failed`，报「安装已损坏」，不回退 `PATH`。
- 协议版本不匹配：回收 `Child`，进入 `Failed`（提示安装损坏或开发二进制过期，需要重新构建 `miumiu`）。
- `state_lease` 冲突（`EXIT_LEASE_BUSY`）：短暂重试窗口结束后仍冲突则进入 `Failed(Busy)`（提示另一实例正在使用该数据目录）。
- 任意非 `Busy` 早期退出（例如配置 `UnknownFeature`）：立即回收并进入 `Failed(exit, log)`，绝不循环重试。

---

## 7. 生命周期

### 7.1 监督器状态机

移除 CLI 与 `Attached` 模式后，状态机收敛为单一所有权模型：

```text
Idle ──launch / 首个请求──▶ Spawning(g)
Spawning(g) ──HelloAck(Recovery|Setup|Ready)──▶ Running(g, phase)
Spawning(g) ──Child 以 Busy 退出码退出──▶ 回收 → 在重启/更新交接窗口内退避重试（≤ 1 次/短窗），仍 Busy → Failed(Busy)
Spawning(g) ──Child 其他早期退出 / 协议不匹配──▶ 回收 → Failed(exit/reason, log)（不重试）
Spawning(g) ──握手超时──▶ 关闭 socketpair → 回收 → Failed(timeout, log)

Running(g, Recovery) ──ResetState 成功──▶ Running(g, Setup)
Running(g, Setup)    ──ApplySetup / SkipSetup 成功──▶ Running(g, Ready)（同进程内切换，不换代）
Running(g, _) ──restartCore──▶ Draining(g) ──Reaped──▶ Spawning(g+1)
Running(g, _) ──shutdownCore──▶ Draining(g) ──Reaped──▶ Idle
Running(g, _) ──socketpair 断连或 Child 意外退出（非本方发起）──▶ 回收 → Failed(exit, log)（提供「重启服务」→ Spawning(g+1)）

任一启动阶段收到 shutdownCore ──▶ 标记停止 → 关闭 socketpair → 回收已建 Child → Idle
```

### 7.2 场景

| 场景 | 行为 |
| --- | --- |
| **正常启动** | 监督器创建 `socketpair`，spawn `Helpers/miumiu --rpc-fd 3`，发送 `Hello` 握手；收到 `HelloAck(pid, phase)` 后进入 `Running(g, phase)`。 |
| **旧库格式不兼容** | 核心拿到 `state_lease` 后执行 `check_store_formats` 失败，不退出而是进入 `Recovery { reason }` 并回复 `HelloAck(Recovery)`；UI 展示提示与确认按钮，确认后调用 `Request::ResetState` 移走旧目录并转入 `Setup`。 |
| **配置要求重启**（`restart_required`） | UI 展示「重启服务」；点击后走 `Draining(g) → Spawning(g+1)`（`Request::Shutdown` → 回收 → 新建 `socketpair` + spawn → `Hello` → `Bootstrap`）；会话流按 era/cursor 续接或取快照，inbox 重连强制快照。旧代迟到的回调按代次 `g` 丢弃。 |
| **同数据根双开 / 快速重启竞争** | 第二个核心进程拿不到 `state_lease` 时以 `EXIT_LEASE_BUSY` 退出。若是紧接重启/更新的短交接窗口，监督器退避重拉一次；若是另一活跃实例占用，立即进入 `Failed(Busy)`。非 `Busy` 早期退出（如 `UnknownFeature` 配置错误）不重试，直接进入 `Failed(exit, log)`。 |
| **关闭最后一个窗口** | 不是退出。`quitMode: platform` 下 App 留在 Dock，核心子进程不动。 |
| **`nsh dev` 热重载** | 只重新挂载 TSX。监督器与 `socketpair` 在 `miumiu-native` 静态宿主里保持存活；根组件重新挂载时必须重新注册 `quitRequest` 监听器并再次调用 `setQuitRequestOptions({ system: true })`（`desktop/.nsh/types/nsh/desktop.d.ts:636` [R]），处理器幂等。 |
| **Cmd+Q / 菜单退出 / 登出** | `quitRequest`：停止新请求、取消活跃流、调用 `shutdownCore()`（发 `Request::Shutdown` → 等待退出 → 超时关闭 socketpair 并升级 SIGKILL，§7.3），在 `finally` 里调用 `Application.quit()`。在途回合是否弹确认见 Q2。 |
| **App 崩溃、`engine_thread_lost`、Force Quit、SIGKILL** | 内核关闭父端 `socketpair`，子进程读循环立即收到 EOF，走同一 `CancellationToken` 排空并启动看门狗兜底。无需任何额外生命线管道（与 S1/S2 的父死 EOF 实测同机制）。 |
| **fd 泄漏防护** | 父端 `socketpair` 必须设 `FD_CLOEXEC`（或 `SOCK_CLOEXEC` / `fcntl`），确保父进程内任何其他子进程都不继承连接端；子端在核心启动第一时间 `F_DUPFD_CLOEXEC` 到高位私有 fd 并关闭槽位 3，且 fd 0 固定为 `/dev/null`，避免 MCP/ACP/shell 工具继承 RPC fd 或踩到关闭的 stdin。 |
| **核心致命停机或崩溃** | `socketpair` 断连或 `Child` 退出，监督器作废旧代连接与流，回收 `Child` 后进入 `Failed(exit, log)`，显示退出码与日志路径；不自动重启（Q3），不重放未决写请求。 |
| **App 更新与 `Application.restart()`** | 显式更新路径（`checkForUpdate` → `downloadUpdate` → `shutdownCore()` → `installAndRestart()` / `installOnQuit()`）与 `Application.restart()` 在替换/重启前先 `shutdownCore()` 并确认回收；停不下来就不安装。禁用 NSH 内置 `promptForUpdate()`（`updater.d.ts:142` [R]），因其绕过 JS 预安装钩子（若未来改用它，新 App 依赖 `Busy` 短窗重试等待旧代按 EOF 排空）。 |

### 7.3 停机预算（初值，全部待测）

| 阶段 | 初值 | 依据 |
| --- | --- | --- |
| 核心看门狗：取消后到强制 `exit` | 10 s | S1。任何触发源（`Shutdown` RPC / EOF / SIGTERM）均计时，覆盖卡住的 MCP 服务器。 |
| 监督器：发 `Shutdown` RPC（或关 socketpair）后等待 | 12 s | 略长于看门狗，正常由核心自身收尾先完成。 |
| 监督器：超时后 SIGKILL 自己的 `Child` 并 `wait` | 共 15 s | 只针对未回收的本代子进程。 |

`quitRequest` 期间界面显示「正在停止服务」。所有预算远低于 macOS 系统退出的 110 s 自动取消上限。

### 7.4 子进程的子进程（残余风险）

核心排空时，shell、ACP、MCP 进程组由各自的关闭路径回收（C4）。核心被 SIGKILL 或看门狗 `exit` 时，`kill_on_drop` 不会运行：stdio MCP 服务器读到 EOF 一般会退出，但忽略 stdin 的 shell 后代可能残留（S1、S2）。

- 首版接受这个残余风险。
- 后续缓解：在 `run/` 记录活跃子进程组 ID，下次启动时回收（S1）。

---

## 8. 打包、签名、更新与开发

### 8.1 apple-ship 现状（[R]）

- `apple-ship ship --channel developer-id` 无 profile 路径已覆盖：`nsh package`（不签名）→ 写版本号 → `embed_bundle_assets` → `sign_embedded_assets`（嵌套 Mach-O hardened runtime，由内向外）→ 签 App + `codesign --verify --deep` → 出 DMG、公证、装订 → 重打更新归档（`src/bundle.rs:812-893`、`src/assets.rs:32-35,86-169`）。
- `[hooks] pre_build_macos` 已存在（`src/manifest.rs:90-94`）。仓库尚无 `apple-ship.toml` [R]。

### 8.2 需要的变更

1. **apple-ship（Owner 的仓库）：** 允许嵌入目标落在 `Contents/Helpers/`，复用 `sign_embedded_assets` 内向外签名。这是 Q1 默认路径；备选先落 `Contents/Resources/bin/miumiu`。
2. **本仓库 `apple-ship.toml`：**
   - `pre_build_macos` 运行 `cargo build --locked --release --bin miumiu`；
   - 嵌入 `target/release/miumiu` 为 `Contents/Helpers/miumiu`；
   - helper 不加 entitlements（`write_helper_entitlements` 在无 `cs.*` 键时不生成，S1）。
3. **universal 构建：** helper 架构须与 `nsh package --arch` 一致，universal 需 `lipo`（实施时确认 apple-ship 做法 [U]）。
4. **不用 NSH `macos.assets` 装 helper：** 它落在 `Resources/nsh/assets`，无 profile 流程下不签名，且 OTA TSX 包可追加资源目录，核心二进制只能来自代码签名保护的 bundle（S1）。

### 8.3 解析器

- **bundle 模式**（`current_exe` 位于 `*.app/Contents/MacOS/`）：只接受 `<bundle>/Contents/Helpers/miumiu`，要求存在、可执行、canonical 后仍在 bundle 内。不读 `MIUMIU_BIN`、`PATH`、`HOME`、仓库路径或 mtime（S2）。
- **开发模式**（非 bundle，如 `.nsh/rust/macos-host`）：先 `MIUMIU_BIN`，再仓库 `target/{debug,release}/miumiu`（编译期仓库路径仅限 `cfg(debug_assertions)`，不再烤进 release，S1）。
- **删除：** `miumiu-desktop` 候选、`Contents/Resources/miumiu`、同目录 `miumiu`、`PATH`、`~/.cargo/bin`、Homebrew（`host.rs:91-160` [R]）。

### 8.4 开发与测试

- **`nsh run` / `nsh dev`：** 先 `cargo build --locked --bin miumiu`（AGENTS.md 已记录）。dev 宿主退出时 `socketpair` 自动关闭，核心照样排空。
- **`nsh test` 与 `crates/miumiu-native/tests/desktop_mvp.rs`：** 用内存 `tokio::io::duplex` 接假 RPC 处理器，彻底移除 `axum` dev-dependency 和本地 TCP 端口分配，测试更快更稳。

### 8.5 签名与分发

- **分发渠道：** Developer ID + Hardened Runtime + 公证；不考虑 Mac App Store（`sandbox-exec` 与用户配置的 MCP/ACP 程序同 App Sandbox 不兼容，S3）。
- **签名顺序：** helper 与 App 由内向外签名，不使用 `--deep` 递归签名（S1、S2、S3）。

---

## 9. 退役与删除清单

以下旧入口与传输层全部删除：

1. **旧桌面宿主：**
   - `src/bin/miumiu-desktop.rs`、`src/transport/desktop/`；
   - `Cargo.toml:34-40` 及 `:112` 起的 `[[bin]] miumiu-desktop`、`desktop` feature 与 `nsh-*`、`miumiu-native` 可选依赖 [R]；
   - `.github/workflows/ci.yml:82-83` 的「Check desktop Cargo target」与 `tools/verify-architecture.sh:72-74` 的 `desktop` 套件 [R]。
2. **CLI 交互接口：**
   - `src/transport/cli.rs`、`src/transport/cli/chat.rs`、`src/transport/mod.rs`；
   - `src/main.rs` 中的 `chat`、`inbox`、`memory`、`session`、`mcp`、`skills`、`catalog`、`harness`、`service`、`config`、`reset`、`desktop` 子命令 [R]（`src/main.rs` 收敛为极简核心 RPC 宿主入口，`clap` 若仅需解析 `--rpc-fd` 也可一并评估精简）。
3. **本地 HTTP/JSON/SSE 服务端与客户端：**
   - `src/daemon/v2/`、`src/daemon/auth.rs`、`src/daemon/error.rs`、`src/daemon/service.rs`、`src/daemon/loop.rs` 中的 TCP/PID/HUP 逻辑；
   - 根包 `axum` 依赖（若无其他用途）；
   - `crates/miumiu-client` 中的 `reqwest`、`blake3`、`axum`（dev）、`connection.rs`/`daemon.rs`/`commands.rs`/`stream.rs` 中的 HTTP/SSE/能力证明/PID 文件代码；
   - `plugin-config` 中的 `daemon.port`、`daemon.authToken`、`run/miumiu.pid`、`memory-operator.capability`（`startup` 状态允许清理无用配置与路径）。

`crates/miumiu-native` 仍是工作区成员（`Cargo.toml:3` `members = ["crates/*"]` [R]），且移除 `reqwest` 后编译显著变轻；`cargo test --workspace` 照常覆盖。

---

## 10. 实施阶段

每步一个或几个可独立验证的提交。【并行】表示文件不相交，可在各自 worktree 进行。

| 步 | 范围 | 依赖 | 验证 |
| --- | --- | --- | --- |
| 1 | `crates/miumiu-client`：定义 `postcard` 友好的强类型协议（`ClientFrame`/`ServerFrame`/`Request`/`Response`/`StreamTopic`/`StreamEvent`/`RpcError`/`RawJson`），实现长度前缀帧编解码（16 MiB 上限）、多路复用器（请求 ID + 流 ID + `StreamCredit` 背压 + 取消）与 `socketpair` spawn 器；移除 `reqwest`/`blake3`/`axum`。单测覆盖全部类型 `postcard` 往返（确保无 `flatten`/`tag`/`Value` 失败）、大帧拒绝、流背压不阻塞控制请求、断连失败不重试。 | — | `cargo test --locked --offline -p miumiu-client` |
| 2 | `src/rpc/` + `src/main.rs`：实现核心 RPC 服务端与极简 helper 入口（`--rpc-fd`、`F_DUPFD_CLOEXEC` 到高位私有 fd、fd 0 `/dev/null`、`state_lease` `Busy` 专用退出码、`Recovery` 阶段 + `Request::ResetState`、`Setup → Ready` 切换、`Request::Shutdown`、socketpair EOF 生命线与独立 OS 线程看门狗）。进程级测试：通过 `socketpair` 启动真实 helper，覆盖握手、请求/流推送/取消、正常 `Shutdown`、父端关闭或 `SIGKILL` 后在看门狗上限内排空退出、`Busy` 退出码、不兼容旧库进 `Recovery` 后 `ResetState` 恢复。 | 1 | `cargo test --locked --offline -p miumiu` 相关测试 |
| 3 | 清理旧宿主、CLI 与本地 HTTP/SSE 层（§9）：删除 `miumiu-desktop`、`src/transport/`、`src/daemon/{v2,auth,error,service}` 与无用依赖/配置；同步 `AGENTS.md`、`CONTRIBUTING.md`、`.github/workflows/ci.yml`、`tools/verify-architecture.sh`、`docs/architectures/daemon-and-clients.md`、`docs/features/clients-and-daemon.md`。 | 2 | `cargo test --locked --offline --workspace`；`tools/verify-architecture.sh core profiles` |
| 4 | `crates/miumiu-native`：用串行监督器状态机替换 `OnceCell<Client>`（§7.1），接入 `RpcClient` 与 bundle/开发两模式解析器，暴露 `coreStatus`/`watchCore`/`restartCore`/`shutdownCore`/`resetState`，维护面向 TSX 的 JSON DTO 映射；将 `tests/desktop_mvp.rs` 迁到内存 `tokio::io::duplex` 假 RPC 服务。单测覆盖 `Busy` 交接重试与失败、非 `Busy` 早期退出直达 `Failed`、崩溃后不自动重启、重启换代丢弃旧代回调。 | 1、2、3 | `cargo test --locked --offline -p miumiu-native`；`tools/verify-architecture.sh core profiles` |
| 5 | `desktop/`、`locales/`：`quitRequest` + `setQuitRequestOptions({ system: true })`（含热重载重设）、重启服务动作、停止中提示、旧库 `Recovery` 确认重置流程与中英文文案。 | 4 | `mise exec -- nsh check`、`mise exec -- nsh test`、`cargo test --locked --offline -p miumiu-native --test desktop_locales`；`nsh run` 下手工验收 Cmd+Q、`kill -9` 宿主、重启服务 |
| 6a 【并行于 1–5】 | apple-ship：`Contents/Helpers` 嵌入目标（另一仓库）。 | Q1 | apple-ship 自身测试 |
| 6b | 本仓库 `apple-ship.toml`。 | 5、6a（或 Q1 备选） | `apple-ship ship --channel developer-id`；`codesign --verify --deep --strict --verbose=2`；`spctl --assess`；安装后冒烟：Finder 冷启动（无仓库）、Cmd+Q 后 `pgrep miumiu` 为空、`kill -9` App 后看门狗上限内核心退出、登出、重启服务、双开报错 `Busy` |

第 6b 步同时测量冷启动到握手完成耗时、包体积、退出延迟，并据此校准 §7.3 的预算。

---

## 11. 风险与改判条件

### 11.1 风险

| 风险 | 状态与应对 |
| --- | --- |
| `postcard` 非自描述导致未来新增字段误用 `#[serde(flatten)]` / `#[serde(tag = ...)]` / `serde_json::Value` | 已知（[R]）。第 1 步为所有 `ClientFrame`/`ServerFrame` 变体建立全量 `postcard` 往返单测，任何不兼容属性在编译/单测期立即暴露。 |
| 高频流输出在单连接上阻塞控制请求（队头阻塞） | 通过每帧上限（16 MiB）、按 `stream_id` 发放 `StreamCredit` 背压、写队列优先调度控制帧缓解；若未来单次媒体传输超过 16 MiB 再加分块流。 |
| JS 引擎卡死时 Cmd+Q 无效（`quitRequest` 取消了默认终止，处理器不会运行） | 已知，用户 Force Quit 后由 `socketpair` EOF 收尾。NSH 是否有不经 JS 的退出兜底未查 [U]。 |
| 父进程其他线程在 `socketpair()` 与设 `FD_CLOEXEC` 之间 fork/exec 继承连接端，导致不触发 EOF | [INF]。macOS 上使用带锁保护或 `socketpair` 后紧跟 `fcntl(F_SETFD, FD_CLOEXEC)`（与单线程启动阶段或 spawn 锁协同），第 2 步测试覆盖「父进程另有子进程」场景。 |
| 看门狗 `exit` 绕过 `kill_on_drop`，残留工具子进程组 | 已知（§7.4）。 |
| Finder 启动时 `PATH` 很短，MCP stdio 配置需要绝对路径 | 与现状相同，写进用户文档（S3）。 |
| `apple-ship` universal 构建与 helper 架构对齐 | 待第 6b 步验证 [U]。 |

### 11.2 改判条件

- **未来需要外部 CLI 或第三方本地工具接入：** 不改变进程隔离与 Typed RPC 契约；在核心增加一个 `0600` 命名 UDS（`run/miumiu.sock`）监听入口复用同一套 `postcard` 帧处理器，并按需重新引入 `Attached` 连接模式。
- **未来需要跨 Cmd+Q 的无人值守后台工作：** 增加用户主动开启的 `SMAppService` LaunchAgent（方案 E），运行同一个 helper 二进制并开放命名 UDS。
- **若 `postcard` 与 TSX DTO 双套映射成本超出收益：** 仅替换帧层编解码为 `rmp-serde`（MessagePack），不改传输、状态机或打包架构。
- **若 NSH 未来提供 pre-main 分派入口或原生支持 Helpers 打包签名：** 重新评估方案 B 或简化 §8。

---

## 12. 参考

### 本仓库（`872af387`）

- **待替换的现行协议与客户端：**
  - `crates/miumiu-client/{Cargo.toml,src/{lib.rs,commands.rs,connection.rs,daemon.rs,wire.rs,session.rs,stream.rs,desktop_layout.rs}}`
  - `crates/miumiu-native/src/{host.rs,lib.rs,v2.rs}`、`crates/miumiu-native/tests/desktop_mvp.rs`
  - `src/daemon/{loop.rs,service.rs,setup.rs,auth.rs,error.rs,v2/{mod.rs,control.rs,streams.rs}}`
  - `src/transport/{cli.rs,cli/chat.rs,desktop/mod.rs}`、`src/bin/miumiu-desktop.rs`、`src/main.rs`
- **保留的核心与存储：**
  - `src/composition/{application.rs,reset.rs}`、`crates/mmdb/src/store_format.rs`
  - `crates/miumiu-core/src/{model.rs,llm.rs,mcp.rs,entry.rs,tool.rs,session.rs}`、`crates/plugin-config/src/config.rs`
  - `src/tools/process.rs`、`src/mcp/client.rs`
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
- **先例**（均为席位转述）：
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
