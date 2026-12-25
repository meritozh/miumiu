# Daemon 协议与客户端架构

MiuMiu 严格分离**控制面（客户端）**与**数据面（daemon 与存储）**。每个数据根目录仅允许一个 daemon 实例持有 `Runtime` 外观与 MMDB 租约；桌面端与 CLI 均经由受认证的本地 HTTP + SSE 协议访问，`DaemonClient` 永不降级为嵌入式 `Runtime`。

## 控制面鉴权与安全边界

实现见 `src/daemon/server.rs` 与 `src/daemon/client.rs`：

1. **监听者身份挑战（免凭证泄露）**：客户端发送任何凭证前，先向 `GET /health` 发送新鲜的 `x-miumiu-health-nonce`（禁用 HTTP 重定向），并用本地 `0600` 能力令牌校验 daemon 返回的 keyed `x-miumiu-identity-proof`、API 版本与数据根目录。未通过校验的监听进程直接拒绝。
2. **本地能力与版本校验**：所有非 `/health` 请求均需携带每安装独立的 `0600` 本地能力令牌；客户端控制、聊天、上下文、图与工作流路由同时校验 API 版本头；配置了 `daemon.authToken` 时叠加 Bearer 令牌校验。
3. **单一本地能力**：所有非 `/health` 路由（包括 `/v1/memories` 与清除会话）使用同一份 `state-v2/memory-operator.capability`（无符号链接创建、`0600` 权限），没有额外的特权凭证。

## HTTP 与 SSE 路由总览

| 分组 | 主要端点 | 说明 |
| --- | --- | --- |
| 生命周期与引导 | `GET /health`, `GET /v1/bootstrap`, `GET /v1/setup/status`, `POST /v1/setup`, `POST /v1/setup/skip`, `GET/POST /v1/settings` | 身份校验、启动引导、设置读写与模型注册表热重载（配置文件改动通过 `SIGHUP` 重载）。 |
| 实时事件流 | `GET /v1/events` | 带单调序号的多路复用 SSE，推送会话、`topic_updated`、项目/会话变更与 harness 状态；落后或断连客户端收到 resync 信号后从 `GET /v1/sessions/{session_id}` 重载快照。项目与会话列表的变更走 `ControlEvents`（`src/runtime/control_events.rs`，组合根创建）：HTTP 处理器与后台的过期都用 `sessions_changed()` 推送当前的会话列表（至多 100 个）。审批：账本在提交之后比较这次事务前后尝试里等待的审批，广播开始与停止等待的（`AttemptLedger::subscribe_approvals`，提问、主人的回答、过期、目标变了、尝试停下或交接都在这一处）；会话的流只收根会话是自己的那些，推 `approval_requested`（与 `/v1/approvals` 里同一个视图）与 `approval_resolved`（`id`、`decision`，没回答就结束的没有 `decision`），每条后面跟一个 `approvals_changed`，别的会话的流只收 `approvals_changed`。daemon 的图操作（`/graph/runs/{id}/*`）前后有一个改变了停在审批节点上的图运行时，也经 `ControlEvents` 推 `approvals_changed`。落后的流收到 `resync_required`，客户端连同 `/v1/approvals` 一起重读。以 `harness=true` 订阅的流每秒读一次会话的 harness 视图，变了才推 `harness_changed`；读不了（例如任一会话开着的租约解不出来）时这一秒不推，同一个错误只记一条警告，流照旧，读得出之后推这期间的变化。 |
| 项目、会话与话题 | `POST /v1/projects`（列表随 `/v1/bootstrap` 与 `projects_changed` 下发）, `PATCH/DELETE /v1/projects/{project_id}`, `GET/PATCH /v1/sessions/{session_id}`, `GET /v1/sessions/{session_id}/topics`, `PATCH /v1/sessions/{session_id}/topics/{topic_id}`, `POST /v1/sessions/{session_id}/clear\|history\|fork`, `GET/POST /v1/sessions/{session_id}/purge` | 项目管理、分页会话快照（`nextCursor`）、话题管理、历史截断重提与分叉；清除会话的预览与带摘要的确认（`src/daemon/purge.rs`，语义在 `src/runtime/session_purge.rs`）。会话没有删除路由，去掉一个会话就清除它。 |
| 对话与路由 | `POST /chat`, `POST /chat/new`, `POST /chat/{session_id}/cancel`, `POST /v1/models/chat-route`, `GET /v1/workspace/files` | 幂等聊天提交与 SSE 流式响应（受理不限并发；同时跑的轮次由会话队列的轮次名额限定，见执行文档的「队列与纠偏」）、显式取消、实时模型/推理强度切换、按会话或话题解析工作区文件。轮次运行期间，聊天流也带根会话是本会话的审批事件（`approval_requested`、`approval_resolved`，订阅在轮次开始之前；轮次结束时已经排着的审批事件先于 `done` 或错误发出），客户端读成 `AgentEvent::ApprovalRequested`/`ApprovalResolved`；轮次自己从不发这两个事件。 |
| 上下文与记忆 | `POST /context/read`, `GET /v1/sessions/{session_id}/runs/{run_id}/working-context`, `GET/POST /v1/memories`, `GET/PATCH/DELETE /v1/memories/{id}`, `POST /v1/memories/clear` | 源码分页、工作上下文检查、记忆的列出/查看/手写/改写/遗忘/清除（`src/daemon/memories.rs`，语义在 `ContextCoordinator`）。 |
| 持续工作 | `/v1/work-items*`, `/v1/attention`, `/v1/sessions/{session}/goals` | Work 列表、创建、版本化命令、事件/输入/待决关注/交付/周期/产物读取。 |
| 执行 Harness | `/v1/harness/*`, `/v1/sessions/{session}/harness`, `/v1/sessions/{session}/receipts/{message}` | 候选检查、只读审阅提交、回执与事件查询、Attempt 控制/观测、产物读取与本地 Profile 保存。会话的 harness 视图带 `settings`（`SessionHarness`：偏好的 profile 与轮次没指定时要的 `runtime_mode`、`interaction_mode`）；`POST` 只收已有的聊天会话（与 `/chat`、`/v1/events` 一样，不认识的 id 返回 404、什么都不存），是补丁（`SessionHarnessUpdate`）：给出的设置取新值，`null` 清除，没给的不变；补丁给出的 profile 不认识时返回 400、什么都不改（只查补丁给出的：偏好的驱动之后被关掉，例如去掉了 `codexAppServer`，只改模式的补丁照样生效），回应保存后的设置。视图的 `awaiting_reconciliation` 是主人在这个会话里对账的尝试：`{ key, child }`，尝试的键与它是不是子调用的（子会话里的尝试为真，桌面端据此说明这是对委派的子 Agent 的核对）；`AttemptLedger::awaiting_reconciliation` 按开着的租约列出所有待对账的尝试，daemon 取会话自己的与子会话的（`RuntimeStore::root_session` 是这个会话，与审批一样），一次一个，子尝试在前（父级做了什么取决于它）。会话自己的尝试的轮次一直开着、占着会话的租约，之后的消息留在队列里等，不开始、也不被 `session_busy` 挡下，对账关闭那一轮之后才开始，`latest` 在这期间仍是待对账的那一轮；子尝试占着它写过的工作区，同一工作区里要写的尝试以 `workspace_busy` 被挡；它变了也推 `harness_changed`。视图的 `queued` 按队列顺序列出会话里等着开轮次的输入（`QueuedInputView`：输入的回执 `receipt` 与 `waits_for`），等的原因由 daemon 算一次，客户端只渲染：不在队首的是 `earlier_input`；队首的，会话自己有待对账的尝试时是 `reconciliation`（带键），上一轮的结果在等投影重试时是 `projection`（与 `awaiting_projection` 相同的字段），上一轮还在跑时是 `running_turn`（带 run id）；都不是时，所有会话共用的轮次名额都在用是 `turn_slot`（等一个名额空出来），否则是 `open_turn`：会话里还开着一轮不是队列开的（客户端直接调用的工具、图的一步）。队列只在会话没有开着的轮次时才等名额，所以有空名额还在等，就是在等这样一轮；视图不读 MMDB，说不出是哪一轮，队首的输入正要开始的那一刻也这样读。名额都在用、会话里又开着这样一轮时，视图说 `turn_slot`，其实它先等那一轮结束。`awaiting_projection` 是会话里结果已决定、还没写进对话的那一轮，在有输入等在它后面时给出：键、按账本记的失败次数 `failed`（被催的尝试不算）与上限 `allowed`、下次尝试的时间 `next_try_at_ms`、这个 daemon 里最近一次尝试的开始时间 `tried_at_ms`、是否正在放弃 `abandoning`，以及最近一次的错误 `last_error`（经 `sanitize_error_str` 去掉路径与密钥，截到一个传输字段的长度）。它从投影重试的内存里读（`AttemptCoordinator::awaited_projection`，按会话的队列最近开始的那一轮找），视图照旧同步、不读 MMDB；之后开始的轮次说明前一轮已经关上，所以只认最近开始的那一轮。重试记下的「有输入等过它」不随输入撤回清除，视图因此还要求会话的队列里有等着的输入：等着的消息被撤回之后（主人在 `miumiu chat` 里按 Ctrl-C；或 daemon 重启，启动时 `restore` 先把保持交给重试、看到重启前排队的输入就催它，`recover_chat_queue` 随后撤回那些输入），`awaiting_projection` 不再给出，再有消息排进来又给出。只走 HTTP/SSE，不存。`/v1/events` 的变化令牌带上 `queued`（序号与 `waits_for`）与 `awaiting_projection`，保持单独变化（例如一次尝试失败）也推 `harness_changed`。主人对等投影的那一轮有两个出口，请求体都是尝试的键（`AttemptKey`）：`POST /v1/harness/attempts/retry-projection`（「现在重试」）让重试立即一试，与等着的消息催它一样（离上次尝试至少 5 秒，不计入 12 次），回应 `{key}`；`POST /v1/harness/attempts/abandon-projection`（「不等了」）先不计次数地再试一次，写进去了回应 `{key, outcome: "saved"}`，否则那一轮以失败结束、不带回答，原因写「the owner stopped waiting for it」加经 `public_error` 清洗、截短的最近错误，回应 `{key, outcome: "given_up"}`；那一轮已经带着回答关上时（实时收尾关了轮次、确认失败）回 409「the reply is already in the conversation」，run 记录保持原样；放弃本身失败时回 500（「harness storage unavailable」），重试随后接着收尾。重试没有为这个确切的键保持投影时（别的会话的、过期的键，或已经写进去、已经放弃的），两者都回 404。会话保持着这样一轮时，直接调进这个会话的工具调用（`POST /v1/tools/execute`）同样被 `SessionBusy` 挡下、得到 409，那一轮结束之后用同一个 `operationId` 重发；不归 Work 的图在这个会话里的节点执行开不了轮次，以 `context_write` 失败（见 [运行时与存储](runtime-and-storage.md) 的上下文一条）。主人对账走 `POST /v1/harness/attempts/reconcile`（`miumiu_contracts::harness::ReconcileRequest`：尝试的键、`settled`/`failed`/`cancelled` 之一与一段说明）：daemon 以尝试此刻的控制修订号发 `reconcile` 控制，actor 记为 `owner`，被别的控制抢先推进修订号时重读再发；尝试已不待对账时 404，`settled` 而尝试没有可留下的回答时 409（尝试照旧待对账），说明为空或超过 8 KiB 时 409；成功回应 `{key, phase}`。控制先提交、再把结果投影进轮次，投影失败时对账已经记下，照样回应成功，投影留待下次启动重放（记一条警告）。 |
| 审批 | `GET /v1/approvals`, `POST /v1/approvals/{id}` | 等主人回答的一切（`src/daemon/harness.rs`）：运行中尝试的未答且未过期的审批（账本扫描开着的租约，只有运行中的尝试会提审批，它到结束前都持有租约），按过期先后排；之后是停在审批节点上、不归 Work 的图运行（归 Work 的图经 Work 的待决问题问主人，`/graph/runs/{id}/approval` 也不受理它）。每项带一个在所有待处理里唯一的 12 位 `id`、它所在的会话、回答它的根会话（子会话链最上面的会话，`RuntimeStore::root_session` 沿子会话的主人行上溯；不是子会话的会话是自己的根）与来源：`attempt` 带尝试的键、审批 id、请求的类别、所属的 Work 与过期时间，`graph` 带图运行与节点。客户端只按 `id` 回答：`POST /v1/approvals/{id}` 带 `{decision}`，daemon 在当前列表里找到它（不在就 404），尝试的审批以尝试此刻的控制修订号与账本里的动作摘要发 `decide` 控制，被别的控制抢先推进修订号（`scope_changed`）时重读再发；图的审批走 `/graph/runs/{id}/approval` 同一条路径，只取同意或拒绝（其余 400）；回应 `ApprovalResolution`。id 钉住动作：账本不让同一个审批 id 换参数。线上类型在 `miumiu_contracts::approval`。 |
| 工作流与图 | `/graph/runs*` | 图运行的查看与控制（取消、挂起、恢复、审批、效果核对）。图由持续工作创建（聊天的 delegate 改为子调用，不再建图）。 |
| 工具与系统观测 | `/v1/tools/execute`, `/v1/catalog*`, `/v1/logs` | 直接调用工具（每次操作自成一轮，重试按 MMDB 历史回放结果；会话里另一轮开着时 MMDB 拒绝开轮次（`TurnViolation::SessionBusy`），`ApiError::context` 把它答成 409，调用没写入、工具没执行）、模型清单维护与最近聊天轮次检视。 |

- **未启用能力显式拒绝**：当前 Bundle 或 profile 未启用的可选能力端点统一返回 `feature_unavailable`，不构造隐式兜底服务。
- **引导态平滑切换**：未初始化配置时，`src/daemon/setup.rs` 在绑定端口上提供引导服务；配置落盘后保留同一监听套接字直接移交生产路由，无需客户端重连新端口。

## macOS 桌面端架构（NSH + `miumiu-native`）

```text
desktop/App.tsx + desktop/src/{store.ts, bridge.ts, components/*}   (NSH 0.10.0 TSX)
        |
        | JS <-> Native module `"miumiu/native"` (declared in nsh.json)
        v
crates/miumiu-native/src/{lib.rs, daemon.rs, host.rs}
        |-- DaemonHost trait (test seam; overrideable via install_host)
        |-- LocalDaemonHost (default: discovers or spawns local `miumiu` daemon)
        `-- DaemonHttpClient (authenticated HTTP + SSE, attachments, image data URLs, macOS pick/open/clipboard)
        |
        | HTTP + SSE (127.0.0.1:<port>)
        v
miumiu daemon (`src/daemon/server.rs`)
```

- **解耦设计**：`crates/miumiu-native` 不依赖根包 `miumiu`，通过 `DaemonHost` trait 解耦宿主发现/拉起逻辑。使用 `nsh run` / `nsh dev` 启动时，默认 `LocalDaemonHost` 按 `MIUMIU_BIN`、当前可执行路径或 `target/{debug,release}/miumiu` 查找并按需拉起本地 daemon；通过 `cargo run --features desktop --bin miumiu-desktop` 或 `miumiu desktop` 启动时，由 `src/transport/desktop/mod.rs` 注入宿主桥接。
- **状态与视图**：所有持久化会话、项目、话题、记忆、模型路由与设置均以 daemon 为单一事实源；`desktop/src/store.ts` 持有前端响应式信号，通过 `/v1/bootstrap`、分页会话快照与 `/v1/events` SSE 保持同步。主区显示什么由 `mainPanel`（聊天、设置、记忆）决定；记忆视图（`components/MemoriesView.tsx`）打开时读 `/v1/memories`，清除会话的确认框（`components/PurgeDialog.tsx`）读清除预览。显示用的文字规则（清除阻碍、记忆来源、出处）在 `memoryLabels.ts`，审批卡片的（请求的类别、等到几点、可选的回答）在 `harnessLabels.ts`，daemon 拒绝的状态码由 `daemonError.ts` 从原生客户端的错误文本里取出。
- **审批**：`store.ts` 的 `approvals` 是所有会话里等主人回答的请求：启动时与收到 `approvals_changed`、`resync_required` 时整体重读 `/v1/approvals`（只有最后一次读取生效），其间由 `streamEvents.ts` 的纯函数按 `id` 应用两条流上的 `approval_requested`、`approval_resolved`（同一事件从会话流与聊天流各来一次，只列一次；没列着的解决不改变什么）。卡片（`components/ApprovalCards.tsx`）是根会话为当前会话的那些，回答经 `MiuMiuNative.answerApproval` 按 `id` 发出。原生一侧的 `DaemonHttpClient::approvals`、`answer_approval` 用 `miumiu_contracts::approval` 的类型收发：应用交来的回答先按 `ApprovalAnswer` 解码（未知字段被拒），daemon 的回应按 `ApprovalList`、`ApprovalResolution` 解码，形状不符就报错，不交给 TSX。
- **会话的 harness 设置**：`sessionHarness` 是当前会话的 harness 视图（`GET /v1/sessions/{id}/harness`，随会话一起读；会话流以 `harness=true` 订阅，`harness_changed` 推来新的视图，事件按订阅它的会话核对），`harnessDecision` 是按会话设置向 `/v1/harness/candidates` 取的路由决定（设置变了、主人改了设置或打开 harness 选择器时重读，只有最后一次读取生效）。模式与 harness 选择器在 `components/HarnessControls.tsx`，回退的说明由 `harnessLabels.ts` 的纯函数从路由选中的候选与会话偏好的候选算出（偏好的没被选中时说它为什么跑不了、选中的按哪一档运行；停用的驱动不在候选里）。原生一侧的 `update_session_harness`、`harness_candidates` 按 `SessionHarnessUpdate`、`HarnessSelection` 解码应用的载荷，按 `SessionHarness`、`RoutingDecision` 解码回应；会话的 harness 视图（`SessionHarnessView`）不在 contracts 里，照旧经通用的 `daemonRequest` 读。
- **对账**：视图的 `awaiting_reconciliation` 有值时，`components/ReconcileCard.tsx` 显示对账卡片（`streamEvents.ts` 的 `waitingForReconciliation` 从视图取出尝试的键与它是不是子调用的，形状不符的丢掉），子调用的尝试用另一套标题与说明（委派的子 Agent 最后怎样了）。卡片按尝试的键各建一张表单，对账时发表单自己的键，视图换成另一个键时说明框随新表单清空；主人的结果与说明经 `MiuMiuNative.reconcileAttempt` 以 `ReconcileRequest` 发给 `POST /v1/harness/attempts/reconcile`，之后重读会话；daemon 的拒绝原因经 `daemonError.ts` 的 `refusalReason` 原样放进本地化的提示里。
