# 本地持续工作

用户可在对话中显式交办研究或编码任务。每件 `Work` 拥有独立的 Work ID、目标约束、资源授权、执行记录与版本化交付，关闭桌面或 CLI 客户端后仍由 daemon 持续推进，并可在桌面端或 CLI 随时查看进度、补充约束、暂停、审阅交付或继续修订。

## 启用条件

- 编译期需包含 `feature-work`（`StandardBundle` 与 `ResearchBundle` 默认包含）。
- 运行期当前 agent profile 需授予 `orchestration/work`（`standard` 与 `research` 默认 revision 2 模板已包含）。

## 生命周期与用户操作

| 操作 | 行为 |
| --- | --- |
| **建立或补充** | 仅持有当轮用户原文、消息身份、焦点 `Topic` 与冻结快照的前台聊天可调用 `work_intake`。同一目标的明确扩展按 `expected_revision` 增量修订授权；独立可交付目标新建关联 `Work`；归属存在实质歧义时向用户澄清。 |
| **查询上下文** | `work_query` 读取当前对话在消息之前已呈现的 `Work`、问题与交付版本，不触发执行，也不改变关联或自动授权。 |
| **暂停、答复与取消** | 暂停阻止新派发，已获准的在途结果允许结算；控制命令携带操作身份与预期修订，重复提交可幂等查回原回执。进入待答复（`NeedsAnswer`）或待审阅（`Reviewable`）时释放执行槽。 |
| **审阅与验收** | 研究工作默认需人工验收（也可事先约定交付即完成）。报告收取、完成条件满足与人工接受分别记录，验收必须绑定用户已看到的精确周期、规格与交付版本。 |
| **完成后跟进** | 单纯解释或查询保持 `Work` 为已完成状态；显式要求修订原目标（`resume=true`）开启新一轮次，历史交付与验收记录完整保留。 |
| **通知与导出** | 待决问题、当前交付与恢复事实进入收件箱，并同步刷新关联 `Topic` 的待决状态；导出产物或原文前校验固定版本的长度与 BLAKE3 摘要，且不覆盖已有文件。 |

## 对话绑定与隔离授权

- **话题级关联**：对话与 `Work` 的关联按 `(session_id, topic_id)` 持久保存在 `runtime.work_dialogue_v2`，单个 `Topic` 可关联 `0..N` 件 `Work`。
- **研究授权**：可显式限定允许读取的本地来源目录与精确 HTTP 来源；不从模糊请求自动推断目录或网络权限。
- **编码授权**：受信任项目的编码工作在独立 Git 副本中修改文件，并按需显式授予宿主 shell；文件工具路径约束对对应工具强制生效。授予 shell 就是长期同意：回合在自己 worktree 里的 shell 不再逐条审批（`plan` 的回合仍看不到它）。这个 shell 在 `sandbox-exec` 下运行：可以读写自己的 worktree（Git 与构建照常），读写不了数据目录里的其它内容与凭据目录（`~/.ssh` 只读），环境变量只有白名单与 config 的 `shellEnv`（见[客户端与 daemon](clients-and-daemon.md)）。MiuMiu 每次效果之后用 Git 扫描 worktree，这个 Git 也受同样的约束，所以 shell 写进仓库配置的命令（例如嵌套仓库的 clean filter）被它执行时，同样碰不到这些内容；没有能用的 `sandbox-exec` 时编码 Work 建不起来。所以在聊天里经 `work_intake` 授予 shell 只限跑命令不询问的轮次（`full-access`）；跑命令要询问的轮次建带 shell 的 Work 会被拒绝，这时经 Work 表单或 CLI 授予。
- **运行模式**：Work 回合无人值守，不指定模式时跑 `auto-accept-edits`。回合在任何模式下都看得到授权里的全部工具，由闸门决定问什么：`work_graph` 的每个工具步骤与回合自己的工具调用一样过闸门，会询问的步骤在回合的尝试上等主人审批（拒绝或过期时这一步失败、不执行），审批、执行意图与回执都记在回合的尝试上；`delegate` 委派的一步是这个回合尝试的子调用，在自己的子会话里跑，模式不宽于回合，工具是委派时列出的那些：会询问的工具在这一步自己的尝试上等主人审批，在 Work 的会话里回答（例如 `approval-required` 的回合委派的项目编辑），授权里的 shell 照样不问（O1）；这一步用的模型调用照常算进 Work 的预算。取消回合或暂停 Work 时，委派的这一步随之取消，它等着的审批作废，不会在回合停下之后再执行。这一步的结果说不清时（例如它的命令超时，或它写过文件之后失败），Work 照旧问你这一步有没有发生，这一步自己的尝试也等你核对，并占着 Work 的工作副本：只回答 Work 的问题时下一个回合会因工作区被占而失败，还要在 Work 的会话里（或用 `miumiu harness … reconcile`）核对这一步，之后才继续。在聊天里经 `work_intake` 建的 Work 不比建它的那一轮宽：`plan` 的聊天轮次建的 Work 冻结为 `plan`，`approval-required` 的冻结为 `approval-required`；CLI 与 Work 表单可以直接设模式，受 `maxRuntimeMode` 约束。
- **能力衰减与独立账本**：`Work` 派生的子 Agent 与工作流图只能按授权收缩能力，所有模型调用、工具结果与预算消耗均归属到具体 `Work`，不因共享知识或目录而混淆。子 Agent 收到的工作输入作为带来源的 Notice 传递，无法替用户扩大授权。

## 并发槽与重启恢复

- **并发限制**：`work.maxActiveWork` 默认为 `1`，可在配置中设为 `1..=4`。每个执行槽承载该 `Work` 的根 `Run`、子执行与阻塞作业，资源排空后释放。
- **确定性恢复**：daemon 重启时从持久事实评估每件未完成 `Work`，仅在证明安全时才继续开启新 `Run`。人工暂停、等待审阅、存在效果未知写入、授权收紧或工作副本被人工修改时保留等待并等待核对（`NeedsRecovery`）。`work_graph` 的编辑步骤正在等审批时 daemon 重启，这一步也按效果未知请主人核对，尽管它还没获准执行。
- **格式栅栏**：`Work` 数据带格式标记，即使配置关闭工作能力，daemon 启动时也会先校验格式一致性。

## 操作入口

- HTTP 控制面：`/v1/work-items`、`/v1/work-items/{id}`、`/v1/work-items/{id}/commands|events|inputs|attention|deliveries|cycles|artifacts|content`、`/v1/attention`、`/v1/sessions/{session}/goals`。
- CLI：`miumiu work ...`（创建、查看、控制命令、事件/交付/产物读取与导出）。
