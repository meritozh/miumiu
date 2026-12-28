# H 线之后的修正：计划（2026-12-25）

本文是 [H 线设计](2026-12-h-line.md) 收尾之后的修正计划，遵循[项目开发准则](../../CONTRIBUTING.md)。对象是[路线图](../plans/2026-12-roadmap.md)「已知问题（未修）」里 H 线留下的几条，以及主人 2026-12-25 对 H 线设计 §11 第 10 条与相关问题的答复。行号按本文写作时的 HEAD（`dd523b2`）；落实时先按符号重新定位，行号会随前面的步骤移动。

做法：四条轨道各由一个只读的设计者对照代码写出设计，再经一次独立的对抗评审；协调者逐条裁决采纳哪个做法、评审的哪些修正，本文记下裁决的结果。以后的步骤只读本文：本文与代码不一致时以代码为准，做最窄的正确选择，在同一个提交里改本文，并记为出入。

标注沿用 H 线设计：【推断】推理得出；不加标注的事实都读自代码。

**状态（2026-12-26）：F0 到 F7 与 F7 之后终审的 G1 到 G4 都已提交，本线做完；G 步评审留下的小处由 H1 收尾，H2 让文档与 CLI 说明照 G1 到 G4 与 H1 改准（§6）。** 各步的提交见 §6；剩下的情形列在路线图「已知问题（未修）」，见各轨道的「剩下的与推迟的」；本线没有改持久形状，`miumiu-runtime-v5` 与 `mmdb-content-v5` 照旧冻结（§6 的 F7，G1 到 G3 见路线图「F7 之后的终审做完」一条）。（2026-12-26 补记：本线之后两个格式号随 fjall 从 2 升到 3 升到 `miumiu-runtime-v6` 与 `mmdb-content-v6`，形状没变，主人要再 `miumiu reset` 一次，见路线图进度末尾 fjall 一条。）

## 0. 决定

### 0.1 主人的决定（2026-12-25）

- **O8**（H 线设计 §11 第 10 条：agy 的 `default` 不是每个编辑都问）：「接受为风险」，即选项甲。主人选的那个选项写的是：与 Codex 的暴露一样，记为已知的、接受的风险，只把桌面端两种模式（`approval-required`、`auto-accept-edits`）的提示改准。所以不在包住 agy 的 `sandbox-exec` 里按模式限写（戊），也不事后发现就取消、待对账（乙）。
- **O9**（研究 Work 交给 agy 时每个回合都失败）：「先停用，随上题再定」。主人说的是 agy。研究回合的计划一行对到 agy 的 `plan` 还是 `default` 仍待定（H 线设计 §11 第 11 条）。接受 O8 不等于定了它：对到 `default`，只读的回合就可能不问就写。哪天要把研究回合对到 `default`，先问主人。
- **O10**（真实模型的运行）：「都不跑」。300 秒的流空闲超时与真实模型下的内置 harness 照旧列为没有观察到的。
- **O11**（委派的一步存疑时占着 worktree）：主人回答 Work 关于一个存疑的委派步骤的问题，同时了结这一步的子尝试。它记为 actor `work`、结局 `Interrupted`，以问题、主人的回答与这一步作证据；它不是主人自己「已完成 / 已失败 / 已取消」的核对。主人在回答之前已经对账了子尝试的，主人的记录保留，Work 不动它。这推翻了 H 线第 20 步「两者分开」的决定（H 线设计 §4.7「第 20 步实施时的出入」里「Work 的回答不代替对子尝试的核对」一条），是主人的决定。这一条记录里没有主人的原话，上面照协调者的记录写出。

### 0.2 协调者的选择（不是主人的话）

- A：ACP 驱动拒绝每一个 Work 回合，不只是 agy 的。理由：agy 是唯一的 ACP 条目，Claude 改走 ACP 推迟了（H 线设计 §10）。重新让研究 Work 走 ACP 的条件（§2.5）是给主人的提议，不是决定。
- A：模式提示用一句通用的脚注，不按 harness 分支（§2.3 的 H1）；`modeHint.fullAccess` 的措辞不改（主人没有要求）。
- A：CLI 的 `--approve-writes` 说明（`src/transport/harness.rs:30`）同样加上对外部 agent 的说明：它与桌面端的提示一样，把 MiuMiu 的规则说成每个 harness 都照办，与 O8 一致。
- B：被催的重试（消息开始等它、主人按「现在重试」）不计入 12 次。「不等了」以 Failed 结束那一轮，失败原因带上清洗过、有界的最近一次错误。撤回排队的消息时，把它的文字放回输入框，不弹错误提示。按类型把 MMDB 的确定拒绝当作永久、内置 harness 放弃时的误导措辞，推迟（§3.5）。
- C：设计留给主人的几个问题由协调者定下：`EnvironmentChanged` 的死路在本线修；重启了结之后图失败的回合照旧要重试（`RecoveryReason::Interrupted`），与任何被打断的回合一样；没有图承载的调用被重启打断后的 `UnknownEffects` 照旧只能取消；按账本回执了结「回执落了、节点提交丢了」的叶子推迟（§4.5）。
- D：Work 的问题文字写明回答也会了结这一步的尝试。桌面端列出 Work 会话里的对账与审批（设计的选项 B）不在本线，另作主人的决定。

## 1. 共同的规则

1. **持久形状不变。** 四个设计都得出：没有一个存进 StateStore 或 MMDB 的 serde 类型要改，执行态 `miumiu-runtime-v5`（`src/runtime/store.rs:15`）与 MMDB 的 `mmdb-content-v5` 都冻结不动。只走 HTTP/SSE、从不存的视图类型（daemon 的 `SessionHarnessView`）不算。`AgentEvent` 存在 MMDB 的通知里，`ControlAction` 存在账本的 `control_receipt` 事件里（`src/harness/ledger/mod.rs:1438`），两者都不加变体。落实时发现要改存进去的类型，就停下、以 blocked 返回，写明确切的类型与字段，不自己升格式号。主人在全部做完之后重置一次数据，F7 要告诉他格式号升没升。
2. **一个共享的对账辅助。** C 的重启了结与 D 的回答后了结做的是同一件事：由不是主人的 actor 带着证据，把一个待对账的尝试对账为 `Interrupted`。在账本一层建一个辅助：它核对、写下结果、拼出命令，不发出命令（§4.4）；参数是 actor 与证据，命令 id 统一为 `{actor}-{attempt_id}-{control_revision}`。今天第 19 步的父尝试第二遍用的是 `recovery-{attempt_id}`（`src/runtime/agent_call.rs:279`）；只有改成新写法会破坏重放时才保留旧写法。【推断】不会破坏：被接受的 Reconcile 让尝试终止、不再待对账，第二遍不会再为它发命令，数据又在线末重置；F4 对照账本按命令 id 记录回执的代码（`ledger/mod.rs:1396` 起的 `control_preflight`）核实。三个调用方：第 19 步的父尝试第二遍（`CallRecords::reconcile_parent`，actor `recovery`）、Work 启动时的图调用了结（actor `recovery`）、Work 回答之后的步骤了结（actor `work`）。证据的截断放在账本里它的上限（`MAX_EVIDENCE_BYTES`，`ledger/mod.rs:37`）旁边，不在 `agent_call.rs`（今天在 `CallEnd::evidence`，`agent_call.rs:355-364`）。共享的是命令本身（actor、证据的上限、id 的写法）与「先写结果、再决定」的顺序；谁发出它看调用方：启动时的两个调用方经账本发（`ledger.control`，与今天的 `reconcile_parent` 一样），随后的重放或 Work 的待投影循环把结果投影进去；回答之后的了结是实时的，要经 `AttemptCoordinator::control`（`src/harness/coordinator.rs:252-265`：被接受的 Reconcile 随即 `project_reconciliation`，子轮次关上、子 run 记为 Interrupted），这也是 F6 要把 coordinator 注入 `WorkDriver` 的原因。C 先建它（F4），D 复用（F6），所以 D 的评审说的「只有一个调用方的共享接口」不再成立。
3. **顺序 A → B → C → D。** C 让 Work 在重启之后问节点的问题，这正是 D 说它够不到的情形；D 的了结随后覆盖它，不用另写代码。D 加一个合起来的测试：重启 → Work 问节点的问题 → 主人回答 → 子尝试被了结 → 下一个回合运行。
4. **已知问题的收窄。** 每条轨道收窄路线图「已知问题（未修）」里自己那一条：只在没有剩下的情形时删掉，有剩下的就写明。「H 线完成」一条的回顾句「下面的已知问题里另有 H3 留下的三条」只在 F7 改一次，各轨道不动它。（F7 之后的终审里 G1、G3 又改了这三条的残余，G4 照它们把这句再改一次；H2 再改一次：正常停下一句补上 G3 的条件，「收窄」改为写明 G1、G3 也补上了残余。）
5. **文档。** 中文，与仓库一致。每个代码步骤在同一个提交里更新描述它行为的文档（`docs/architectures`、`docs/features`、README），并在路线图「进度」下加一行。只改文档的提交只做卫生检查。
6. **检查。** 每个代码提交之前跑 `./tools/verify-architecture.sh desktop minimal research`（必须以 0 退出，读它的测试结果行）；动到 `desktop/`、`locales/` 或 `crates/miumiu-native` 时另跑 `mise exec -- nsh check`、`mise exec -- nsh test` 与 `cargo test --locked --offline -p miumiu-native --test desktop_locales`。`cargo build --locked --offline -p miumiu` 不出警告；`--no-default-features --features bundle-minimal` 不多出警告（基线是 26 行以 `warning` 开头），只在某个特性下用到的新条目照仓库的 `cfg_attr(not(feature = …), allow(dead_code))` 写法或加门。
7. **边界。** 共享代码不按 harness 或 agent 的名字分支，`src/harness` 不引用 `crate::work`、没有 `feature-work`（`tools/verify-architecture.sh` 每次都查）。桌面文案在 `locales/en.yml` 与 `zh.yml` 同时改，TSX 用 `nsh/i18n` 的 `t()`、不写字面量。测试经公开入口驱动；「反转」一个测试是把断言改写成新行为，不是删掉它。不调真实模型，不起真实的 agy 或 Codex 会话。

## 2. A：agy 的两个决定（O8、O9）

### 2.1 问题

- §11 第 10 条：D1 把 `approval-required` 与 `auto-accept-edits` 都对到 agy 的 `default`，前提是 agy 在那个模式下改文件之前都请求权限。第 25b 步看到它对工作区里与工作区上一级目录里的两处编辑没有请求（H 线设计 §5.15）。桌面端这两档的提示（`locales/en.yml:106-111`、`locales/zh.yml:106-111` 的 `harness.modeHint`）把 MiuMiu 的规则写成每个 harness 都照办，对 agy 不成立。主人接受这个风险，只要提示改准（O8）。
- 研究 Work 交给 agy 时，每个回合都以「invalid work report」失败，照样花掉活跃时间与 agy 的额度。主人先停用（O9）。

### 2.2 根因

- **提示。** `modeHint()` 按模式取键（`desktop/src/harnessLabels.ts:66-67`），`ModePicker` 每档一行，不论哪个 harness 跑（`desktop/src/components/HarnessControls.tsx:104-123`）。外部 agent 自己决定哪些操作要问：agy 如第 25b 步所见，Codex 按设计也是（`untrusted` 跑它认为安全的命令，`auto-accept-edits` 下沙箱里的命令不问，计划模式以外不问就调主人的 MCP 工具；H 线设计 §3.6、§9）。所以提示不只对 agy 不成立。`auto` 一行（「只在不可撤销的操作之前问，要 harness 有替你判断的审阅者」）说的是 agent 自己的审阅者，不是 MiuMiu 怎样回答：`agent_disposition` 没有 `auto` 的分支，`auto` 下 agent 的命令、联网与其它请求照样是询问（`src/harness/permission.rs:250-283`）。`planHint`（「轮次只读」）对 agy 也不全对：它在计划模式下不问就写自己 `~/.gemini` 里的计划文件（H 线设计 §5.14）。
- **研究 Work。** 第 25 步让 ACP 的探针在计划模式、路由固定了提交时接受 Work 回合（`src/harness/drivers/acp/mod.rs:91-93` 的 `ready`，`:145-163` 的 `probe`）。研究回合有 Git 检出时不排除外部驱动（`src/work/harness.rs:76-93` 给 `external_exclusion: None`，准入在 `src/harness/routing.rs:244-248`）；Work 回合不给外部驱动写的权限（`routing.rs:308`），进程外的驱动于是总在 `plan` 下跑（`src/harness/permission.rs:126-130`），而 agy 的 `plan` 交回一份等确认的计划，不是回合要的 JSON 报告（H 线设计 §5.14）。固定 harness 也不是唯一的路：带 `--checkout` 建的 Work 要求 `plan`（`src/transport/work.rs:72-78`），不记回退，近期成功与 harness 顾问都能把 ACP agent 选上（`routing.rs:193-195` 的 `runs_unchosen`，`:384-392` 的选择链，`:438` 顾问只对固定与偏好让路）。

### 2.3 权衡过的做法

提示：

- **H1，通用脚注（采纳）。** 每档的提示照旧说 MiuMiu 的规则，模式选择里另加一句：外部 agent 自己决定问什么。对内置、Codex、agy 都成立，只改文案与一个 `Text` 节点，不改 daemon、不改形状。
- **H2，按 harness 显示。** 读选中候选的 `traits.in_process`（数据已经到桌面端）。自动路由下 harness 每轮会变，`ModePicker` 要拿到路由决定；说的是同一句话，代码与测试更多。
- **H3，新的驱动特性「它问什么」。** `DriverTraits` 在 `Candidate.traits` 里（`crates/miumiu-contracts/src/harness.rs:211`），随 `RoutingDecision` 存进尝试记录与 run head 的 `blocked`（`StoredRunHead.blocked`，`src/harness/ledger/mod.rs:305`），要升 v6；agy 的规则没有核实，也没有真的东西可以声明。

研究 Work：

- **A，探针拒绝每个 Work 回合（采纳）。** 回到第 24 步的规则（H 线设计 §5.13 的 Work 一条）。它在掌管准入规则的驱动里，不按名字分支，不加选项、不加特性，不改形状；候选本身不可用，所以固定、偏好、顾问、近期成功与交接的路一起关上。
- **B，按条目的开关（`runsWork`）。** 默认关就没人打开，默认开就只有 agy 关掉：没人会设的选项（H 线设计 §5.14 已否）；config 的形状（`deny_unknown_fields`）要改。
- **C，驱动特性。** 与 H3 同样升 v6，只有 ACP 一个实现。
- **D，主人从 agy 的条目删掉 `plan`。** 只改配置，但聊天里的计划轮次一起没了，探针的原因（「maps no session mode to plan」）也误导。
- **E，每个研究回合都排除外部驱动。** Codex、Claude 一起被排除，范围错了。
- **F，准入里排除不可观察的外部驱动。** 拿 `observable` 当「是 ACP」的代名；真正的原因（计划模式交不出报告）与可观察无关。

### 2.4 采纳的做法（含评审的修正）

- **脚注。** 新键 `harness.externalAgentsHint`，放在计划开关（`testID` `mode-plan-toggle`）之后，`testID` 为 `mode-picker-agents`；TSX 不写 harness 名、不分支。不写「同上」：`auto` 一行说的是 agent 的审阅者，指回去就错了。英文：「In every mode, an external agent decides which of its actions to ask about and may edit files or run commands without asking, even in Plan. MiuMiu answers only what it asks, by this mode; the rest never reaches you.」中文照它写自然：「在任何模式下，外部 agent 都自己决定哪些操作要问，可能不问就改文件、跑命令，计划模式也一样。MiuMiu 只回答它问的，按这里选的模式；其余的不会到你这里。」`modeHint.*` 与 `planHint` 不改。
- **CLI 说明。** `--approve-writes` 的说明加上同样的意思：外部 agent 自己决定问什么（协调者的选择）。
- **探针。** `AcpDriver::probe` 开头 `ensure!(!target.is_work, "an ACP agent runs no Work round")`，删掉固定提交的分支，`checkout_rev` 总为 `None`；`ready` 去掉 `is_work` 参数与 `:93` 的检查，`prepare`（`:125`）随之改调；两处的文档注释改写。`routing.rs:300` 的 Work Git 探测留着：Codex 还要它（`src/harness/drivers/codex/mod.rs:222-223` 要求路由固定的提交），不是死掉的 ACP 代码。
- **只有固定会被挡住**（评审的修正）。偏好按 `runs`（即 `available`）判断（`routing.rs:387-392`）：不可用的 ACP 偏好落到近期成功、再到 builtin 默认，这一轮由别的 harness 跑。只有 `fixed` 丢掉别的候选（`:315`），被挡在路由。文档照这个写：「固定 ACP agent 的研究回合在路由被挡（候选写 `an ACP agent runs no Work round`），Work 等你处理；只是偏好它的回合由别的 harness 跑。」
- **Work 怎样收场**（F1 反转的测试调 `settle_round` 断言了它）。被挡的回合 `run_work` 返回错误；生产里 `Slots::finish` 调 `settle_round`（`src/work/driver.rs:410-413`），没成功的回合插入 `RecoveryReason::Interrupted`（`src/work/transition.rs:1000-1006`），Work 等主人取消或改规格。
- **把 harness 钉在 Work 上的三条路。** `work create --harness`、`work revise`（同样展开 `SpecArgs`，`src/transport/work.rs:193-197`、`:401-405`）与 `work reopen --spec-file`（整份规格 JSON，可以设 `harness.fixed` 或 `preference`，`:445-451`）。哪里写着只有 create，照这个改正。
- **H 线设计 §5.14「研究 Work 可选 ACP」那句「只在规格固定或偏好它时才被选中」。** 补一句，不是改正（原句限定了「没要求时记 `fallback`」）：要求 `plan` 的 Work（每个带 `--checkout` 的 Work）不记回退，顾问或近期成功可能不经固定就选上 ACP agent。不提 `eligible_profile`：`builtin_default`（`routing.rs:392`）在它（`:404`）之前，只有内置 harness 不可用时它才轮得到。
- **O9 的记法。** 照主人的话记为停用 agy；「每个 ACP 条目」标为协调者的实现选择。

### 2.5 剩下的与推迟的

- 计划一行对到 `plan` 还是 `default`（H 线设计 §11 第 11 条）仍待主人决定。协调者的提议（不是决定）：有了第二个真实的 ACP agent（例如 Claude 改走 ACP）之后，或在工作区不在 `$TMPDIR` 下时观察过 agy 的 `default` 之后，再重新打开；即使那时，把研究回合对到 `default` 之前也先问主人。
- 以后能在计划模式下好好交报告的 ACP agent，在上面重新打开之前也跑不了 Work。
- 研究 Work 少了 Codex 以外唯一的外部 agent；Codex 要求调用授予 `process/shell`（`routing.rs:241`），调用不给时研究 Work 只能用内置 harness 或 Claude 审阅驱动。
- 聊天里 agy 的计划轮次照旧交回一份等确认的计划（H 线设计 §5.14），不变，文档照旧写着。
- 脚注是通用的：agy 不问就做的具体情形只记在功能文档与 H 线设计 §5.15。
- 经 `work create|revise|reopen` 把 agy 钉在 Work 上照样建得出来，之后每个回合在路由被挡。让建 Work 时拒绝跑不了 Work 的 harness，要 Work 受理去问路由，是新的设计，推迟。

## 3. B：等投影重试的消息

### 3.1 问题

路线图的已知问题：第 23 步之后，一个会话一次只开一轮（MMDB 的 `SessionBusy`）。决定了、回答却还没投影进对话的一轮一直开着，直到 `ProjectionRetry` 关掉它；排在它后面的消息在队列里等，至多约 85.5 分钟，放弃本身失败时更久。桌面端只显示「Working… Ns」，`miumiu chat` 什么也不打印，会话视图也不说在等什么。主人的出口都藏着：撤回那条消息，或回退（截断）上一轮，而后者要到重试下一次到点才生效。

### 3.2 根因

三个选择叠在一起：

1. 第 23 步：一个会话一个打开的轮次。`claim_turn` 只在 `may_start` 时开始一轮（`src/harness/inbox.rs:289`），会话的队列在会话还开着轮次时不认领（`src/runtime/chat_runtime.rs:700-755`）。
2. H 线设计 §5.9：决定了、没投影的一轮保持打开，因为关上的轮次不再收记录（`src/harness/ledger/recovery.rs:492-497` 只往打开的轮次里投影）。
3. `ProjectionRetry` 的时间表：30 秒起，每次失败加倍到 10 分钟，共 12 次（`src/harness/projection_retry.rs:20-30`、`:57-59`）。它的状态只在内存里（`:35-54`），外面读不到；等着的消息叫不醒它（`wake` 只重新定时，`:123`）；主人没有直接放弃它的办法。会话视图只认待对账的尝试（`src/daemon/harness.rs:494-501`）。

真正等得久的只有持续的失败：要么存储整体坏了，下一轮也写不进去【推断：两个存储在同一个数据根下】；要么只与这一轮有关（引用的来源不可用、超过 64 个来源、回答的产物丢了），等下去纯属损失。

### 3.3 权衡过的做法

- **A，说出在等什么、催它、给主人出口（采纳）。** 不改持久形状，不替主人猜他的数据该怎样，覆盖「中断已经过去、主人又发了消息」这种常见情形；代价是更多的接口（两个端点、一张卡片、几个 CLI 命令），持续的失败仍要主人动手。
- **B，自动缩短。** 等着的消息截短时间表、按类型把 MMDB 的拒绝当作永久、或缩短全局的退避：让一条无关的输入决定上一轮回答的命运，短暂的中断里也丢回答；存储整体坏了时都没用；按错误分类推翻了第 14 步「不按错误分类」。
- **C，调用一结束就关轮次、回答晚到时另写一条记录。** 问题彻底消失，但 MMDB 的轮次规则或格式要改（升号），模型窗口的顺序会变，牵动 §5.9 的启动巡检、分叉、提炼与原生线程的续用。

### 3.4 采纳的做法（含评审的修正），分两批

两批之间停下时，已知问题处在说得通的「改了一半」：先说明、会催，再给出口。

**B1（F2）：daemon 一侧，说出为什么等。**

- **催。** `ProjectionRetry::hurry(run_id, now: Instant)`，与 `retry_projections(now)` 一样由调用方给时钟（测试不暂停 tokio 的时钟，H 线设计 §5.9）。被催的那次不调 `note_failure`、不计入 12 次，也不挪动原来的时间表；同一个 run 两次催至少隔 `HURRY_GAP` = 5 秒。会话的队列在 `Claim::Wait`、会话还开着轮次时，为每个开着的 run 催一次。`hand()` 在这个尝试的会话里已有等着的输入时立即排上（输入队列归 harness，不加依赖）：这盖住「消息先等着、保持后来才交给重试」的情形，例如主人对账或观察时的投影失败（`src/harness/coordinator.rs:934` 的 `project_reconciliation`）。
- **一次尝试进行时条目留在表里、标为进行中。** 今天 `take_due` 把它拿出来、`keep` 再放回（`projection_retry.rs:75-83`），这期间视图会闪，「现在重试」会误报 404。
- **失败次数按账本设初值。** 交给重试时取 `PendingProjection.failed`（今天总从 0 开始，`:64-70`），视图显示的就是账本的次数。
- **视图不读 MMDB。** 交给重试时记下尝试的会话，`held_projection_in(session)` 在内存里按会话筛；`current_session` 保持同步（今天只读 StateStore，`daemon/harness.rs:451-487`），1 秒一次的轮询里不加 MMDB 读。已关上轮次的保持（关上成功、确认失败，`src/runtime/agent_call.rs:707-714`）不能显示为挡着队列：在不读 MMDB 的前提下选最窄的正确办法，例如实时路径交给重试时知道关轮次成功没有；或者催它的等待者（它读过 `open_runs`）把那一条标为被等着，只把被等着的写成队列在等的。B2 的放弃守卫兜底。
- **等的原因由 daemon 算一次，客户端只渲染。** `queued_request` 换成 `queued: Vec<QueuedInputView { receipt, waits_for }>`，`waits_for` 取 `Reconciliation { key }`、`Projection { key, failed, allowed, next_try_at_ms, tried_at_ms, abandoning, last_error }`、`EarlierInput`、`TurnSlot`（按代码能支持的调整）。会话一级的保持字段叫 `awaiting_projection`，与 `awaiting_reconciliation` 并列。`last_error` 先过 `sanitize_error_str`（`src/daemon/server.rs:239`，需要时移到 `presentation::prefix` 旁边），再过 `prefix`。只走 HTTP/SSE，不存，不加 `AgentEvent` 变体。保持加进 `/v1/events` 的变化令牌（`server.rs:1553-1559`）。
- 改写断言 `queued_request` 的现有测试 `a_sessions_view_names_the_attempt_it_waits_on_while_a_message_queues`（`src/daemon/harness.rs:1378`，断言在 `:1426`、`:1433`）；调用 `current_session` 的 `:1285` 按需改。在 `src/`、`crates/`、`desktop/` 与 `docs/` 里搜 `queued_request`，一并改掉。
- `miumiu chat` 按 daemon 给的 `waits_for` 打印一行在等什么（只渲染，客户端没有自己的规则）。
- 文档与进度一行；已知问题收窄为：等待已说明、会被催，主人的出口在 B2。

- **F2 实施时的出入**（与代码对照后的最窄选择）：
  - 保持不按会话筛，按会话的队列最近开始的那一轮（`inbox::latest_started`）的 run id 找（`AttemptCoordinator::awaited_projection(run)`，读模型 `HeldProjection`）：一个会话一次只开一轮，之后开始的轮次说明前一轮已关，过期的保持自然不显示。重试因此不记尝试的会话，交给时只用它查队列里有没有等着的输入。
  - 已关轮次的保持用上面的第二个办法：被催过才算有输入在等它（`awaited`）。催它的是队列（它读过 `open_runs`）与交给时看到会话里已有等着的输入的那一次催（`hold_projection`）；后者在关轮次成功、确认失败时也会标上，但那条输入随即开始，最近开始的一轮不再是它（只在所有轮次名额都在用时例外，到重试确认、放下保持为止）。这个标记不随输入撤回清除（主人撤回了等着的消息；或重启时 `restore` 先把保持交给重试、看到重启前排队的输入就催，`recover_chat_queue` 随后撤回它们），所以视图还要求会话的队列里有等着的输入（评审后的修正，F2 之四）。这样 `awaiting_projection` 只在有输入等在那一轮后面时给出，没有消息等着时不显示（撤回之后随即不显示，再有消息排进来又显示）；F3 的卡片照这个出现。
  - `waits_for` 多一个 `running_turn { run_id }`：队首的输入没有保持挡着、上一轮的 run 记录还是 Running 时，它在等上一轮跑完；都不是时，所有会话共用的轮次名额都在用为 `turn_slot`，否则为 `open_turn`（会话里开着一轮队列没开的，例如直接调用的工具、图的一步；队列只在会话没有开着的轮次时才等名额，视图读 `SessionRuntime::turn_slot_free`，不读 MMDB、不指名是哪一轮）。原先这里一律说 `turn_slot`，名额空着时也这样说（评审后的修正，F2 之五）；名额都在用、会话里又开着这样一轮时仍说 `turn_slot`。F3 的进行中标签也要渲染 `open_turn`。`queued` 只列 followup 与 steer：inject 只加入跑着的轮次的一步，不开轮次（与 `claim_turn` 的队首规则一样，队首由 `inbox::waiting` 标出）。
  - `sanitize_error_str` 不挪：`server.rs` 加 `public_error`（清洗，再截到一个传输字段），`daemon/harness.rs` 调它。

**B2（F3）：主人的出口。**

- **`POST /v1/harness/attempts/abandon-projection`**，请求体是 `AttemptKey`，在重试的 pass 锁下：
  1. 重试没有为这个确切的键保持投影：404。
  2. 这一轮已不是 Open：跑 `project_owed`（补完确认与运行记录），回 409「the reply is already in the conversation」，不把 Completed 的运行改成 Failed。今天 `abandon_projection` 在轮次关着时照样把运行记成 Failed（`src/harness/ledger/recovery.rs:425` 判断 `open`，`:436-438` 不论它都写 Failed）。同一个守卫也护住 12 次确认失败之后的自动放弃。
  3. 否则先试一次 `project_owed`（不计数），写进去了就回「saved」。
  4. 只有那次也失败才放弃（`abandon_owed`），原因写「the owner stopped waiting for it」加清洗过的最近错误，回「given up」。
  出错经 `internal()`（500）。
- **「现在重试」**：`POST /v1/harness/attempts/retry-projection`（催），没保持的键回 404。
- **按主人看得到的消息 id 撤回**（`queued[].receipt.messageId`）。今天 `withdraw` 按请求 id 匹配（`src/harness/inbox.rs:492`），请求 id 是服务端生成的，主人看不到；daemon 用 `inbox::receipt`（`:150`）把消息 id 解成请求。CLI 在「idle」或找不到时以非零退出。`harness submit` 改为打印 `message_id=`（今天印的是 `request_id=`，值却是消息 id，`src/transport/harness.rs:240`）。
- **桌面端。** `ReconcileCard` 旁边一张卡片：标题、失败次数与上限、下次重试的时间、清洗过的最近错误、「现在重试」「不等了」，以及「不等了会结束那一轮，不带它的回答」的提示。进行中的消息的标签跟着 `waits_for`。桌面端重启之后还在排队的消息显示为一行、可以撤回；撤回把文字放回输入框。用 `desktop/src/bridge.ts` 里通用的 `api()`（`:40`），不加原生函数；404、409 照 `reconcileAttempt`（`desktop/src/store.ts:607`）的写法映射，加 en、zh 的键。TSX 不写字面量、不写 harness 名。
- **CLI。** `miumiu harness abandon-projection`、`retry-projection`、`withdraw <session> <message_id>`。
- **投影路径上的并发。** `project_reconciliation`（`coordinator.rs:934`）与 `refresh_observation`（`:849`）取同一把 pass 锁，或对重试已保持的键改为催它（最窄的正确选择）。
- **文档。** 写明会话还保持着一轮时，直接调进聊天会话的工具调用与图节点的轮次得到 409（`SessionBusy` 映射到 409，`server.rs:113`）。已知问题收窄或删掉：存储整体坏了的持续失败仍在（下一轮也失败），所以多半是收窄。按字面内容核对，不靠搜「85 分钟」：功能文档的退避说明与进度里的历史条目会命中，它们本该留着。

- **F3 实施时的出入**（与代码对照后的最窄选择）：
  - 「不是 Open」的守卫只有一个家，在 `abandon_projection`：轮次已关上（`TurnState::Closed`）时按重放收完投影（`replay_one`：run 记录取尝试的结果，再确认；没有 run 记录时只确认），不写通知、不把 run 记成失败，并回答「没有放弃」。主人的「不等了」先读轮次，已关上的走这条路、回 409；12 次用完之后的自动放弃也走它（单独的提交 F3 之一）。不直接调 `project_owed`：它在没有 run 记录时永远失败，自动放弃就会每 10 分钟重试下去。没有轮次的（`None`）照旧按放弃处理。
  - 清洗：`sanitize_error_str` 留在 `server.rs`，harness 不能引用 daemon，所以「不等了」收一个 `shown`（把错误写成给主人看的样子），daemon 传 `public_error`；原因里的最近错误是「不等了」自己那一次不计次数的尝试的。
  - pass 锁是 `ProjectionRetry` 里的 tokio 互斥锁，只在三个入口取：`retry_projections` 的每一遍、`stop_waiting`、`project_reconciliation`（`refresh_observation`、`control` 与 `restore` 都经它）；它们调用的 `project_owed`、`abandon_owed` 不取（不可重入）。放弃失败时保持转为放弃中，10 分钟后由重试接着收尾，错误经 `internal()` 回 500。
  - 图节点的轮次不是 HTTP 409：节点执行开不了轮次时以 `context_write` 失败（`begin_node_turn`），只有直接调用的工具（`/v1/tools/execute`）回 409。文档照代码写。
  - 按消息 id 撤回是新的 `POST /v1/sessions/{session}/receipts/{message}/withdraw`，挨着回执的路由，不改 `/chat/{session}/cancel`：后者按请求 id，撤回不成时会取消跑着的轮次，「撤回」不该这样。它只撤回还在等的输入（否则 `idle`），并回应输入带着的文字（`inbox::sent` 在撤回清掉之前读出）：桌面端重启之后不知道排着的消息写了什么，撤回要放回输入框只能从这里拿。
  - 桌面端发消息时自己定消息 id（`crypto.randomUUID()`，原生客户端照旧在缺的时候补一个），视图的 `queued[]` 按它认出这个窗口在发的那条：进行中的标签跟着它的 `waits_for`，别的排队消息显示为可以撤回的一行。不用 `request_started` 带来的请求 id：`nsh test` 的桩收不到流事件，而消息 id 正是主人看得到、按它撤回的那个。
  - 这个窗口在发的消息排队时，停止按钮照旧走 `cancelTurn`（`/chat/{session}/cancel` 在输入还在等时撤回它），`bridge.cancelTurn` 改为交回 daemon 的 `status`；流上的错误事件可能先于这个回应到达，所以按了停止之后，流的错误等到流结束、知道是不是撤回了再决定提示还是放回文字。
  - 「进行中的标签」不在 `App.test.tsx` 里测：桩的原生调用一直不返回时，`nsh test` 的每一步都等应用安静下来，等不到；改在 `desktop_mvp.rs` 经原生客户端测（假 daemon 的流一直开着，直到停止），`App.test.tsx` 测卡片、409 与重启后的一行，标签的取法与文字在 `streamEvents.test.ts`、`harnessLabels.test.ts` 里测。
  - CLI：`harness submit` 打印 `message_id=` 之外，选项 `--request-id` 改名 `--message-id`、`receipt` 的参数改名 `message_id`：它们本来就是消息 id，只改打印的标签会让 `submit --request-id X` 打出 `message_id=X`。`miumiu chat` 的等待行在等回答写进对话时给出 `abandon-projection` 的命令（F2 之三说过它留给 F3）。

### 3.5 剩下的与推迟的

- 存储整体坏了时，放弃与下一轮同样失败；这里只说明，存储恢复之后被催的那次就会成功。（F7 评审后补：放弃失败时重试每 10 分钟再收尾一次，所以等着的消息一直等到存储恢复，不是至多约 85 分钟；已转为放弃的保持，恢复之后的那次以失败结束那一轮、不带回答，只有还在投影的才写进回答。）（G1 补：「不等了」同样照阶段走，放弃中的直接放弃，不再试；回答已经写进去、只差关轮次的不会转为放弃。阶段只在内存里，存储恢复之前 daemon 重启的，放弃停在确认之前的由启动的重放照常再投影、可能带着回答关上那一轮，这是有意的旧行为；已过确认的由启动巡检按尝试自己的结局关上那一轮、不带回答，run 记录却是 Failed，列进已知问题。）
- **H1 之三（G 步评审之后，2026-12-26）**：§3.4 B2「投影路径上的并发」的第二个办法补上：F3 只让 `project_reconciliation` 取 pass 锁，锁下照样自己投影，重试正在放弃的保持因此可能被观察或对账带着回答关上、什么都不欠，「不等了」回 `given_up`。现在重试已保持、也由它投影的键（harness 的结果）改为催它（`leave_to_retry`，不记为有输入等过），调用方得到成功、不再收到那次投影的错误；没保持的键与回合的结果照旧自己投影（评审后的修正 H1 之七：起初对保持着的键一律催重试，回合的结果被保持时（自己的投影失败过）重试从不投影它、第一次尝试就放下，观察就什么都不投影）。
- **H1 之二（G 步评审之后，2026-12-26）**：保持的失败次数只计让结果仍欠着的尝试：回答已经写进去、确认了、只差关轮次的，之后关轮次的失败不再计数（以前照样加一，卡片与 `miumiu chat` 写出「13 of 12 tries failed」）；读不出账本的那次同样不计数。等待照旧随每次到点的失败加倍，计不计数都算（评审后的修正 H1 之八：起初关轮次按之前的次数的等待再试，等待不再增长，实时收尾交来的保持从 0 次起，一直关不上时每 30 秒试一次、写一条警告；读不出账本时的警告也误说回答已写进去。现在不计数的次数只记在内存里（`FailedTries::uncounted`），等待按计数与不计数之和，两种情形各写各的警告）。卡片对这种保持仍说回答没能写进对话、「不等了」会结束那一轮而不带回答（其实主人不等了得到 `saved`）：措辞没改，视图不分「还在投影」与「只差关轮次」。
- **G2 留下的限度（2026-12-26，H2 补记）**：按消息 id 撤回排队的消息时，daemon 照 `/chat` 排列内容的规则从入队的内容读回输入的文字与附件（`server.rs` 的 `sent_message`），因为入队的行与受理记录都没有单独存输入的文字。一行与文件占位行 `[Attached file: 名字 (路径)]` 一模一样的输入因此作为附件放回，那个路径不在时再发得到 400。单独存输入的文字要改冻结的 `InputEnvelope`，没有改；路线图的已知问题写明。这个窗口在发的消息按停止撤回时，桌面端放回的是它自己留着的文字与附件，不受影响。
- 放弃丢掉这一轮的回答；续用原生线程的外部驱动仍记得它，与 MiuMiu 的对话分叉。任何放弃都如此，今天就有。
- 推迟、记下：按类型把 MMDB 的确定拒绝当作永久、第一次失败就放弃（设计的 B2，推翻第 14 步的决定，要主人同意）；内置 harness 的一轮实时写出了回答，放弃时仍写「the answer could not be shown」的误导措辞。

## 4. C：被重启打断的 `work_graph` 调用

### 4.1 问题

路线图的已知问题：Work 图的写叶子等审批时 daemon 重启，叶子以没有效果失败、图随之失败，但回合尝试外层的 `work_graph` 调用仍要主人对账；对账之后 Work 以 `UnknownEffects` 待恢复，没有可回答的问题，恢复、重试、改规格都清不掉，只能取消。任何被重启打断的 `work_graph` 调用都是这样。

### 4.2 根因

- Work 只按回合的轮次判效果（`src/work/rounds.rs:231-255`）。重启让 `work_graph` 调用没有结果，关轮次时它被记成效果不明（`src/runtime/context/turns.rs:120-135`）。这条路不读图的持久状态，而对 Work 的图调用来说，图才是这次调用效果的权威记录。
- 唯一读它的 `child_explains_unknown`（`src/work/graphs.rs:689-736`）只在主人回答一个带子决定的注意事项时调用（`src/work/runtime.rs:904-915`），这里不会有这样的注意事项：图的问题只由实时的工具返回提出（`graphs.rs:324-331`）；注意事项只在成功、恢复为空的回合里应用（`src/work/transition.rs:1008-1016`）；有效果不明的调用时 `settle_round` 从不判成功（`rounds.rs:256-271`）。它也不认续跑的图（只认建图的调用）。
- harness 也了结不了：Work 的图工具不声明 `calls_child`，意图行不带 `Action.child`（`src/harness/native.rs:136`；`graphs.rs:103-118`），第 19 步的第二遍遇到它就放弃（`src/runtime/agent_call.rs:247-260`）；它又跑在图的恢复之前（`src/composition/bundle.rs:377` 对 `:907`）。
- `UnknownEffects` 按设计是粘的：重试只去掉 Interrupted、MissingReport、NoProgress，恢复只去掉 CheckpointUnproven、AuthorityChanged、AwaitingResume（`transition.rs:349-392`；`src/work/tests.rs:514-519` 固定它）。

### 4.3 权衡过的做法

- **A，只在回合结算时解释。** 保留主人对回合尝试的对账，`settle_round` 里由已结论的图解释的图调用不算未知。改动最小，但主人仍要在 CLI 里回答一个说不出东西的对账，回合尝试占着租约直到那时，节点的问题还要等一次盲目的重试与一个模型回合。
- **B，Work 在启动时按图了结回合尝试，再加 A 的规则（采纳）。** 图已结论时不要主人对账；真正存疑时变成主人能回答的那一个问题（节点的）；与实时一致（实时里存疑的叶子已经把疑问交给图，`src/runtime/graph/runtime_executor/work.rs` 的叶子守卫）；只用已有的写入，不改形状。代价：Work 调进账本（依赖方向允许）；顺序要紧，必须在图的恢复之后、Work 的待投影循环之前，结果要在账本决定之前写下。
- **C，在账本动作上持久化图的链接、在通用的第二遍里了结。** `Action` 加字段，升 v6；组合根要重排（图引擎要在 `recover_executions` 之前建好）；Work 仍要一个钩子来提问题。代价最大，没有可见的收益。

### 4.4 采纳的做法（含评审的修正）

- **共享的辅助**（F4，§1 第 2 条）分两半：账本一层准备命令，调用方发出它。
  - **准备**，例如 `reconcile_from_ends`（名字可调，在 `src/harness/ledger`）。参数：待对账的尝试、`ends`（每个待处理动作一项：动作 id、`ToolOutcome`、结果、错误）、证据文字与 actor。确认尝试待对账、没有交接、`ends` 正好覆盖 `pending_actions`（两者可以都为空：进程外驱动的尝试不记动作也会待对账，`src/harness/ledger/recovery.rs:145-151`），不符就报错、什么也不写；把每个调用的结果写进轮次（`record_call_result`，已有结果的保留，`src/runtime/context/turns.rs:290-292`）；证据截到 `MAX_EVIDENCE_BYTES`；返回 `ControlCommand`：id `{actor}-{attempt_id}-{control_revision}`、尝试当前的 `control_revision`、`Reconcile { outcome: Interrupted, evidence, actor }`。它不发命令，也不报接受与否。
  - **空的 `ends` 了结不了结由调用方定。** 辅助接受空的（F6 要它：进程外驱动的子尝试可以不记动作就待对账）。【推断】启动时的两个调用方都要求至少一个待处理动作：`reconcile_parent` 留着今天 `ended_calls` 遇到空的 `pending_actions` 就返回 `None` 的守卫（`agent_call.rs:250`），不挪进辅助；C 的了结要求至少一个图调用，不然「每个非叶子的待处理动作都是图调用」对空的列表照样成立，`recovery` 会在没有证据时把一个可能写过的进程外回合尝试了结为 `Interrupted`。只有 F6 凭主人的回答传空的 `ends`。
  - **发出**看调用方：启动时的两个调用方经 `ledger.control`，与今天的 `reconcile_parent` 一样，随后的重放或 Work 的待投影循环把结果投影进去；F6 经 `AttemptCoordinator::control`（§5.4），被接受的 Reconcile 随即投影。F6 不能经账本发了再自己投影：`project_reconciliation` 是 `pub(super)`（`coordinator.rs:934`），而经账本发出的子尝试要到下一次启动才有人投影【推断：投影重试只在启动时（`coordinator.rs:840-842`）或投影失败之后（`:937`）接手尝试】。接受与否由调用方读回执的 `status`。
  - **证据只由持久的事实拼出。** 命令 id 是确定的，崩溃或重试之后重发的是同一个 id；账本按 `(key, command)` 的摘要认它，摘要不同就报 `idempotency_conflict`（`src/harness/ledger/mod.rs:1403-1407`）。
  - 先写结果、再决定：反过来，启动巡检会关上轮次，把调用记成效果不明。
  - `reconcile_parent` 改用它，证据文字不变；子调用的花费照旧由它自己记（`record_child_spend`，`agent_call.rs:267-269`；`ends` 不带花费）；`CallEnd::evidence` 删掉。
- **图调用的一个家**（F4）。Work 工具名只有一个来源（例如 `WorkOrchestration::tool_name()`），`tools()`、`graph_guidance`、判断是不是图工具与 `settle_round` 都用它（今天是 `graphs.rs:83`、`:92`、`:724`、`:767` 与 `rounds.rs:238` 的字面量）。建图调用的图 id（`wg-{digest(run, call)}`，`graphs.rs:241-244`）与调用返回什么（`ChildTool::result`，`:324-331`）各有一个函数。
- **证明谓词放在图模块里。** 例如 `GraphStore::work_call_settlement(run, attempt) -> Settled | Asks(ChildDecision) | CannotTell`，同时给出它承载的叶子动作 id，在图引擎的测试里单测。「说不清」：有跑着的节点、有执行在 Running、状态是 Replanning、有悬挂之外的效果不明节点，或有悬挂节点之外的 Prepared/Unknown 回执；「要问」：`pending_decision` 成立（`graphs.rs:441-455`）；其余「已了结」。建图的调用找不到图，就是没建成、没有效果。叶子动作 id 由 `runtime_executor::leaf_action`（`src/runtime/graph/runtime_executor.rs:412`）或它旁边的反函数给出，`src/work` 里不解析 `leaf/`。Work 只把调用对到图（建图的按图 id，续跑的按记下的参数里的 `resume_child`），照答案行事。
- **只按 `attempt.pending_actions` 决定**（评审的修正），不论轮次里的调用有没有结果。两个崩溃窗口：辅助写下结果之后、对账之前；实时派发先写 `ToolEnd` 再记账本的回执（`src/tools/dispatch.rs:219` 对 `:231`）。至少要有一个待处理的图调用（上面「空的 `ends`」一条）；每个非叶子的待处理动作都要是图工具的调用、对得上图；每个叶子都要由这些图之一承载；否则不动这件 Work，留给主人，与今天一样。
- **悬挂在效果不明节点上的叶子**，先 `action_finished(.., effect_unknown)`，再只对图调用对账。否则 `Reconcile` 把每个待处理动作记为 `reconciled`（`src/harness/ledger/mod.rs:1539`），读起来像 recovery 担保了一个其实是图的问题的叶子。
- **一轮两个要问的图**：只提第一个的问题（第二个 Report 会因「round already has a report」失败），别的照旧活着，之后续跑时由实时的路提问。
- **启动时了结的 Work 要到前台话题与桌面端。** 了结的函数（例如 `settle_graph_calls_at_restart`）返回了结的 WorkId；`attach_intake`（`bundle.rs:1073`）之后为每个调用 `notify_attention_return`（今天只在 `Slots::finish` 里调，`src/work/driver.rs:413`），或让 `attach_intake` 扫一遍 NeedsAnswer、NeedsRecovery 的 Work。
- **位置。** `WorkDriver::recover` 的第一步，在图的恢复之后、Work 的待投影循环（`driver.rs:154-164`）之前。那个循环随后照常经 `reconcile_attempt`、`settle_round` 与 `close_ended_turn` 结算回合。
- **`EnvironmentChanged` 的死路是真的。** `driver.rs:729-730`：周期里有任何图（即使已终止）又没有续跑点，启动时就设它，而没有东西去掉它。本线修，作为了结之前单独的行为提交：`reconcile_ready` 只算未终止的图，读周期里的图的那一个绑定（`driver.rs:637-639`）改用 `active_children`（`graphs.rs:737-753`），`:640` 的 `CheckpointUnproven`（图的恢复没有跑）与 `:729` 的 `EnvironmentChanged` 一起只算未终止的图。不修的话，了结之后主人按重试或回答、下一个回合排上之前再重启一次，Work 就落进只能取消的另一个陷阱。
  - `:640` 一起改，照裁决「`reconcile_ready` 只算未终止的图」的字面。【推断】这是对的：图的恢复只处理 Planned、Running、Replanning 的图（`src/runtime/graph/engine.rs:1076-1080`），它跑没跑对已终止的图没有区别。`:640` 本身不是死路，恢复去掉 `CheckpointUnproven`（`transition.rs:366-392`）；生产里 `graph_recovered` 就是编译了 Work 图（`src/composition/bundle.rs:576`），所以它只在没有 Work 图的构建读到别的构建留下的图时成立。改它为的是两处读同一个绑定、守同一条规则。`src/work` 的测试里没有一处断言这两个原因，别的测试不用改。
- **`settle_round` 用同一条规则**（F5 的另一个提交）：对得上已结论图的图调用不设 `unknown`。这覆盖主人仍自己对账的回合（启动时没了结、实时里图已建成之后报错、主人决定之后关轮次之前崩溃）。删掉到不了的 `child_explains_unknown`（`graphs.rs:689-736`）与它在 `runtime.rs:904-915` 的用处；`reconcile_work_child` 照旧在回答时应用。
- **与被打断的回合一致。** 重启了结之后图失败的回合要重试（`RecoveryReason::Interrupted`）；带着提出的问题结算的回合判成功、有注意事项。
- 用 `graph_round`、`GateModel` 的新测试加 `#[cfg(feature = "feature-work-graph")]`：research bundle 编译库的测试，没有图。
- **改正设计里一条错的风险。** 图的恢复出错不会留下 Running 的节点：`recovered_end` 出错变成 `None`、节点判效果不明，`finish_recovered`、`mark_recovery_effect_unknown` 的错误让启动失败（`src/runtime/graph/engine.rs:1126-1136`）。谓词里「有跑着的节点」那一支仍留着，给不跑图恢复的构建。

- **F4 实施时的出入**（与代码对照后的最窄选择）：
  - 辅助叫 `AttemptLedger::reconcile_from_ends`（`src/harness/ledger/recovery.rs`），`ends` 是 `ActionEnd { action, call: Option<CallResult> }`，`CallResult` 为 `{ outcome, result, error }`：每个动作的调用结果可以没有。`record_call_result` 在轮次里没有这个调用时报错，而 F5 交给它的叶子动作（`leaf/<执行 id>`）不是轮次里的调用，所以这样的动作只交动作 id、不写结果。今天的调用方（`reconcile_parent`）每一项都给结果。
  - 写任何东西之前，辅助除了照上面核对尝试与 `ends`，还核对账本的 `Reconcile` 会拒绝的：截断之后的证据不为空、actor 与拼出的命令 id 是合法的标识（`bounded_id`）。否则结果写下了、命令随后被拒。截断用 `ledger/mod.rs` 里 `MAX_EVIDENCE_BYTES` 旁边的 `bounded_evidence`，常量不再对账本以外可见。
  - 命令 id 照 §1 第 2 条改成 `{actor}-{attempt_id}-{control_revision}`，对照 `control_preflight` 核实过：回执按 `cmd/{run 的哈希}/{命令 id 的哈希}` 记，同一个 id 再发时摘要相同就交回记下的回执、不同就报 `idempotency_conflict`；被接受的 Reconcile 让尝试终止、不再在 `awaiting_reconciliation` 里，第二遍不会再为它发；旧写法的 id 与新写法的不会撞上。`desktop/`、`docs/` 里没有读 `recovery-` 前缀的地方。
  - `reconcile_parent` 先给每个动作记花费，再交给辅助写全部结果；以前是每个动作记花费、写结果交替进行。两者都幂等，任何一处中断，下次启动得到的结局都一样。
  - Work 工具名的唯一来源是 `src/work/graphs.rs` 的自由函数 `tool_name(mode)`（旁边是 `is_graph_tool(name)`），不是上面举例的 `WorkOrchestration::tool_name()`：`WorkOrchestration` 定义在 `miumiu-core`，`src/work` 里给不了它固有方法，而工具名只有 Work 用，不进核心 crate；`src/work/model.rs` 的 `orchestration_compiled(mode)` 是同样的写法。`graph_guidance` 在没有活着的图时的那句也用它拼出两个名字，文字不变。`work_report`、`work_request_input` 与聊天的 `delegate` 工具（`src/tools/implementations/delegate_tool.rs`）不在这一步。`graph_call_result` 今天只有 `graphs.rs` 里的建图与续跑调用，留为私有，F5 需要时再放宽。

- **F5 实施时的出入**（与代码对照后的最窄选择）：
  - 多了一个重构提交（F5 之二），在了结之前：`pending_decision` 从 `src/work/graphs.rs` 移到图模块（`src/runtime/graph/engine/work_recovery.rs`），谓词与 Work 用同一份；工具效果的回执由账本的 `AttemptLedger::record_tool_receipt` 拼出，`NativeAttempt::record_receipt` 改用它，Work 给效果不明的叶子记回执时不再手写 `{outcome, source}`。
  - 谓词里「有跑着的节点」不算停在悬挂上的节点：图在审批步骤挂起时 `running_node_id` 仍指着那个节点（`suspend_run`），照字面它就说不清，要问的审批永远提不出来。
  - 进程外驱动的回合尝试（`restart.in_process` 为假）不了结：重启之后它可能仍在别处改着东西，待处理的动作说明不了它的全部效果。按尝试记下的策略判断，不按 harness 名。
  - 告知话题：`attach_intake` 改为 async，接上受理时告知启动时了结的 Work（driver 记下它们），没有另设一个组合根可能忘了调用的方法。
  - 叶子记下的效果是 `effectUnknown`（`ToolOutcome` 的 serde 写法，与实时丢下的叶子一样），上面写作 `effect_unknown`。
  - 测试：脚本化模型的调用 id 不是 `plan-it`（`MockModel` 把它改写成 `{run}:{轮}:{序}`），测试先从轮次读出 `work_graph` 调用的 id 再断言 `resolved_actions`；先写下调用结果的一例是反转测试里没过闸门的第三支；没过闸门一支的第二次重启，停下的 driver 也关上了受理（`close_admission`），主人的重试与恢复之前先 `open_admission`，代表 driver 停下、daemon 还收命令；第一个回合没交报告，Work 的指令（输入 1）仍待处理，下一个回合的 `decision_turn` 要处理它，否则不带子决定的问题不设注意事项、又排上一轮。
  - F5 之四：`graph_call_end` 自己从轮次读出调用的参数（启动时的了结与 `settle_round` 都只交调用 id）；混合的那例单独成一个测试（`a_round_cut_off_in_a_direct_write_too_keeps_unknown_effects`），直接 `project_write` 的调用在重启之后经 `ContextCoordinator::append` 写进还开着的回合轮次（写法与 `ContextTurn::emit` 记 `ToolStart` 相同；重启已经丢下原来的 `ContextTurn`），它的意图记在回合尝试上；扩展的那例在 driver 跑着时由主人对账、重试，用闸住的模型断言下一个回合开始（停下 driver 会加 `AwaitingResume`）。

### 4.5 剩下的与推迟的

- 剩下（写进收窄后的已知问题）：没有图承载的回合调用（直接的 `project_write`、`shell`、`work_save_artifact`）被重启打断、尝试对账之后的 `UnknownEffects` 照旧粘着，只能取消（`src/work/tests.rs:514-519` 与 `src/work/integration_tests.rs:281-302` 不变）；Work 对不上的图调用（续跑的目标不在、图的主人或周期对不上）；实时里图已建成之后报错、图又说不清的 `work_graph`。
- 剩下（F5 实施时找到）：就绪的 Work 周期里有没结束的图、又没有续跑点时，重启照旧给 `EnvironmentChanged`（只算未终止的图之后仍是），没有东西去掉它：图问审批、主人回答之后，或启动时了结的回合的图停在两步之间（例如图的恢复把读节点重排）、主人重试之后，下一个回合排上之前再重启。实时里图问审批之后同样如此，不是 F5 带来的。
- 推迟、记下：叶子的账本回执已落、节点的提交丢了时，按回执了结它（今天图的恢复照样问）。
- daemon 停下之后（`WorkDriver::stop`，正常的 `miumiu service stop` 也是；原写「强停」，F7 评审后改）`AwaitingResume` 挡住应用提出的报告，问题要到主人恢复、下一个回合续跑图时才再出现（依赖模型照 `graph_guidance` 做）。F7 评审后写进路线图的已知问题，F7 的收尾一条原先漏了它。G3 之后：图在等的是委派的一步有没有发生、这一步的子尝试仍待对账的，主人恢复之后调度器在开回合之前就问（§5.5 的 G3 一条）；审批步骤与工具叶子的照旧。
- 主人自己对账的那条路上，轮次里留着未配对调用的说明（`turns.rs:72-73` 的 `UNPAIRED_CALL`），模型可能读成「重试之前先对账」：这条角落的路接受。

## 5. D：委派的一步存疑时占着 worktree

### 5.1 问题

路线图的已知问题：Work 委派的一步存疑时，主人回答 Work 的问题不对账这一步的子尝试（第 20 步决定两者分开）。子尝试照旧占着 worktree，下一个回合以 `workspace_busy`（指名子尝试）失败，直到主人在 Work 会话里对账它；桌面端不列 Work 的会话，只能用 `miumiu harness … reconcile`。

### 5.2 根因

- 回答只关图节点：`command_work_locked` 把 `child_answer` 与 `reconcile_work_child` 的改动放进 Work 的同一次提交（`src/work/runtime.rs:863-931`），不碰账本。
- 子尝试由实时的效果不明回执结束为待对账（`src/harness/native.rs:225-247`），只有终止的转换才放开租约（`src/harness/ledger/mod.rs:1763-1766`）。下一个回合与这个子尝试没有父子链，`acquire_lease` 以 `workspace_busy` 拒绝它（`ledger/mod.rs:726-770`）。
- 剩下的唯一出口（在根会话，也就是 Work 会话里对账）桌面端够不到：Work 会话不算聊天会话（`src/runtime/store.rs:262` 的 `is_chat_session`，`:455` 的 `list_chat_sessions` 不列它们）。

### 5.3 权衡过的做法

- **A，Work 的回答了结这一步（actor `work`，按持久的事实推出）（采纳，O11）。** 主人的说明讲的正是对账要记下的东西：子尝试的待处理动作。结局用中性的 `Interrupted`，不声称有回答，也不冒充主人的核对；它丢掉的区分（留有回答、失败还是取消）在节点关上之后没有读者。不改桌面端，不改形状。
- **B，桌面端列出 Work 会话里的对账（与审批），两者仍分开。** 覆盖每种情形，每个核对都是主人的；但主人为一件事核对两次、还得按顺序，改动最大（新的 daemon 路由与事件、桌面端面板、文案），重启的情形里 Work 仍停在 `UnknownEffects`。另作主人的决定，不在本线。
- **C，收窄租约：一件 Work 自己的存疑子尝试不挡它的回合。** 给 `Lease` 加字段的写法要改持久形状（v6）；不加字段的写法（`RoundGuards` 钩子）不改形状。两种都破坏「待对账的尝试占着租约、开着的租约列出它们」的不变量（`awaiting_reconciliation` 按租约扫，`ledger/mod.rs:1263-1265`），子 run 与子轮次永远开着。否。

### 5.4 采纳的做法（含评审的修正）

- **准备提交：在组合根注入 coordinator。** 今天 `WorkDriver` 只拿着账本（`src/work/driver.rs:35-47`），`SessionRuntime::harness()` 只给测试用（`src/runtime/chat_runtime.rs:142-143` 的 `#[cfg(all(test, feature = "feature-work"))]`），非测试的构建里没有别的路到 `AttemptCoordinator`。在 `src/composition/bundle.rs` 把 `Arc<AttemptCoordinator>` 交给 `WorkDriver::start_with_limits`（`harness` 已在作用域里，`:1013`）；它可以代替单独的账本参数（`coordinator.ledger()`）。测试的 `start_driver`（`src/work/integration_tests.rs:31-46`）随之改。不解开只给测试用的那个访问器。
- **重构提交：`Attention::step_observation()`。** 效果不明且已回答的注意事项：回答为真对 `Occurred`，为假对 `Absent`（主人只能选「确认已发生」「确认未发生」，`src/work/graphs.rs:652-657`）。代替 `runtime.rs:872-883` 的内联映射；只在某个特性下用到时照 `cfg_attr` 的写法。
- **行为提交：了结。** 用共享的辅助（actor `work`）准备命令，再经 `AttemptCoordinator::control` 发出，让被接受的对账随即投影（子轮次关上、子 run 记为 Interrupted；§1 第 2 条、§4.4）；在 `WorkDriver::select` 里 `session_free`（`driver.rs:512-565`）旁边、开下一个回合之前，按 Work 自己的注意事项推出。所以崩溃之后与启动时同样覆盖，并且幂等。
  - **错误的划分**：只有 Work 存储的注意事项分页读可以往上传（与 `session_free` 只传 `Assignment` 的读一样）。每一步的图读、账本读与控制调用记警告、只影响这件 Work，从不让调度停下：`select` 出错会让 `run()` 把所有活着的 Work 置为 `AwaitingResume`（`driver.rs:449-470`、`:483`）。只对 `ScopeChanged` 返回 `Ok(false)`（下一遍再试）。对辅助因尝试不再待对账的拒绝、`Blocked`（`Reconcile` 对不再待对账的尝试返回它，`ledger/mod.rs:1520-1522`）、`StaleFence` 或决定之后的错误，重读尝试，它不再等着就继续。别的持续失败，照今天让回合可见地失败（`workspace_busy` → NeedsRecovery），不让 Work 静默地等。
  - **交给辅助的 `ends`**：子尝试的每个待处理动作一项（可以没有，§4.4），都取这一步的观察（`step_observation`），因为主人回答的是整个这一步。`Absent` 照 `CallEnd` 里 `NeverRan` 的写法（`agent_call.rs:331-338`）：`FailedNoEffect`、结果 `null`、错误写主人回答它没有发生。`Occurred`【推断，协调者没定】记 `Succeeded`、结果 `null`、错误为空：主人只说了效果发生了，没有人见过输出，不编造。子轮次里已有的结果保留：实时的情形里那次调用已有 `EffectUnknown` 的结果（`ToolEnd` 先于账本的回执写下，`src/tools/dispatch.rs:219` 对 `:231`），所以观察只在重启的情形里写进子轮次，F6 的测试不断言实时情形里子轮次的那个结果变了。
  - **证据只写 Work 知道的**：问题 id、回答记录的 id、执行与图、观察，都读自持久的记录（§4.4：同一个命令 id 重发时证据要一样）。不写「这一步的尝试没留下回答」：重启的情形里尝试可能写过回答产物，Work 没有核对过。
  - 主人在回答之前已对账了子尝试的（它不再待对账），主人的记录保留。
- **文档注释。** `CallStatus::Interrupted`（`src/runtime/agent_call.rs:152-153`，今天写「daemon 在它跑着时停下」）与 `AttemptPhase::Interrupted`（`src/harness/ledger/mod.rs:49-51`）的说明扩到「由不是主人的 actor 带证据对账、没有回答」。
- **问题文字。** Work 的问题（`src/work/graphs.rs:484-487`）写明回答也会了结这一步的尝试（协调者的选择）。F6 落实时的出入（2026-12-26）：只在这一步是委派的一步（节点记下了子调用，`NodeExecution.child`，与了结按的是同一个事实）时写，写成「这一步的尝试若还在等核对，回答也会了结它」。图的工具叶子效果不明时也问同样的问题，它没有自己的尝试；子 Agent 在完成过效果之后失败的一步也问，它的尝试已经结束，没有可了结的；无条件地写，这两种情形就不对。

### 5.5 剩下的与推迟的

- 剩下（收窄后的已知问题）：Work 在主人回答之前被改规格或被取消（之后在同一个环境上重开）时（两者都把待回答的注意事项记为被替换，`src/work/transition.rs` 的 `supersede_attention`），子尝试照旧占着 worktree、下一个回合被拒，出口仍只有 CLI。重启的情形由 C 补上（§1 第 3 条），不再算剩下的。G3 之后，改规格的情形也不再算剩下的（下面 G3 一条），只剩取消（之后在同一个环境上重开：新周期不看旧周期的图）。
- **G3（F7 之后的终审找到，2026-12-26）**：回合被暂停或 daemon 正常停下（`WorkDriver::stop`）打断时，Work 的租约停下，委派的一步正在跑的 shell 被结束、以效果不明失败，子尝试待对账、占着工作副本，图挂在效果不明上；回合提出的问题存下了却不应用（`finish_round` 只在没有暂停、恢复原因为空时应用报告），没有注意事项，F6 的了结（只看已回答的注意事项）无从发生；恢复之后每个回合在模型调用之前就以 `workspace_busy` 被拒，图续跑不了、问题再也提不出，出口只有 CLI。§4.5 与本节原先都没有看到这条路（暂停不经重启，`stop` 让回合跑完而不是打断它）。G3 的做法：`WorkDriver::select` 在 `release_answered_steps` 之后、开回合之前调 `ask_steps_in_doubt`，按图与账本找出仍在等的委派步骤（周期里没结束的图在等的决定是效果不明、节点记下了子调用、子尝试待对账、没有交接），经内部转换 `AskChildDecision` 在 Work 就绪、没有问题时把决定提成 Work 的问题（问题文字与回合提的同出 `WorkRuntime::child_question`），告知话题，这一遍不派发；主人回答之后 F6 的了结照常。
  - 权衡过应用回合存下却没应用的报告（任务给的例子之一）：它要先找到存报告的那一轮（只能借图的主人记下的回合尝试），报告没存下时（`graph_call_result` 失败、一轮里第二个要问的图）帮不上，改规格替换掉问题之后也帮不上；按图推出都不依赖。也没有从调度器开回合之前的位置走 `request_child_decision`：它把问题作为一轮的报告提交，那时没有这一轮。
  - 不要求图记下的规格修订与 Work 的相同：回答的路（`read_decision`、`reconcile_work_child`）不看规格修订；改规格不撤下停在效果不明上的图（`retire_parked_work_child` 只撤停着的与等审批的），不问它，下一个回合照样被拒，图也续跑不了（`resume` 要求规格修订相同）。所以回答之前改了规格的，Work 按新的规格再问一次。
  - 只问委派的一步、子尝试仍待对账的：别的决定（审批步骤、工具叶子效果不明）挡不住下一个回合，续跑图时照旧提出，主人先对账了子尝试的同样如此。事件沿用 `ReportProposed`：事件的种类存在 `WorkEvent` 里，不加变体；`InternalAction` 只做摘要、不存。持久形状不变。
  - G3 实施时找到、没有修：这一步的命令在被结束之前改过工作副本的，改动没有被确认（`confirm_effect` 只在命令成功时跑），回答之后下一个回合在准备工作副本时失败，Work 以 `EnvironmentChanged` 待恢复、只能取消（一次探针看到；H1 之六留了测试 `a_step_cut_off_after_writing_a_tracked_file_leaves_its_work_at_environment_changed`：改了受版本管理的文件、主人回答「确认已发生」之后停在 `EnvironmentChanged`，仓库忽略的输出不算；F6 的命令超时同样如此是推断）。要不要把主人回答「确认已发生」当作确认这次改动，是另一个决定，写进路线图的已知问题。
  - 出入：任务要的「决定不再待定时不问」的反例经公开入口造不出（只有 Work 的回答关上效果不明的节点，改规格、暂停、重启都不动它），测试改为主人先对账了子尝试的一例（不问、下一个回合开始），转换的守卫另有单测；改规格的情形超出任务说的暂停与停下，一并覆盖、加了测试。
- **H1 之一（G 步评审之后，2026-12-26）**：G3 的提问与 F6 的了结只在挑选回合时跑（`select`），所有并发槽都在用时调度器不挑选，所以恢复了的 Work 的问题要等别的 Work 的回合让出槽才出现，其间 daemon 重启就让它以 `EnvironmentChanged` 待恢复（§4.5 的就绪 Work 一条）。两者都不占槽：现在合在 `steps_clear`，槽满时每一遍对不在槽里的就绪 Work 跑一次（`clear_steps_while_full`），不看 Work 的会话是否还开着轮次。槽满期间了结一直失败的，每一遍记一次警告，直到有空槽、回合可见地被拒。
- **H1 之五（只改测试，2026-12-26）**：同一个周期里两步委派先后存疑的测试（第一步问、答、了结，下一个回合委派的第二步被暂停打断，恢复之后在任何模型调用之前问它）。出入：任务要的两步同时存疑在一个工作副本上造不出：存疑的一步结束它的回合，它的子尝试又以 `workspace_busy` 挡住别的步骤的尝试，所以按先后两步写。
- 就绪的 Work 自己的步骤尝试仍占着检出、又没人回答时（例如 Work 在回答之前被取消、之后在同一个环境上重开；改了规格的，G3 之后再问一次，H2 改了这个例子），下一个回合照旧失败、Work 进入 NeedsRecovery（Interrupted），不改成静默地等。
- 桌面端的待处理面板（设计的选项 B，含 Work 的审批）推迟。
- `Interrupted` 的意思变宽：将来把 `CallStatus::Interrupted` 读成「daemon 停了」的读者会读错一个被了结的步骤；今天没有读者到达已关上的节点。
- 了结依赖 `child_answer` 与节点的关闭在同一次提交里（`WorkRuntime::command_work_locked`）；哪天拆开，Work 可能在节点没关上时就了结子尝试。

## 6. 步骤

每一步单独提交，提交之后树能构建、测试通过；重构与行为改动分开提交。每步按 §1 第 5、6 条更新文档、跑检查。

已完成（2026-12-26），各步的提交（含评审后的修正）：

- F0：`a9f2b3f`、`548bb01`；评审后 `5d913ce`、`e5caf64`。
- F1：`6225f82`、`c25ce79`。
- F2：`72677c7`、`12efebb`、`ae46d82`；重构 `08f525f`；评审后 `2c13c86`、`48def1d`、`186897d`。
- F3：`9eeecef`、`c60f841`、`9e2c403`、`127d08e`、`22fac3f`；评审后 `381b63a`、`aac8702`；测试的修正 `e6e02a9`。
- F4：`bf94661`、`30352b7`。
- F5：`3804d11`、`1ca27a0`、`f297bee`、`0d8e1ba`；评审后 `ef092b7`。
- F6：`b19a22b`、`e642b6f`、`4396e58`。
- F7：`106e413`（只改文档）；评审后的修正见路线图「F7 评审后的修正」各条，同样只改文档。
- 另有 `8bc7970`：放宽一个不稳定测试的活跃时间预算，只改测试。
- G1（F7 之后的终审）：`7286e2d`，「不等了」照保持所在的阶段走（放弃中的直接放弃，过了确认的只再关轮次，重试用完时过了确认的也不转为放弃；出入，H2 补记：放弃中的保持被「不等了」时沿用重试存下的原因，重试用完或轮次撤回之后的放弃存的是原始的错误文字，与自动放弃写进 run 记录与通知的相同，不是 §0.2 定的「the owner stopped waiting for it」加清洗过的最近错误；只有上一次「不等了」放弃失败留下的才是它自己的那句），测试用只在测试里编译的一次性关轮次失败（`ContextCoordinator::fail_next_closes`，MMDB 没有能从本 crate 注入的写入故障，出入）；重构 `7d49431`（`SessionAgent::claim_queued`）与 `fb103c4`：队列的等待者认领之前读会话失败时不再丢下排队的消息，过一会儿再读（1 秒起成倍、最长 30 秒），会话被清除的输入读作 `Claim::Lost`；测试把输入的行换成读不出的值再放回（`inbox::input_key`，只在测试里编译），与 run 记录的测试同一种做法；读会话一直失败时撤回仍立即结束等待，测试用只在测试里编译的 `ContextCoordinator::fail_next_open_runs`（出入）。
- G2（F7 之后的终审，桌面端与 CLI）：之一 `122ec86`，桌面端连按两次停止时，撤回的结果与之前的合起来，有一次撤回就把文字放回输入框（`cancelActiveRun`），测试在 `desktop_mvp.rs`（`App.test.tsx` 的桩留不住流）。之二，撤回排队的消息只交回主人输入的文字：重构 `a95c415`（`inbox::sent` 交回入队时的内容）与 `5449183`，daemon 照 `/chat` 排列内容的规则读回（`server.rs` 的 `sent_message`），回应加 `attachments`，桌面端把文字与附件一起放回输入框（评审之后 `a5c80bd`：起初回应只加了 `hadAttachments`，桌面端提示重新添加，却说不出是哪些文件，提示 5 秒就消失，以前放回的占位行至少写着文件名；附件其实都在给模型的内容里，图片带路径与名字，文件的占位行由同一处写出、也就能读回）。出入：入队的行与受理记录都没有单独存输入的文字，只看内容的结构分不清「只输入了一行文字」与「只附了一个文件」（两者都是一段文字、对话与模型的内容相同），所以按文件占位行的写法认出它，一行与占位行一模一样的输入会读成附件（作为附件放回，路径不在时再发得到 400）；单独存输入的文字要改冻结的 `InputEnvelope`，没有改，路线图的已知问题写明（G4）。之三 `95193ad`，`miumiu session mode` 的模式与 `--plan` 说明加上对外部 agent 的说明（§2.4 只要求了 `--approve-writes`，这是同一个设置在 CLI 的另一个入口）。
- G3（F7 之后的终审）：重构 `faef62a`（问题文字 `WorkRuntime::child_question`、注意事项的写法 `transition::ask` 各有一个家）与 `2e277d6`：回合被暂停或 daemon 正常停下打断、委派的一步存疑而子尝试仍待对账时，主人恢复之后调度器在开回合之前问这一步（`ask_steps_in_doubt`、`AskChildDecision`），回答之前改了规格的再问一次（§5.5 的 G3 一条，含出入）。
- G4（F7 之后的终审，只改文档）：本提交。F7 的值列表补上 F6 改过的问题文字（下面 F7 一条与路线图 F7 的格式一条）；「H 线完成」回顾里已知问题的一句与已知问题照 G1 到 G3 对齐，已知问题加上 G2 留下的限度；「H 线之后的修正做完」一条、H 线设计 §3.9、§4.4、§4.7 与 §5.9 加上 G1 到 G3 之后的说明，功能文档的队列一条写明撤回也放回附件；路线图进度加「F7 之后的终审做完」一条，重申 G1 到 G3 没改持久形状（核对 `349db47..2e277d6`）。
- H1（G 步评审留下的小处，2026-12-26）：重构 `cf1cd62`（「这一步的尝试仍待对账」只写在 `AttemptRecord::awaits_reconciliation`）；`bd460d0`，所有并发槽都在跑回合时调度器照样问存疑的委派步骤、了结回答过的步骤（§5.5 的 H1 之一）；`12faf88`，投影的保持只给让结果仍欠着的尝试计数，只差关轮次的不再写出「13 of 12」（§3.5 的 H1 之二）；`1885007`，`project_reconciliation` 对重试已保持的键改为催它（§3.5 的 H1 之三）；只改测试的 `4deb857`（「不等了」关轮次两次失败的一支、队列等待者测试不再靠睡眠）、`41ad5be`（同一个周期里两步先后存疑，出入见 §5.5 的 H1 之五）与 `d1ca4d0`（改了受版本管理的文件、被暂停打断的一步留下 `EnvironmentChanged` 的限度）；文档 `21c085a`；评审后 H1 之七（`088a577`），`project_reconciliation` 只把重试会投影的键（harness 的结果）留给重试，回合的结果照旧自己投影；评审后 H1 之八（`4720ed3`），不计数的失败照样让等待加倍。持久形状没变，`miumiu-runtime-v5` 与 `mmdb-content-v5` 照旧冻结：H1 没有改存进 StateStore 或 MMDB 的类型，`HeldProjection` 只是内存里的读模型。
- H2（G1 到 G4 与 H1 之后的文档，2026-12-26，只改说明与文档）：`eeb233d`，`miumiu harness abandon-projection` 的说明与 daemon、harness、桌面端的注释写明「不等了」对已在放弃的回答不再试，动手之前读失败时保持原样（daemon 回 500，重试照时间表接着试）；文档 `afbece8`：功能文档写明只差关轮次的保持不放弃、之后带着回答关上；执行文档的投影重试与 `daemon-and-clients.md` 写明读失败时保持原样、放弃中的保持沿用重试存下的原因；执行文档的队列一条写明认领之前的错误一律当作暂时的；路线图「H 线完成」回顾的正常停下一句补上 G3 的条件，F7 的「剩下的」补上 G1 的残余；本文 §3.5 补上 G2 的限度，§5.5 换掉改规格的例子、去掉过时的行号，G1 一条补记出入。出入：任务说读不出的输入行让客户端的流开着，「直到撤回或重启」；照代码，撤回要读同一行、同样失败，客户端断开也不结束等待，结束它的是 daemon 停下、这一行又读得出或清除会话（删掉这一行，读作 `Claim::Lost`）；下次启动时队列的恢复读不出它，daemon 就起不来（都是读代码得出，没有测试），执行文档照这个写。代码行为与持久形状都没变。评审后的修正（只改文档）见路线图「H2 评审后的修正」：这种情形列入已知问题、写明出口，功能文档的撤回与重启两处写明这个例外。

- **F0（只改文档）：本计划与主人的决定。**
  - 提交一：本文。
  - 提交二：在现有文档里记下 O8–O11。H 线设计：§0 加一条带日期的指针；§11 第 10 条标为已定（甲，O8），换掉待定的措辞；新的 §11 第 11 条（研究 Work 走 ACP 时计划一行对到 `plan` 还是 `default`，待定，协调者的重新打开条件标为提议）；§9、§5.14、§5.15 与 §8 第 25b 步的待定措辞；「第 10 条没有默认值」那句；§4.7 第 20 步的出入加一条：主人推翻了「两者分开」（O11），由 F6 落实。路线图：「H 线完成」的待主人决定一条去掉第 10 条、留下研究回合的计划一行（§11 第 11 条）；agy `default` 的已知问题改写成与 Codex 那条一样的已知的、接受的风险（保留拒绝请求之后 agy 结束这一轮的尾句，提示的改正在 F1）；研究 Work 的已知问题写明主人停用、由 F1 落实、计划一行仍待定；进度加 F0 一行（含 O10）。功能文档：`harnesses-and-models.md` 里第 10 条的「待决定」改为已接受；`clients-and-daemon.md` 的 `acpAgents` 权限一条加上「agent 不问就做的，不会到 MiuMiu 与你这里」。描述今天研究 Work 走 ACP 的行为的文字留到 F1。
  - 检查（范围收窄）：在 `docs/` 里搜「第 10 条」「待主人决定」「交给主人决定」「留给主人决定」「要主人决定」「在主人决定之前」「待决定」「没有默认值」「modeHint」「研究 Work」「D1」「§11」「agy」，没有一处再说第 10 条或研究 Work 的去留待定；进度里带日期的历史条目照先例留着（第 27b 步评审后的修正之二被留下，由下一条记下主人的决定）。
- **F1（A，两个提交）。**
  - 提交一，模式提示与 CLI 说明。改 `locales/en.yml`、`locales/zh.yml`（新键，§2.4 的文案）、`desktop/src/components/HarnessControls.tsx`、`desktop/App.test.tsx`、`src/transport/harness.rs`。测试：`App.test.tsx` 模式选择的英文循环（`:989`）加英文脚注，中文循环（`:1043`）加中文脚注；`desktop_locales` 管两种语言的键对齐。文档：`clients-and-daemon.md` 的模式选择一条写脚注；`harnesses-and-models.md` 的 `acpAgents` 一行写模式选择已说明外部 agent 自己决定问什么；H 线设计 §11 第 10 条与路线图已接受的风险一条写明提示已改；进度一行。检查加 `nsh check`、`nsh test`、`desktop_locales`；`desktop/`、`locales/` 里不出现新的 `agy`。
  - 提交二，ACP agent 不跑 Work 回合。改 `src/harness/drivers/acp/mod.rs`。测试：反转 `work::tests::integration_tests::a_research_round_runs_on_an_acp_agent_in_plan`（`src/work/integration_tests.rs:756-801`）为 `a_research_round_pinned_to_an_acp_agent_is_blocked_before_dispatch`，夹具不变（Work 固定 `agy`）：`run_work` 返回错误；`ledger.current(run)` 为 `None`；`ledger.events` 里有 `routing_blocked`，解出的 `RoutingDecision` 里 agy 的候选 `available=false`、原因 `unavailable`、细节 `an ACP agent runs no Work round`；脚本化的 agent 没有新会话、没有 prompt；没有 `ReportProposal`；再调 `rt.settle_round(&ledger, id)`，断言 Work 的恢复原因有 `RecoveryReason::Interrupted`、没有结局。新加偏好的测试：规格偏好 `agy`、不固定，注册 builtin 与 ACP 驱动，`decision.selected` 是 builtin，agy 的候选不可用、细节同上。反转 `src/harness/drivers/acp/tests.rs` 的 `a_probe_starts_nothing_and_reports_the_version_last_given`（`:580-585`）：没固定的计划、固定的计划、固定的 `auto-accept-edits` 三种 Work 探测都不可用、原因同上、`checkout_rev` 为 `None`，改它的文档注释（`:564-566`）。Codex 的 Work 测试不变。文档：H 线设计 §5.10、§5.13 的 Work 一条、§5.14「研究 Work 可选 ACP」一条；路线图「H 线完成」里 H4 回顾的研究 Work 一句、研究 Work 的已知问题改成限度；`harnesses-and-models.md` Codex 一行删「同 ACP agent」、`acpAgents` 一行换掉研究 Work 的文字（照 §2.4「只有固定会被挡住」）；`clients-and-daemon.md` 的 `acpAgents` 加一条；`persistent-work.md` 的运行模式一条（研究 Work 交给外部 agent 那几句）；`docs/architectures/execution-and-llm.md` 的 `AcpDriver` 与 Codex `mod.rs` 两条。检查：默认构建没有新警告（没有不用的 `is_work`）；`docs/` 里每处研究 Work 走 ACP 的命中都写明已停用或指向 §11 第 11 条（F0 的收窄规则在这里收全）。
- **F2（B1，可拆成几个提交）。** 测试：harness 测试，被催的一次立即尝试、只在到点时计数（用合成的 `Instant` 调 `hurry(run, now)`：催过的那遍之后尝试数增加，账本的 `PendingProjection.failed` 不变，经测试辅助读）；daemon 测试，等在没保存的回答后面的消息催它的重试，10 秒内那一轮带着回答以 Completed 关上、消息开始；视图测试，`queued[].waits_for` 为 `Projection`、`failed` 取账本的值、`last_error` 已清洗，尝试进行时保持照旧显示；改写 `a_sessions_view_names_the_attempt_it_waits_on_while_a_message_queues`（`src/daemon/harness.rs:1378`，它断言 `queued_request`），`:1285` 按需改，并在 `src/`、`crates/`、`desktop/`、`docs/` 里搜 `queued_request` 改净；`miumiu chat` 等待行的纯函数单测（投影保持、对账保持、别的会话或没有排队时为空）。文档：`harnesses-and-models.md` 的队列与投影重试两条、`execution-and-llm.md` 的投影重试与队列两条、`daemon-and-clients.md` 的执行 Harness 一行（`queued`、`awaiting_projection`）；已知问题收窄；进度一行。
- **F3（B2，按 daemon、桌面端、CLI 拆提交）。** 测试：harness 测试，主人不等了：「given up」时轮次以 Failed 关上、原因写着，运行记录 Failed，没有待投影的，再调一次 404；「saved」时（先把运行记录放回）轮次带着回答以 Completed 关上；轮次已关时（关上、确认失败）回 409，运行记录保持 Completed；一遍进行时发出的放弃等它完了再动手，只写一条通知。daemon 测试：提交、排在保持的一轮后面、按打印的消息 id 撤回，得到 `Delivery::Withdrawn`；`retry-projection` 对别的会话或过期的键回 404。桌面端：`streamEvents.test.ts` 的解析用例；`App.test.tsx` 的标签、卡片、「不等了」发出键、重启后排队的一行与撤回放回文字；`crates/miumiu-native/tests/desktop_mvp.rs` 的假 daemon 加视图字段与路由。CLI：三个新子命令的解析测试。文档：`harnesses-and-models.md` 的队列一条（「现在重试」「不等了」、重启后撤回）与 CLI 入口一条（三个新命令）；`clients-and-daemon.md` 的桌面端（卡片、排队的一行、撤回放回文字）；`execution-and-llm.md` 的投影重试（pass 锁、主人的放弃与它的四种回应、自动放弃的守卫）；`daemon-and-clients.md` 的执行 Harness 一行（两个端点、按消息 id 撤回、会话保持一轮时的 409）；H 线设计 §5.9 加一条 H 线之后的说明；已知问题收窄或删掉；进度一行。
- **F4（C 的重构，不改行为）。** 提交一：共享的对账辅助（§4.4：准备命令、不发出），`reconcile_parent` 改用它、照旧经 `ledger.control` 发出，证据截断移到账本；加账本测试 `reconcile_from_ends_refuses_ends_that_miss_an_awaited_action`（漏了一个待处理动作：返回错误、没有返回命令、什么结果也没写、尝试仍待对账）；第 19 步第二遍的测试（`src/harness/tests.rs` 的 `ParkedCall` 几例）不改照过。提交二：Work 工具名的唯一来源、图 id 与图调用返回的函数；Work 图的现有测试照过。
- **F5（C 的行为，三个提交）。**
  - 提交一：`reconcile_ready` 只算未终止的图（§4.4）。测试（加 `feature-work-graph` 的门）：一个就绪的 Work，周期里唯一的图已 Failed，经生产入口重启：直接调 `WorkDriver::start_with_limits(1, graph_recovered, …)`，`true`、`false` 两支。不用 `start_driver` 或 `boot_driver`：它们传 `graph_recovered=false`（`integration_tests.rs:45`），未修的代码在 `:640` 先给 `CheckpointUnproven`，只断言「没有 `EnvironmentChanged`」在未修的代码上照样过。
    - 重启之前断言夹具走得到 `:729`：`work_children` 只有这一个图、Failed；Work 就绪、恢复为空、有绑定（没有绑定时 `:663` 先返回）、没有续跑点（有续跑点走 `:681` 的分支）；这个周期没有外部写的标记（有标记时 `:732-738` 照样给 `CheckpointUnproven`；`project_write`、`shell` 在执行之前就标，`src/work/coding_tools.rs:334`、`:354`，所以图里失败的那一步不能是跑到那里的写）。不要用 `driver.stop` 造夹具：它给每件没结束的 Work 加 `AwaitingResume`（`driver.rs:102-120`），Work 不再就绪，`reconcile_ready` 根本不看它。夹具例如【推断，没跑过】：手动跑一个回合，它的图在一个只读的步骤上失败，之后只回文字（结算为 `MissingReport`），主人重试。
    - 新调度器的模型给一个 `decision_turn(...)`（`:132`），`wait_for(.., WorkPhase::NeedsAnswer)`（`:92`），断言恢复为空、`model.request_count() == 1`：下一个回合排上并跑了（照 `the_next_round_starts_once_the_driver_closes_a_settled_rounds_turn` 的写法，`:312`），不只是没有 `EnvironmentChanged`。
    - 提交之前在未修的代码上核对两支都失败：`true` 一支停在 `EnvironmentChanged`，`false` 一支停在 `CheckpointUnproven`。
  - 提交二：启动时按图了结回合尝试（谓词在图模块里、单测在图引擎测试里；Work 的了结；`attach_intake` 之后的通知）。反转 `work::tests::integration_tests::b1::a_graph_step_waiting_for_approval_at_a_restart_made_no_effect`（`src/work/integration_tests.rs:1386-1481`）：保留设置、恢复调用与图、节点、回执、文件的断言，经生产入口重启：直接调 `WorkDriver::start_with_limits(1, true, …)`（`start_driver` 传的是 `graph_recovered=false`，`:45`），用 `GateModel` 让下一个回合停在模型调用。两支都断言：回合尝试 `Interrupted`，对账 actor `recovery`，`resolved_actions` 含 `plan-it`，审批仍作废，`round_receipts` 里 `plan-it` 为 `Succeeded`，恢复原因里没有 `UnknownEffects`。没过闸门的一支：Work NeedsRecovery、恢复原因只有 `Interrupted`；再要一次下一个回合排上之前的重启（§4.4 说的窗口）。调度器跑着时重试，下一个回合随即排上，窗口就没了；`driver.stop` 又给 Work 加 `AwaitingResume`。所以停下这个调度器，主人重试（去掉 `Interrupted`）、再恢复（去掉 `AwaitingResume`，`transition.rs:366-392`），Work 就绪、没有调度器在跑；然后同样经 `start_with_limits(1, true, …)` 重启：恢复为空、下一个回合排上（`GateModel` 的 `entered` 到了），不只是没有 `EnvironmentChanged`。去掉提交一的改动时这一段要失败。过了闸门的一支：Work NeedsAnswer、恢复为空；注意事项的子决定是这个执行的 `EffectUnknown`，选项为「确认已发生」「确认未发生」；叶子的效果是 `effect_unknown`；回答「确认未发生」之后图失败、节点 `operator_reconciled`、回执未提交，下一个回合开始。加一例：启动前先把调用的结果写进去，照样由 `recovery` 了结。新测试：续跑的图调用被重启打断，按它续跑的图了结（`resume_child` 的参数路径）；回合尝试等着一个没有图承载的动作时留给主人（没提问题，调用没有结果）；受理一级，启动时了结的 Work 的话题得到 `pending_attention`。新测试都加 `feature-work-graph` 的门。文档：路线图已知问题收窄到 §4.5 的剩下的；H 线设计 §3.3、§4.7 加 H 线之后的说明；`persistent-work.md` 的确定性恢复一条；`runtime-and-storage.md` 的 Work 一条写启动时的了结；`execution-and-llm.md` 内置闸门一条里过时的「自动判断在第 19 步」；进度一行。
  - 提交三：`settle_round` 用同一条规则，删 `child_explains_unknown`。测试：扩展「没有图承载的动作」那例，主人对账之后恢复原因只有 `Interrupted`、重试让 Work 能跑；一轮里一个解释得了的图调用加一个没配对的直接 `project_write`（照 `integration_tests.rs:281-302` 的写法经回合的轮次发出 `ToolStart`，调用 id `edit-direct`），主人对账之后仍有 `UnknownEffects`。`src/work/tests.rs:514-519` 与 `integration_tests.rs:281-302` 不改照过。文档：H 线设计 §4.7 记下规则从回答时（到不了）移到结算时；进度一行。
- **F6（D，三个提交）。** 提交一：注入 coordinator（准备）。提交二：`step_observation`（重构）。提交三：了结（辅助准备命令、经 `AttemptCoordinator::control` 发出，`ends` 照 §5.4）、文档注释与问题文字。测试：反转 `work::tests::integration_tests::b1::a_delegated_step_in_doubt_holds_its_checkout_until_reconciled`（`src/work/integration_tests.rs:1821-1899`）为 `answering_a_delegated_step_in_doubt_releases_its_checkout`，改写它的文档注释。第一个回合照旧手动跑在测试自己的 `sessions` 上，并让它活着：`AgentCalls::bind` 只能设一次（`src/runtime/agent_call.rs:407-409`），`start_driver` 建的第二个 `SessionRuntime` 绑不上 `services.calls`。回答之后用 `start_driver` 启动调度器，给它的模型一个 `decision_turn(...)`（`:132`）作下一个回合，`wait_for(.., WorkPhase::NeedsAnswer)`（`:92`），断言恢复为空（今天的第四个模拟回合只是文字，`:1845`，没有报告会落成 `MissingReport`）。F6 落实时的出入（2026-12-26）：调度器在 Work 等回答时、主人回答之前启动（生产里主人回答时调度器本来就在跑）。回答之后才启动不行：第一个回合委派的 shell 在这个周期上留下外部写的标记（`has_external_write`，实测为真），`WorkDriver::recover` 对就绪的 Work 跑 `reconcile_ready`，给 `CheckpointUnproven`，与了结无关。下一个回合的 `decision_turn` 处理 Work 的指示与主人的回答两个输入（`vec![1, 2]`）：不处理的话它们仍待处理，Work 问完问题又排上一个回合，模拟模型没有回合可给而失败。直接断言账本的事实：第二个回合的尝试存在且 Settled；子尝试的 `report.reconciliation.actor == "work"`，证据含问题 id、回答记录的 id 与「did not occur」，`resolved_actions` 是那次 shell 调用；子 run 的记录 Interrupted，子会话没有开着的 run。三支：「确认未发生」；「确认已发生」（「occurred」、回执已提交）；主人先对账子尝试（Failed、actor `owner`）再回答，子尝试保持 Failed 与 actor `owner`、下一个回合照常。去掉 `select` 里的了结，前两支失败。合起来的测试（§1 第 3 条）：重启 → Work 问节点的问题 → 主人回答 → 子尝试被了结 → 下一个回合运行。F6 落实时的出入（2026-12-26）：这个测试的回合照调度器的 `prepare` 带着环境认领（`graph_round` 认领时不带环境，回合与子尝试都没有工作区，子尝试挡不住下一个回合，测试就测不到了结）；daemon 停下用单独的运行时关掉来模拟（只丢下回合的 future 时，子调用在自己的任务上随即取消它的尝试，留不下存疑的子尝试）。`a_delegated_step_that_failed_after_an_effect_is_in_doubt`、`src/daemon/harness.rs` 里聊天的子卡片测试与第 19 步第二遍的测试不改照过。文档：`runtime-and-storage.md` 的 Work 一条（调度器开回合之前的了结）；`harnesses-and-models.md` 的恢复一条加 actor `work`；`persistent-work.md` 的运行模式一条换掉「两者分开核对…之后才继续」；H 线设计 §4.7 第 20 步的出入记下落实、§4.4 第 18 步的限度指向它；路线图已知问题收窄到 §5.5 的剩下的；进度一行。
- **F7（只改文档）。** 路线图记下本线做完；把「H 线完成」回顾里「H3 留下的三条」改一次，写明还剩什么；重申 `miumiu-runtime-v5` 是否仍冻结（应当是），并告诉主人重置一次数据。
  - F7 的结论（2026-12-26）：持久形状没变，`miumiu-runtime-v5` 与 `mmdb-content-v5` 照旧冻结，格式号没升。核对 `dd523b2` 之后的提交：`crates/mmdb`、`crates/miumiu-contracts`、`crates/miumiu-core` 没改；改过的 serde 类型只有 daemon 的会话视图（`SessionHarnessView`，新的 `QueuedInputView`、`WaitsFor`、`AwaitingProjection`），只经 HTTP 与 SSE 送出、不存；`AgentEvent`、`ControlAction` 没加变体，没有新的存储键；变的只是已有字段里的值（actor `work`，命令 id 的写法，ACP 的 Work 候选不记固定的提交，委派的一步效果不明时 Work 问题的文字：F6 加了「这一步的尝试若还在等核对，回答也会了结它」）。最后一项是 G4 补的（终审找到 F7 漏了它）：F5 在启动时以活着的图调用的操作 id（`tool/{run}/{调用}`）重发这个问题，Work 的内部转换按整个报告（含问题文字）做摘要，所以旧版本发过、不带这一句的问题重放时对不上（`IdempotencyConflict`），启动时记一条警告，这一轮不按图了结、留给主人对账；下面的重置让这种情形不会出现。G1 到 G3 同样没改持久形状（核对 `349db47..2e277d6`，见路线图「F7 之后的终审做完」一条）。主人改用这一版之前一次重置：先 `miumiu service stop`，再 `miumiu reset`。回顾句改为写 H3 留下的三条各自的残余，另加 F5 实施时找到的 `EnvironmentChanged` 一条（§4.5）。（2026-12-26 补记：一次重置不够了。fjall 从 2 升到 3 之后两个格式号升到 v6，在 v5 上重置过的要再 `miumiu service stop`、`miumiu reset` 一次，见路线图进度末尾 fjall 一条。）
