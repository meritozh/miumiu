# 组合根与生命周期

`src/composition/application.rs` 的 `Composition` 持有内核、模型路由、工具宿主所需的服务和后台任务。`Drivers` 汇集执行所需的端口，定义见 `src/kernel/mod.rs`。启动顺序决定服务不可用时会影响哪些路径。

1. `start_with_alignment` 读取配置和默认授权，建立模型注册表（初始状态为 `Detecting`）、沙箱、工具、技能和提示，调用 `bindings` 组装驱动。默认 `FactCard` 由 `Composition::start` 注入。见 `src/composition/application.rs`、`src/composition/tools.rs`。
2. `start_kernel` 先校验格式并独占打开数据库，再连接通用 MCP、同步工具并启动内核。同步或内核启动失败会尝试断开 MCP。见 `src/composition/application.rs`、`src/composition/reset.rs`。
3. `start_background` 跟踪 Magpie 刷新、MCP 重连、获授权的记忆维护，以及配置和授权同时存在时的本体发现。慢速本体握手不阻塞启动。见 `src/composition/application.rs`、`src/composition/application/tests/ontology.rs`。

## 网关生命周期

生产入口 `src/rpc/host.rs` 创建 `Upstream` 并交给核心。私有 RPC 协议版本为 12。打开会话时，`Options.memory` 默认为 `profile`，选择 `off` 会移除记忆授权。`Head.memory` 表示冻结的会话授权是否包含 `knowledge/memory`，模型能否读取记忆还取决于路由信任和智能体类型。记忆列表携带合并成员 ID，详情返回成员内容与提议版本是否仍有效。撤销合并携带操作 ID 和预期修订号。审批请求携带结构化的操作类型、动作、正文、路径、原因和会话授权能力。旧记录缺少详情时展示原描述。内置会话通过 `Head.route` 暴露默认或固定的模型与推理强度，外部会话的路由为空。输入框的内置模型选择只用于打开固定路由的会话或分支，设置页通过 `UpdateSettings` 保存聊天默认路由。引导状态查询不访问网关，`ProbeMagpie` 可在引导或就绪阶段试连，结果只返回给调用方。测试通过 `Upstream::fixed` 注入离线模型与连接函数。

外部会话通过 `SetAgentOption` 按选项 ID 保存选择。桌面端传入 `{option, value}`，其中 `value` 为 `{choice: string}`、`{toggle: boolean}` 或用于清除选择的 `null`。内置会话返回 `InvalidInput`。成功返回 `Unit` 后，桌面端重读会话列表，从 `Session.agentOptions` 获取已保存的选择。智能体实际确认的值来自[轮次记录](execution-and-llm.md#acp-轮次)。

启动无需等待模型发现。后台任务立即刷新，随后每 30 秒刷新一次。`RefreshModels` 触发同一条发布路径。手动和定时刷新串行执行，配置重载会使正在进行的旧请求失效。地址和密钥未变时，刷新失败会保留上次成功的列表并报告错误。更换地址或密钥会清空旧列表。网关状态或列表变化时推进设置修订号，客户端据此重新读取快照。任务随核心一起取消。

## 会话边界

`src/composition/application/session.rs` 将项目、工作区、模式和模型选择转换成 `OpenSession`。`crates/miumiu-core/src/profiles.rs` 定义 standard 修订 4。授权快照决定可选能力，可信路由与记忆授权共同决定 `disclose_memory`。外部智能体和委派子会话关闭个人记忆披露，见 `src/kernel/tree/children.rs`。

`prepare_session` 只为获授 `workspace/read` 的内置智能体加载 `AGENTS.md`。项目工作区包含会话目录 `cwd` 时，以项目工作区为根，否则以 `cwd` 为根。`src/prompt/agents.rs` 将沙箱重新绑定到该根，逐级向下检查到 `cwd`，用文件工具共用的 `jail` 和 `open_regular` 读取。越界和受保护的目标会被拒绝，单个文件读取失败不影响会话打开。

内核把工作区指令冻结在 `SessionHead` 的系统提示中，把有序的相对路径与读取状态冻结在 `SessionSpec.agents_files` 中。`mmdb-v10` 旧记录缺少该字段时按空列表解码。热分叉和内置子会话继承两者，冷分叉重新执行 `prepare_session`。外部 ACP 会话不加载文件，委派给外部智能体时也会清空列表和系统提示。

### 会话搜索

桌面端通过 `SearchSessions` 传入 `query` 和可选的 `limit`（默认 20，范围 1–50）。查询去除首尾空白后须为 1–256 字节，最多使用 16 个不同词项。返回的 `hits` 只含根会话 ID、标题是否命中全部词项和可选的正文摘录。候选扫描超出预算时 `truncated` 为真，仅达到返回条数上限不会设置该标志。侧边栏按 ID 关联当前会话列表，收到会话变更通知后重新查询，丢弃过时应答。见 `src/rpc/sessions.rs`、`src/rpc/view.rs` 和 `desktop/src/store.ts`。

### 会话能力查询

协议 9 从 `Bootstrap` 移除 `mcp` 和 `skills`。桌面端按需发送 `Request::SessionCapabilities { session_id }`，核心返回 `Response::SessionCapabilities(Box<SessionCapabilities>)`。客户端解包后，原生方法 `sessionCapabilities` 将同一份领域快照编码为 JSON。`agent` 以 `builtin` 或 `external` 为外部标签。见 `crates/miumiu-core/src/capabilities.rs` 与 `crates/miumiu-client/fixtures/desktop.json`。

协议 11 为 `BuiltinCapabilities` 增加固定的 postcard 字段。桌面端的 `agent.builtin.agentsFiles` 只包含冻结的相对路径和状态（`loaded`、`tooLarge`、`refused`、`unreadable`），没有记录时返回空数组。查询不会重读 `AGENTS.md`，也不传输正文或符号链接的目标路径。

`Composition::session_capabilities` 将会话冻结的授权、工具定义与当前模式、宿主工具清单对照。查询不触发模型调用、服务发现或工具注册。MCP 只传服务名、连接状态、工具名及状态，不传连接错误文本、配置或工具 schema。已加载技能的来源只给出包目录，不传指令正文或脚本路径。被拒绝的技能单列来源和原因。外部智能体只报告外部配置名及其是否仍存在，共用的会话授权、模式与记忆状态独立返回。见 `src/composition/application/capabilities.rs`、`src/skills/mod.rs` 和 `src/mcp/client.rs`。

## 停机

`shutdown_shared` 取消宿主令牌，关闭并等待任务跟踪器，检查组合根与内核是否仍被持有，再关闭内核、断开通用 MCP。若后两项均失败，保留两份错误。RPC 服务先停止接收请求并回收任务，释放顺序见 `src/rpc/server.rs`。停机实现见 `src/composition/application.rs`。
