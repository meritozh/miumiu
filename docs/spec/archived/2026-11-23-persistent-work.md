# miumiu 持续工作：代码设计与实施计划

P1 与 P2 的本地实施方案。后置的 P3 与 P4 未获实施授权，历史验收结果仅适用于各自记录的构建。

版本：v0.24，2026-11-07。A1–A6 已完成，P1 已通过本地总验收。A4、A5 当时遗留的三项原生交互已在 A6 的 build-7 由用户实测通过。构建与证据见 [A6 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-06/work-a6/README.md)。B1 已通过[本地验收](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-06/work-b1/README.md)。B2 已实现并通过[本地验收](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-07/work-b2/README.md)。B3 恢复与并发已通过本地验收，包含最终构建的原生桌面复验。[B3 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-07/work-b3/README.md)。B4 已完成，P2 已通过[本地总验收](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-07/work-b4/README.md)。

产品依据：[持续工作与 Agent 协作计划](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/WORK-LIFECYCLE-PLAN.md)中的 D1–D10。开发依据：[项目开发准则](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/DEVELOPMENT.md)。本文细化 P1、P2 的代码结构、契约、实施顺序与验收；P3 外部接入、P4 推断接单继续后置。

各批次记录保留最终结论和已知限制。开发期间的逐次运行日志、原始状态快照和一次性复核脚本已清理。下文的运行目录和过程记录名称用于说明当时的验证步骤。

### 批次推进约定

按用户 2026-11-03 的要求，每次只执行一个批次。开始该批次的代码实现前，先核对源码并讨论核心设计、关键取舍和完成依据；用户确认后实现并验证该批次。批次结束报告实际变更、验证结果与遗留项，进入下一批次时重新讨论其核心设计。总体计划获准推进不替代每个批次的设计确认；无需在已确认批次内部反复请求相同授权。

### 桌面范围调整（2026-11-04，用户已明确）

后续产品界面只建设基于最新稳定版 gpui-kit 的 Desktop，TUI 支持和三端一致性从本计划移除。A3 已实现的 CLI 与验收记录保留为既有成果和诊断工具；A4、A5 的新增交互、状态管理与原生验收都面向桌面。A4 已移除桌面生产路径对 ChatTuiApp 的依赖，使用独立桌面会话控制及固定 gpui-kit 0.9.0。A4 源码回归和主要真实流程已完成，中文 IME 候选组合仍待人工实测；完整证据及边界见 [A4 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-04/work-a4/README.md)。

## 1. 基线与实施目标

设计与 A1 开发的源码起点：

- miumiu：`8d1f80abdc7661fd88743494c31bbc27ed6ed387`。
- mmdb：`7011e2aee16b827722c2a03f256fdc24ff15cc51`。
- 开发起点的 miumiu 改动只有讨论形成的项目文档，mmdb 工作树干净。当前实现进度见第 11 节；未完成批次的类型和方法仍是设计。

P1 的交付是完整的本地持续研究：自然交办、可见的工作身份、补充约束、暂停与明确恢复、持久报告、版本化验收，以及完成后的自然跟进。客户端退出不停止 daemon 中的工作；daemon 重启先恢复事实，等待明确继续。

P2 增加受信任项目的本地修改与验证、工作绑定的 Graph/子 Agent、跨层控制、有条件自动恢复和可配置并发。P1 的领域模型和客户端契约应能承载 P2，无需重新定义“工作”“完成”和“授权”。

本次实现涉及超过 8 个文件，并跨工作领域、执行运行时、存储和客户端。仍使用现有 Rust workspace、daemon、MMDB 和 Nucleus，不增加数据库、常驻服务或通用插件框架。

### 设计起点对实施的约束

| 设计起点事实 | 源码位置 | 实施含义 |
| --- | --- | --- |
| SessionRuntime 按默认 profile 创建会话；prepare_turn 生成新的 Chat run ID | [chat_runtime.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/chat_runtime.rs)、[factory.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/agent/factory.rs) | 增加持久身份、执行输入和已绑定执行配置，不能重复调用普通聊天入口来模拟工作 |
| RunEngine::begin 无条件写入 run；尚无查回既有执行的启动契约 | [run.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/run.rs) | 增加只创建一次的运行预留和启动结果，禁止覆盖同 ID 的既有记录 |
| ContextCoordinator 将回合输入保存为 UserMessage；恢复器按该格式重建 | [context/mod.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/context/mod.rs)、[recovery.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/context/recovery.rs) | 工作输入必须有独立来源类型，并同时接通持久历史、窗口恢复和界面投影 |
| StateStore 支持跨 namespace 原子批次、CAS 和有界游标扫描 | [mmdb/state.rs](https://github.com/meritozh/mmdb/blob/e6210bc56c774c6c89fdcdf7c39132ffff46e866/crates/mmdb/src/state.rs) | 复用同一物理存储；工作事实、待办、索引、回执一并提交 |
| MMDB validate_current 在一次调用中持锁，返回后不保留有效性保护 | [mmdb/context/records.rs](https://github.com/meritozh/mmdb/blob/e6210bc56c774c6c89fdcdf7c39132ffff46e866/crates/mmdb/src/context/records.rs) | 验收提交需要短时来源有效性保护，见第 5 节 |
| 工具快照不可变，支持 scoped registration；派发只检查 scope/digest | [registry.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/tools/registry.rs) | 在实际派发处接入工作控制；移除注册本身不能撤销旧快照的在途权限 |
| GraphEngine 与 RuntimeGraphExecutor 使用共享 feature/tool 配置；Runtime 启动既有恢复驱动 | [graph/engine.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/graph/engine.rs)、[runtime_executor.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/graph/runtime_executor.rs)、[chat_runtime.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/chat_runtime.rs) | 改为按执行身份解析配置，并区分 standalone 与工作拥有的 Graph |
| shell 设置 cwd 并启动宿主进程；output 收集结束后才截断 | [shell_tools.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/tools/implementations/shell_tools.rs) | P2 同时补齐进程拥有、取消、输出有界收集与退出结算 |
| Desktop 当前复用 ChatTuiApp，经 DaemonClient 访问运行时 | [desktop/engine.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/transport/desktop/engine.rs) | A4 迁移为独立桌面会话控制；通过协议复用 daemon 事实，解除对终端控制器的依赖 |
| runBudget 的三个上限默认均未设置 | [config.rs](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/src/runtime/config.rs) | 不引入隐式硬预算；已设置的预算不能通过工作续接而清零 |

2026-11-03 设计阶段的离线依赖解析曾因缺少 `anndists v0.1.5` 未完成，当时没有编译或测试通过结论。A1 开始后已按两个仓库各自的 Cargo.lock 下载依赖，未升级依赖或修改锁文件；验证结果按实际批次另行记录。

## 2. 总体设计

采用独立的深模块 `work`。`WorkEngine` 是工作命令与查询的统一 Interface，封装领域规则和原子提交；`WorkDriver` 消费持久待办，拥有工作执行任务。Session 是每轮工作的执行入口。P2 的 Graph 与子 Agent 是所属工作的子执行，继续维护自己的节点和效果事实。

```text
gpui-kit Desktop / 当前对话中的交办工具
（A3 CLI 为既有诊断入口）
                    |
            WorkEngine Interface
                    |
       领域规则 + WorkStore 原子提交
                    |
       工作事实 / 待办 / 事件 / 查询投影
                    |
                WorkDriver
                    |
          SessionWorkExecutor
                    |
          SessionRuntime / Agent
                    |
        ExecutionScope + ExecutionAuthority
              /                 \
       模型与工具             Graph / 子 Agent（P2）
              \                 /
               真实执行与持久回执
                    |
             WorkEngine 内部命令

WorkContext <----> ContextCoordinator <----> MMDB context
WorkStore --------------------------------> MMDB StateStore
Nucleus composition：构造、注入、启动屏障、资源回收
```

依赖保持单向：领域规则不依赖 Session、Graph 或客户端；执行运行时只认识通用执行身份和控制 Interface，不依赖 WorkStore。WorkDriver 连接工作命令与具体执行者。执行者通过受限报告入口返回结果，不直接写工作记录。

选择 Session 作为统一的工作执行入口，避免另建一套模型循环。Graph 完成表示子执行完成，不能直接替代工作交付。P1 使用具体的 SessionWorkExecutor；当前不引入可插拔 WorkExecutor trait，也不提供第二套 Graph 工作受理路径。

不采用“在 SessionAgent 上继续增加工作字段与分支”的最小补丁方案。它会把用户聊天的即时回合、持续工作的控制事实、报告验收和恢复调度集中在同一处，后续变化仍需跨调用者同步。

## 3. Module 与代码组织

| Module / 位置 | 持有的责任 | 对调用者隐藏的复杂度 |
| --- | --- | --- |
| `crates/miumiu-core/src/work.rs` | WorkId、AssignmentId、WorkBinding 等跨执行层稳定身份 | 不引入 MMDB、tokio 或工作状态写入能力 |
| `src/work/mod.rs`、`contracts.rs` | WorkEngine 的命令、查询、回执、报告与错误契约 | serde 细节和内部存储布局不泄露给客户端；可直接复用 RecordPin |
| `src/work/model.rs`、`transition.rs` | 工作事实、版本、不变量与状态投影 | 普通规则由明确的领域转换表达，不访问模型、文件或网络 |
| `src/work/engine.rs`、`store.rs` | 权限检查、幂等命令、事务提交、有界查询 | CAS、索引、事件序列和命令回执由同一 Module 维护 |
| `src/work/context.rs` | 原文、报告、产物引用及跨库意图与回执 | MMDB 应用对象类型、来源验证、失效与载荷读取 |
| `src/work/driver.rs`、`executor.rs` | 待办、排队、执行租约、回合结算与恢复 | Session 调用顺序、重复调度查回和任务句柄回收 |
| `src/work/intake.rs` | 明确交办、输入归属和前台语义提案校验 | 普通聊天、工作反馈、查询和控制的路由；不包含推断接单 |
| `src/work/tools.rs` | 前台受理/查询工具与 worker 报告工具 | 来源身份与当前工作绑定，禁止由模型选择自己的权限身份 |
| `src/runtime/execution.rs` | 执行配置、通用控制 Interface 和受限执行句柄 | 模型、工具和 Graph 共享控制语义；不保存工作阶段 |
| `src/work/environment.rs`（P2） | 工作目录、repo revision、工具实例与环境租约 | 准备、查回、失效检查、归档与清理 |
| `src/daemon/work.rs`、`work_wire.rs` | HTTP/SSE 适配与 wire 校验 | HTTP 错误映射、体积限制、游标与来源证据封装 |
| `src/transport/desktop/`、`src/daemon/client.rs` | 桌面专属会话/工作状态与通用 daemon 客户端契约 | 消息身份、事件补读、分页、冲突刷新、用户编辑态与所选工作关联；已有 `transport/work.rs` 继续承担 CLI 适配 |
| `src/composition/work.rs` | WorkEngine、WorkDriver 及工作工具的装配 | Nucleus service keys、依赖顺序与释放顺序 |

上述文件是职责落点，不要求每个类型独占文件。`WorkStore`、转换结果和后台任务协议保持 crate 内部可见。`miumiu-core` 不容纳整个工作聚合，也不为避免依赖而复制一套 RecordPin。

相对产品计划第 4.2 节的路径提案，本设计将报告、工作命令和传输契约放在 `src/work`，core 只保留执行层共同需要的稳定身份；不让普通运行时依赖完整工作领域。原 P1-01 的契约与行为用例仍在 A1 完成，按上述归属落实。

### WorkEngine 的 Interface

对用户入口仅暴露三类操作：`create`、`command`、`query`。HTTP、CLI 与自然语言工具都调用它们。

- `create`：目标、授权资源与动作、完成约定、原始交办引用、operation_id；返回稳定 work_id、revision 和受理回执。
- `command`：带预期版本的输入、修订、暂停、恢复、取消、回答、验收、重开或重试。权限主体由可信适配层构造，不能从 JSON 或模型参数中反序列化出来。
- `query`：列表、详情、事件、待决事项、交付版本与产物分页；只读查询不建立执行待办。

内部执行入口独立接受派工确认、输入投递回执、报告提案、回合结束及效果核对结果。它们携带运行时签发的 Assignment/Run 绑定，不能执行用户验收、解除人工暂停或扩权。

稳定错误至少包括：版本冲突、operation_id 内容冲突、来源失效、错误输入归属、派工已被替换、未授权能力、未解决效果、功能不可用和载荷超限。客户端依据错误类别处理，不解析自由文本。

## 4. 领域模型与版本

WorkItem 是稳定身份，工作中的每轮交付历史使用 `cycle_no`。一次 reopen 增加 cycle_no；它不创建新 work_id，也不清零预算。一次 Assignment 绑定执行会话与环境，可以包含多个 Run；新的派工 generation 阻止旧执行覆盖当前事实。

| 记录 | 核心内容 |
| --- | --- |
| WorkItem | work_id、当前 cycle、当前 spec/mandate、人工控制事实、当前 assignment、未处理输入摘要、结束事实、revision |
| WorkSpec | 不可变的目标与约束引用、交付要求、完成方式，以及相对上一版的变更依据 |
| Mandate | 原始用户依据、可操作资源、允许动作、权限版本、FeatureSnapshot 身份与可选预算 |
| WorkCycle | 该轮执行与交付关联、完成依据、独立的人工验收回执；历史 cycle 保留 |
| Assignment | assignment_id、generation、worker session、环境引用、执行配置摘要及有效性 |
| ExecutionRound | 直接以 run_id 为身份；固定本轮 spec、输入批次、派工 generation、启动与终结事实 |
| WorkInput | 原文引用、来源身份、工作内 sequence、输入用途，以及每次投递和处理回执 |
| Attention | 具体问题、问题版本、候选回答、阻断范围、原始答复引用及解决依据 |
| ReportProposal | 执行者的处理输入、产物、证据和下一步；尚未结算时不能成为工作完成事实 |
| Delivery | 不可变交付版本、产物引用、证据、适用 spec/cycle，以及可审阅资格 |
| WorkEvent / Receipt | 操作依据、业务变化、受影响版本和提交结果；事件用于审计与同步 |

工作事实采用当前记录加不可变历史，不引入依赖全量事件重放才能读取状态的框架。

版本分别解决不同问题：

- `revision`：工作聚合的并发修改与用户命令 CAS。
- `spec_revision`：目标、约束、授权及完成约定的适用版本；执行与报告必须绑定它。
- `control_revision`：暂停、取消、撤销和恢复的执行屏障。
- `cycle_no`：完成后的新一轮交付；旧验收不能跨 cycle 使用。
- `assignment_generation`：异步结果的拥有者是否仍有效。
- `input_sequence` / 固定输入 ID 集合：本轮真正接收和处理了什么。

token 用量和通知阅读回执不无故修改工作业务 revision，避免用户验收被无关指标刷新打断。

显示阶段继续使用产品计划的统一投影。`execution_active`、`stop_requested` 和全部阻断原因单独返回，避免“已暂停”掩盖仍在结算的动作。客户端不能通过设置 phase 改变工作。

### 关键领域转换

| 输入 | 领域结果 |
| --- | --- |
| 原目标内的补充、明确扩展 | 追加原始依据，必要时生成新 spec/mandate；旧执行依据失效，在安全位置交还控制 |
| 明确独立目标 | 新 work_id，保存与原工作的关联；重新建立授权，不继承全部权限 |
| 暂停 / 取消 | 先提交控制事实与 control_revision；取消还写入未交付结束原因；随后发出协作停止信号 |
| 新输入到达暂停工作 | 持久接收，保持暂停；不得因为有新输入而排队执行 |
| 已完成工作中的查询 | 从当前记录与历史成果回答，保持已完成，不唤醒 worker |
| 已完成工作中的明确修订 | 原 work_id 新 cycle，保留旧交付和验收，重新检查执行条件 |
| 验收 | 检查工作、cycle、spec 和 delivery 版本，确认无未处理相关输入或阻断项，保存人工回执 |
| 交付即完成 | 由运行时按预先约定检查并记录完成依据，不生成虚假的人工验收 |
| 取消后的跟进 | 可以查询；新的实施要求建立关联新工作，普通输入不能解除取消 |

## 5. 持久化与来源有效性

### 5.1 WorkStore

在现有 RuntimeStore 的 StateStore 中增加 `runtime.work_v1` namespace。按键前缀分别保存 work、spec、cycle、assignment、round、input、attention、report、delivery、operation、intent 和 event。工作正文与历史集合分开，禁止把所有输入和报告塞进一个不断增长的 WorkItem JSON。

同一次原子批次提交：工作事实变更、不可变历史、operation 回执、活动/待决/就绪索引、事件和后续待办。所有可变记录使用 expected_revision，新增记录使用 revision=0。相同 operation_id 和内容返回原结果，不同内容拒绝复用。

查询使用 `scan_page_after`，同时限制返回数量与实际检查的记录数量。列表按更新时间建立索引，在有界候选页内核对当前来源有效性后筛选阶段，与详情使用相同投影；来源撤回不依赖额外工作写入才能反映在筛选中。筛选页可以为空并携带续读游标，游标绑定筛选条件。调度按 ready 队列查询，输入和事件按工作与递增 sequence 查询。默认页 50 条、上限 200 条，每页最多检查 512 条索引记录；预览与 SSE 复用现有字段/事件体积限制，完整产物分页读取。

全局工作变更游标只排序已提交的工作事件。其分配与工作变更同批提交；跨工作竞争只重试内部序号分配，用户工作版本冲突直接返回。SSE 是失效提示，重连从持久游标补读，不能成为唯一事实来源。

### 5.2 原文与产物

使用 MMDB 应用自定义类型保存交办说明、范围变更、报告和产物索引；完整文本使用现有载荷能力。WorkStore 保存 RecordPin、运行身份和必要控制事实，不持有第二份可召回原文。

跨库步骤使用固定 operation_id 的 durable intent：先持久记录意图，幂等写 MMDB，核对 WriteReceipt，再提交工作关联与回执。崩溃后继续同一意图，不能以“请求已发出”代替“原文已经保存”。在提交结果无法确定时查询原回执，不能换 ID 重试。

工作产物通过 `work.save_artifact` 保存版本，再由报告引用；它只写当前工作产物，不开放任意项目文件写入。导出由用户客户端选择目标路径。模型侧每次保存有明确字节上限，超限返回错误，不能静默截断完整报告。

首版每次产物保存上限为 1 MiB UTF-8 正文，沿用 MMDB 32 KiB 载荷分块；超限内容由执行者拆成有独立身份的产物，最终交付引用完整集合。元数据及直接来源数继续遵循 MMDB 的记录和来源限制，超限不能通过截断引用来提交。

### 5.3 必要的 MMDB 小范围扩展

增加 `ContextStore::validate_current_guard`，返回 `CurrentSourcesGuard`。它在 MMDB 现有写锁内核对当前来源版本、可用性及可选 expected_epoch，并在 guard 生命周期内防止这些有效性事实被并发修改。

该 Interface 用于短小的同步提交：调用者先准备转换结果，再在 blocking 线程中取得 guard，执行 WorkStore 的有界原子批次，随后释放 guard。持有期间不得再次调用 MMDB、等待异步操作或执行模型/工具。锁顺序固定为 **context guard → StateStore 批次**，禁止反向持锁调用。

若提交同时涉及执行准入，先取得所属工作的控制锁，再按上述顺序提交；持有来源 guard 或 StateStore 写锁时不得反向等待工作控制锁。来源变化通知在释放 MMDB 写锁后送达，派发许可取得后不持锁等待实际动作。

这样，验收、发布当前交付资格及激活依赖特定资料的执行，不会落入“检查通过后资料先被撤回，工作仍提交成功”的窗口。它不是跨库写入事务：原文保存仍走意图与回执；这里只保护来源校验与工作事实提交之间的有效性。

修改限于 MMDB context 的验证 Interface 及其内部锁内校验复用，不更改持久格式、不引入 work_id，也不让 MMDB 认识 miumiu 的工作模型。验证必须覆盖“撤回先发生则拒绝提交”和“提交先发生则保留当时有效的历史事实”两种顺序。

之后发生的资料修订或清除不改写历史验收。活动工作失去必需依据时进入需要恢复；已完成工作保留完成历史，并显示相关证据当前不可用，不能自动重开。查询产物时继续使用 MMDB 的有效性规则。

## 6. 执行接入与控制

### 6.1 通用执行配置

`runtime/execution.rs` 提供 `ExecutionScope` 与 `ExecutionAuthority`。前者持有本进程中的 feature scope、不可变 FeatureSnapshot、工具注册租约、环境身份和控制句柄；后者负责模型请求与实际工具派发的准入、用量结算和停止原因。

Work 模块提供工作拥有的 authority 实现，普通会话使用现有控制语义。下层依赖这个 Interface，不反向访问 WorkEngine 的内部记录。拥有工作身份的执行若缺少有效 authority，应拒绝启动，不能退回普通聊天权限。

`RunContext` 增加可选的 WorkBinding，子执行只能继承并收缩它。持久绑定包含 work/cycle/assignment generation；权限句柄本身不可序列化，重启后由运行时核对记录并重新签发。

FeatureScopeId 的分配统一由工具运行时管理，避免 Session、Graph 和工作环境分别生成冲突 ID。AgentFactory 接受已绑定的 ExecutionScope 创建 Agent；不能通过修改全局注册、全局 cwd 或共享 FeatureSnapshot 切换工作。

模型准入同时用于普通模型调用与上下文 checkpoint 调用。工具准入放在 `ToolSetSnapshot::execute` 的真实派发处，并由 nested action 继承；内部自动重试也要重新准入。已取出的旧快照不能绕过暂停或撤权。

准入与暂停命令通过同一工作控制锁确定先后：先取得派发许可的动作视为已经在途；先提交的暂停阻止后续许可。许可不是“副作用必定发生”的证据，实际结果仍由原执行账本记录。

P1 的 worker 工具集合限定为批准的资料读取、web 读取、受限 context 操作和当前工作产物/报告。`context` 是复合写工具，需按具体 operation 收缩；不能因为挂在 knowledge/memory 下就开放撤回、清除、任意 action 执行或其他控制操作。前台工作控制工具仅注册到前台会话 scope，worker 不继承它们。

### 6.2 稳定 Run 身份与结构化输入

增加 `RunKind::Work`，明确区分工作执行与普通聊天。WorkDriver 在派发前确定 run_id，连同输入批次和 dispatch intent 持久保存。

RunEngine 增加 `begin_reserved` 契约：首次按 CAS 创建并返回可执行句柄；已经存在则返回当前记录。相同 ID、相同绑定查回结果，不重新开始；ID 相同但身份不同返回冲突。跨 namespace 的启动记录由 RunEngine 封装的提交对象参与 StateStore 批次，WorkStore 不直接编写运行记录的键或 JSON。

SessionRuntime 新增受限的工作会话入口，接收 ExecutionScope 和预分配 RunContext。将现有回合准备、执行、持久终结收敛到共享执行路径，普通聊天仍保留原有便捷入口，不复制一份 agent loop。

工作回合输入使用 `ExecutionInput`：包含输入 ID、原文引用、来源角色、用途及本轮适用 spec。ContextCoordinator 以带版本的系统 Notice 保存该帧，并接通恢复、checkpoint 和 Conversation 投影。模型请求中的协议角色可以按供应商格式适配，持久来源身份必须保持为工作输入，不能伪装成新的本地用户授权。

输入进度分别记录：接收、预留、进入持久模型历史、由有效报告确认处理。每次回合都有固定输入 manifest 与历史锚点。重复派发查回同一帧；新的恢复回合可以引用已有输入，但不复制原始交办为新授权。

### 6.3 报告与回合结算

worker 使用 `work.report` 或 `work.request_input` 提交结构化提案。工具绑定当前 WorkBinding，operation_id 来自可信工具调用身份。报告必须引用当前回合实际投递的输入、当前 spec 和已经保存的产物。

报告下一步为继续、请求决定、提交交付或停止等待恢复。P1 不接受无法核对的任意“等待外部”字符串；新增外部等待条件随相应来源接入。

有效报告保存后封闭本轮执行，不再派发新的业务工具。先保留报告工具结果和实际终结回执，再由 WorkDriver 提交 `FinishRound`：在同一批次中确认已处理输入、交付资格或 Attention，并在需要继续时保存下一轮待办。报告工具返回成功不直接让界面显示已完成。

新输入或 spec 变化使旧报告失去当前交付资格，但报告仍作为历史证据保存。缺少报告、效果未知、预算耗尽或无有效进展时，生成明确恢复原因。继续报告必须有未完成目标、下一动作以及新的来源/产物/已处理输入依据；重复相同进展指纹不得形成无界续接。

### 6.4 预算与槽位

P1 即记录 root worker 跨回合的用量，并保存生效预算。默认预算仍为空；新建工作显式提供的限额优先，否则使用当前可选 runBudget 作为该工作执行的累计限额，同时保留单次调用的限制。普通聊天的既有 runBudget 语义不变。

模型派发前以稳定调用 ID 预留，返回后结算；压缩调用也计入。token 上限按模型请求的已知输入估计及输出上限预留，实际计费用量单独保存；无法确定的用量保留未结算事实，不当成零。达到或无法确认剩余额度时停止新增调用。

P2 在同一账本上增加 Graph、子 Agent 和并行预留，不另建第二套工作预算。预算跨重派工、重开和进程重启保留；等待人的时间不计活跃执行时间。

P1 同时最多一个工作执行；普通聊天、查询与控制不占该槽位。等待答复或审阅后释放槽位，但正在收尾的工具仍占执行租约。就绪工作按轮次公平排队，刚收到人工答复的工作可优先一次，不能无限抢占其他工作。

## 7. 自然交办与客户端契约

### 7.1 受理路径

明确的界面操作和 CLI 命令直接进入 WorkEngine。已有明确绑定的消息携带 work_id 和依据版本。状态查询读取工作投影；暂停等明确控制直接提交，不进入 worker 队列。

自然语言使用当前前台对话中的受限工具形成 `IntakeProposal`，由 WorkIntake 核对当前用户输入的原始引用、动作与可用权限，再提交 WorkEngine。它不为每条消息额外增加一轮模型分类，也不建立长期主 Agent。

模型提供语义判断，运行时提供授权身份。模型不得自行填入“这是用户指令”、来源 actor 或任意原文 ID。第三方引用、工具结果和已有研究材料不能作为新的用户授权依据。存在实质歧义时在原对话中提出具体问题；未明确交办的讨论不先创建工作候选。

同一个原始输入与受理动作生成稳定 operation_id，工具重试和请求重发返回原受理回执。界面显示目标、范围和工作关联，用户可以自然纠正。普通聊天继续即时回答；当前工作能力不可用时明确返回功能缺口，不将一次普通聊天执行冒充持久受理。

查询、说明和评审答复先区分用途。验收必须对应用户当前看到的 delivery 版本；修改要求不同时解释为接受。独立目标与原目标扩展继续遵循 D4、D5，不依赖时间间隔强制拆工作。

### 7.2 daemon 与桌面入口

增加以下稳定资源：

| 入口 | 用途 |
| --- | --- |
| `POST /v1/work-items` | 创建工作并返回持久回执 |
| `POST /v1/work-items/{id}/commands` | 带 operation_id、expected_revision 的领域命令 |
| `GET /v1/work-items`、`GET /v1/work-items/{id}` | 有界列表与当前详情 |
| `GET /v1/work-items/{id}/events` | 按游标读取历史 |
| `GET /v1/attention` | 工作待决事项列表 |
| `GET /v1/work-items/{id}/deliveries` | 当前及历史交付版本 |
| `GET /v1/work-items/{id}/artifacts` | 有界列出产物名称、不可变版本、确切引用与来源，供审阅和导出发现 |
| `GET /v1/work-items/{id}/artifacts/{artifact_id}` | 分页读取元数据与正文，检查工作归属和来源可用性 |

命令覆盖 append_input、revise、pause、resume、cancel、answer、accept、reopen、retry。A3 已提供对应 `miumiu work` 子命令；桌面使用同一 daemon 契约，导出沿用产物读取，由桌面原生文件选择确定目标路径。模型 worker 仅能使用第 6 节的报告与产物工具。

daemon 的 Work wire 类型放在独立文件，server.rs 只挂载路由。新增 Work SSE 事件时将 `DAEMON_API_VERSION` 从 1 升到 2，客户端与 daemon 同批升级；URL 前缀继续使用现有 `/v1` 资源命名。旧客户端应在版本检查处停止，不把未知事件或阶段解释为完成。

Desktop 持有独立的 WorkClientState，保存当前选择、分页游标和服务端投影，通过 DaemonClient 与 daemon 交互。界面提供工作关联、列表、待决回答、暂停/继续、当前交付与历史 cycle。收到事件只失效或合并对应版本；SSE 丢失触发补读。输入编辑态与用户当前选择不能被后台刷新覆盖。

本地通知基于已提交的受理、Attention、可审阅和恢复变化，按工作及版本去重。普通进度留在详情；未变化的等待不重复通知。

## 8. WorkDriver、启动与恢复

WorkDriver 由 daemon 的 Nucleus composition 拥有，持有 JoinSet、执行租约和停止信号。通知通道只用于唤醒；持久 ready 索引是待办依据。启动、每轮结算和有界定时检查补偿丢失的唤醒，禁止每次扫描全部历史。

启动顺序：

1. 打开 RuntimeStore 与 context，检查工作 schema 和功能兼容性。
2. 完成 context pending intent 与底层 Run/工具结果恢复。
3. P2 完成 Graph 效果核对；此时只核对，不启动工作拥有的 Graph。
4. 恢复 WorkItem、输入、报告、租约与未完成跨库意图，形成可解释状态。
5. 绑定当前工具、资料及环境，重新检查授权和预算。
6. 开放调度：P1 对重启前未完成执行设置明确继续要求；P2 仅放行符合条件的工作。

第一阶段人工暂停、待决和待审阅保持原事实。收到普通新输入不自动解除重启产生的恢复要求。用户明确继续仅解除指定工作的相应恢复原因，其他原因仍需核对。

P2 自动恢复只处理授权有效、资料有效、环境可查回、执行结果可核对、预算允许且当前有待办的工作。普通 read-only 重试沿用已有工具契约；未知写入不得自动重放。旧 Run 保留终结事实，需要模型接续时创建新 Run 并引用恢复依据。

关闭顺序为：停止新受理/派工 → 保存控制与恢复意图 → 通知 Session/Graph/子进程停止新增动作 → 等待在途结果与报告结算 → 释放 scope 注册和环境租约 → 关闭底层运行时与存储。超时保留未知结果和恢复原因，不把超时当成已经停止。

清除普通聊天记录不删除工作事实。工作内部 session 不允许通过普通 session clear/undo 绕过工作控制；相关原文被显式清除时按来源失效处理。客户端退出也不得调用工作取消。

## 9. P2 执行环境与 Graph 接入

### 9.1 环境与工具实例

每个工作保存 EnvironmentRecord：工作目录、资料根、仓库身份、base revision、分支/worktree、配置摘要、shell 授权及准备状态。P1 使用获准的资料根和只读工具；P2 编码工作按确定的 base 建立独立 worktree。准备前写意图，准备后查验实际目录并保存回执。

相同准备意图查回同一环境，目录失踪或存在不匹配修改时进入恢复，不自动覆盖。非代码工作使用独立产物目录。保持每件工作的实际工具实例和注册租约，不能仅给 prompt 附一个路径。

文件工具由该环境的 Sandbox 构造；shell 的 cwd 同样绑定该环境，但继续以宿主用户身份运行。worktree 和文件工具限制不提供 shell 的文件或网络隔离。已授权的本地修改与测试可以直接执行；发布、外发等动作需要对应授权。

### 9.2 Graph 拥有关系

GraphRun 增加显式执行拥有关系，区分 standalone 与 WorkBinding。Graph 父子关系仍只描述 Graph 血缘，不把 Session run ID 塞进 parent_run_id 冒充 Graph 父节点。

NodeExecutionRequest 携带执行绑定。RuntimeGraphExecutor 按绑定获取 ExecutionScope；Graph 的 feature/tool 契约捕获、效果身份、重规划和兼容性校验也按 run 解析。效果身份包含环境身份及规范化实际目标，不能让两个工作中的同名文件共用效果键。

GraphNodeExecutor 的契约查询增加 run/execution 参数，现有 standalone adapter 使用默认环境。工作子 Agent 继承 WorkBinding、环境和预算，并对能力做收缩；不新建不受工作控制的默认 worker profile。

底层 Graph 恢复仍核对节点与效果；工作拥有的 Graph 交回 WorkDriver 决定是否推进，WorkflowRunner 不启动它们。Graph 的 resume、approval、effect-resolution 等现有操作入口同样检查 owning work，不能绕过人工暂停。核对一个 effect 不自动解除其他恢复原因。

### 9.3 进程与写入证据

把 shell 进程管理收敛到 `src/tools/process.rs`：持有 child/进程组，持续排空 stdout/stderr 但有界保留，记录退出码、截断与超时；暂停/取消后停止新派发，在需要中止时终止所属进程组并等待回收。不能只丢弃 Future 或根据一个 PID 声称已停止整个动作。

沿用当前默认 30 秒、最大 120 秒和每路 64 KiB 输出保留值，先修正生命周期与有界收集，不顺带改变默认执行范围。重启后遇到无法确认是否仍在运行的进程，核对身份与效果，不能仅凭可能已复用的 PID 操作新进程。

编码交付记录 base/head、实际 diff 或工作区内容摘要、验证命令与 cwd、退出码、日志和产物引用。修改后旧验证资格失效；测试通过不替代人工验收。环境归档保留目录与引用，清理必须是显式操作，拒绝删除有未保存修改或仍被工作引用的环境。

P2 增加 `work.maxActiveWork`，默认 1，显式增大后启用工作级并发；子执行仍计入所属工作的控制与预算。运行时同时约束实际活动执行，不能只限制列表中显示为“执行中”的工作数量。

## 10. 能力启用、兼容与回退

增加 Cargo `feature-work` 和能力 `orchestration/work`，纳入 standard/research 的内置模板；minimal 保持现有组合并返回 feature_unavailable。新配置只有 `work.maxActiveWork`（P2）与请求中的工作预算/授权参数，不增加新的账号、后台进程或推断接单开关体系。

内置 profile 模板新增能力时更新其版本；用户已经保存的显式 profile 不静默扩权。配置入口说明缺少的能力，用户明确启用后生效。工作 worker 使用由 Mandate 收缩后的 profile，不能继承 standard 的全部工具。

工作 schema 单独校验。已有聊天记录继续可读，不自动转成工作。只增加 `schema_version` 数值不能保护旧 writer：当前旧 Graph 读取代码没有校验该值。

采用有业务含义的兼容闸门：工作 root run 使用新增 `RunKind::Work`，并在产生任何工作执行效果前持久保存。旧二进制的 RunKind 反序列化无法接受它，启动时 Run 恢复失败，不能进入工作 Graph 的驱动阶段。工作相关运行记录保留，不因清除聊天视图而删除。仅有排队工作、尚无 run 的状态也不得被旧版本宣称已恢复支持。

实施验收必须在副本上运行固定旧基线二进制，验证其实际拒绝和零新增执行效果；不把上述源码推断当成验收结果。新版本还需拒绝未来未知 work schema，避免新的旧 writer 问题。

不支持直接用旧程序写入任何已有工作数据的目录。旧基线遇到 `RunKind::Work` 会拒绝启动，但仅排队、尚无 run 时可能启动并进行普通恢复写入，不能据此视为支持工作恢复。回退先由新版本停止新受理与派工、结算在途执行并保留恢复证据，再在独立目录恢复升级前的一致备份。原目录和新版本产生的工作历史保留供查阅；文件修改、shell 或外部效果不会被恢复数据库自动撤销。

不修改 MMDB store format，不做自动旧目录迁移，不通过删除工作记录或修改 schema 字段伪装兼容。

## 11. 实施批次

批次按依赖顺序推进，可分别评审和验证。每个批次保持既有聊天可用；尚未闭环的新入口不作为已交付能力启用。P1 在 A6 后独立可用，P2 在 B4 后独立交付，不依赖 P3、P4。

### P1：本地持续研究

| 批次 | 实施内容与主要位置 | 完成依据 | 原任务对应 |
| --- | --- | --- | --- |
| A1 领域与事务 | 新增 core 工作身份、work contracts/model/transition/store/engine；实现 cycle、spec、控制事实、输入与完成转换；增加 MMDB CurrentSourcesGuard | 通过真实 StateStore 接口验证幂等、并发旧版本、暂停/取消、两种完成路径、逐轮历史及来源撤回竞争；普通聊天契约保持 | P1-01、02、03 |
| A2 执行契约 | 修改 RunEngine、SessionRuntime、AgentFactory、ContextCoordinator、agent loop 和 ToolSetSnapshot；接入 RunKind::Work、ExecutionScope、稳定启动、输入历史、模型/工具准入及 root 用量 | 同一派发只执行一次；普通聊天兼容；工作输入正确恢复；暂停后无新派发；续接不重置已设预算 | P1-04、05、07 的基础 |
| A3 研究纵向闭环 | 实现 WorkContext、报告工具、WorkDriver、Nucleus 装配、daemon 工作路由与 CLI；先接通显式交办到报告/验收/暂停/恢复 | CLI 可完整运行一件真实研究工作；关闭客户端仍执行；重启 daemon 只恢复事实；报告结算后才进入可审阅 | P1-04、06、07、08 |
| A4 桌面自然交办与跟进 | 迁移到最新稳定版 gpui-kit 并解除桌面对 ChatTuiApp 的依赖；实现 WorkIntake、前台受理工具、来源与请求绑定；在桌面对话接通补充约束、查询、验收、重开及关联新工作 | 明确交办直接形成可见回执；实质歧义才询问；查询不唤醒 worker；第三方材料不授予权限；重复消息不重复受理 | P1-03、05、08 |
| A5 桌面工作管理体验 | 在 gpui-kit 桌面实现 WorkClientState、工作列表/详情、待决回答、版本审阅、通知去重和 SSE 补读；协调 daemon API v2 | 桌面与 daemon 持久事实一致；控制不被执行队列阻塞；断线重连、刷新、旧版本验收及用户编辑保留得到验证 | P1-08 |
| A6 P1 验收与启用 | 完成固定资料的真实研究、约束变化、两种完成路径和故障用例；更新产品/架构实际状态；完成 standard/research 能力启用与旧版本拒绝验证 | 保留输入、工作事件、产物、验收及失败证据；P1 独立可用；无 P3/P4 后台候选评估 | P1-09 |

A2 提前实现 root worker 的累计预算与控制，是持续续接正确性所需；原 P2 的预算任务在此基础上扩展到 Graph、子 Agent 和并发，不重复实现。

### P2：编码环境与可靠恢复

| 批次 | 实施内容与主要位置 | 完成依据 | 原任务对应 |
| --- | --- | --- | --- |
| B1 环境与进程 | 实现 environment、工作 scoped 文件/shell 实例、进程生命周期及环境准备/归档；扩展交付证据 | 两个环境的同名文件互不混淆；中断准备可查回；输出受限；暂停/退出能解释进程及实际效果；旧验证不用于新文件版本 | P2-01、02、07、08 |
| B2 Graph 与子执行 | 修改 GraphRun/NodeExecutionRequest/GraphNodeExecutor、RuntimeGraphExecutor、delegate、Graph 控制入口和 WorkflowRunner 拥有关系 | 工作子执行继承环境、权限与预算；两个工作不共享快照；Graph 核对和用户暂停不可被其他入口绕过 | P2-03、04 |
| B3 恢复与并发 | 实现 WorkDriver 恢复协调、启动屏障、跨执行用量预留、maxActiveWork 与公平调度；接通新 Assignment generation | 仅满足条件者自动恢复；未知写入不重放；无双重驱动；重开不清零；等待释放槽位而在途效果仍被拥有 | P2-05、06、08 |
| B4 故障与交付验收 | 双工作修改与验证，覆盖 dispatch/效果/回执/checkpoint/报告各中断点；执行旧二进制拒绝与回退演练，更新实际实现文档 | 固定源码及构建可重现，每个实际动作有证据，恢复与回退结果可解释；P2 独立交付 | P2-09 |

### A1：领域与事务实现及验证完成

A1 建立可以通过真实存储验证的工作领域 Module。它接收已经持久保存的原文和产物引用，提供命令、状态查询与执行待办事实；实际资料写入协调、模型运行和用户入口分别在后续批次接入。A1 完成不等于用户已经可以运行持续工作。

1. **规则集中、职责明确。** `WorkEngine` 持有工作命令的语义；`transition` 在显式输入上计算合法变化，`WorkStore` 提交变化并维护索引。后两者属于 Module 内部 Implementation，调用者不能分别调用它们拼接业务流程。core 仅增加稳定身份，工作契约和业务规则留在 `src/work`。
2. **事实分开保存，阶段统一派生。** 人工控制、当前执行、阻断原因、交付和完成各有带明确语义的类型；不提供任意设置 phase 的入口。完成依据区分人工验收与预先约定的交付即完成。重开增加 cycle，历史完成与验收保持不变。
3. **并发与幂等由同一提交保证。** 命令携带 operation_id 和预期工作版本。先查已有操作回执：相同请求返回原结果，不同内容拒绝复用。新操作用 CAS 原子提交工作事实、历史、索引、事件、回执与待办；不能先改状态再补写待办。资料正文继续保存在 MMDB，工作记录保存引用。
4. **可信用户命令与执行事实分开准入。** 用户命令需要可信来源与所见版本；内部报告、回合结束等携带所属 cycle、spec、assignment generation 和 run。A1 校验这些关系及完成条件，A2 接通真实执行身份的签发。过时报告可作为历史保存，不能让当前工作完成；暂停期间接收输入不解除暂停。
5. **来源有效性覆盖提交窗口。** 在 MMDB 增加 `CurrentSourcesGuard`，保护核对来源到工作提交这一小段同步操作，保持第 5 节的锁顺序。MMDB 不认识工作模型，也不修改持久格式。

源码核对补充了一项必要的存储契约：原 `StateStore::apply_namespaced` 将 CAS 冲突返回为 `InvalidArgument(String)`。A1 已增加结构化的 `StateRevisionConflict`，携带冲突记录和 expected/actual revision；保留现有批次 Interface，不新增平行存储抽象。WorkStore 据此区分用户版本冲突、内部游标竞争和真正的存储错误，不依赖错误文字。提交结果不确定时保持原 operation_id 和待核对状态，在确认持久结果前不返回成功或触发执行。

A1 实现涉及超过 8 个文件，集中在 core 身份、`src/work`、MMDB context/state/error 与对应行为验证。运行时执行、daemon 路由和客户端界面按后续批次接入；后续界面范围已调整为桌面端。

完成依据是通过 WorkEngine 和真实 MMDB/StateStore 验证：重复请求不重复受理；旧版本竞争有明确胜者且无部分提交；暂停/取消保持控制事实；迟到报告不覆盖当前版本；两种完成路径与逐轮历史正确；撤回与验收的两种提交顺序均正确；关闭重开后可查回相同工作和操作回执。验证覆盖这些行为和主要故障风险，不按私有函数数量编写镜像测试。

实施中补齐了两项同属事务正确性与有界查询的细节：回执重试在返回已提交结果前调用 `StateStore::confirm_durable`，避免把提交失败后的内存可见性当成持久成功；新增 `scan_page_after` 同时限制活跃结果与实际检查的记录数量，工作页最多检查 512 条记录，遇到历史删除标记时允许空页携带续读游标。旧分页方法的行为保持兼容。

报告结算单独放在 work Module 内部的 `settlement.rs`，集中处理报告、真实终结、输入处理回执、待决事项和交付之间的关系。已采用过的进展依据按 cycle 保存独立索引，重复材料或只更换下一步描述不能形成无界续接。上述实现仍未接入模型执行或 daemon 入口。

2026-11-03 最终验证通过：MiuMiu workspace 共 713 项测试，其中新增工作领域用例 24 项；MMDB workspace 共 316 项测试，包含 1 项文档测试。minimal/research 两种构建检查、两仓库格式及 diff 检查通过。结果见 [A1 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-03/work-a1/README.md)。本批次交付领域与事务基础，不宣称真实持续研究或客户端工作流程已完成；A2 的后续设计确认与实现结果见下节。

### A2：执行契约实现及验证完成

A2 把 A1 的持久工作事实接到现有 Session 执行路径，交付可验证的受控执行入口。最小范围是 root worker：稳定启动、独立输入历史、模型与工具准入、跨回合用量和停止后的结果结算。报告工具、自动调度、自然语言受理、daemon 路由及客户端入口沿用 A3–A5（后续范围已调整为桌面端）；Graph、子 Agent 和 shell 环境沿用 B1–B3。本次不新增模型供应商、账号、MCP、服务或依赖，不启用用户工作入口。

源码核对依据：

- `RunEngine::begin` 当前无条件写 Run；`SessionAgent::prepare_turn` 总是创建新的 Chat 身份。
- `AgentFactory` 自行分配 scope，并将默认 profile 与每轮 runBudget 注入 Agent；普通会话创建入口没有工作拥有关系。
- `ToolSetSnapshot::execute` 核对 scope/digest，但不核对工作控制。旧快照和 `rig_bridge` 的内部重试都会再次经过这里，适合统一接入准入。
- `ContextCoordinator::begin_turn` 只写 UserMessage；恢复器同样以 UserMessage 识别回合起点。已有 Notice 可承载带版本的工作输入帧，需同时更新恢复和投影。
- 普通模型与 checkpoint 已共享 `AgentRunControl`，但控制器每轮重建，用量只在内存累计；响应没有 usage 时当前不会形成独立未知记录。
- RuntimeStore 已使用带存储身份校验的不透明提交对象组合跨 namespace 原子批次，可复用该模式协调 Work 与 Run。

依赖关系为：

```text
WorkEngine（工作规则、控制、用量账本）
  ├─ RunEngine 提供的启动提交对象 → 同一 StateStore 原子批次
  └─ 签发 ExecutionScope / ExecutionAuthority
                  ↓
        SessionRuntime → Agent / 共用 agent loop
                  ├─ ContextCoordinator：输入帧、恢复、checkpoint
                  ├─ 模型准入与结算（包括 checkpoint）
                  └─ ToolSetSnapshot：实际工具派发准入
                              ↓
                    真实结果及持久回执
                              ↓
                    拥有该执行的工作
```

回执方向是执行结果回传；下层依赖通用执行 Interface，不读取工作存储或计算工作阶段。

**1. 工作拥有执行，Session 复用现有执行实现。**

`RunContext` 和 `RunRecord` 增加可选 WorkBinding，旧记录缺省为空；增加 `RunKind::Work`。工作执行必须同时持有匹配的持久绑定与本进程签发的不可反序列化 authority。身份、scope、feature digest、spec/control revision 不匹配即拒绝；带工作身份却没有 authority 时不允许进入普通聊天路径。

`runtime/execution.rs` 持有通用 `ExecutionScope`、准入许可、停止原因和结果契约；`work/execution.rs` 实现工作侧控制与签发，`work/usage.rs` 封装工作用量规则。工作事实与计费记录仍由 WorkStore 提交，不另建存储。SessionRuntime 增加工作拥有的会话入口，AgentFactory 接收已绑定 scope；普通聊天和工作共享回合准备、agent loop 和持久终结实现。

工作会话的拥有关系随运行事实保存，不能只靠 session ID 前缀或临时内存标记判断。普通聊天创建、输入、clear/undo 和会话回收入口不得重新绑定或改写它；控制通过工作命令进入。P1 worker 不开放 delegate 或 Graph 启动能力，B2 再接通真实子执行继承。现有 standalone 路径保留。

工具运行时统一分配 scope 身份，AgentFactory 和 composition 使用同一分配契约；不继续把不同拥有者的计数器或外部 scope 数值直接当作同一身份。ExecutionScope 拥有工具注册租约及撤销控制，旧快照在 scope 失效后仍须通过准入检查。

**2. 启动分为持久预留与唯一领取，重试不重复执行。**

先由工作执行入口确定 run_id、输入 manifest 和绑定，使用 RunEngine 封装的启动提交对象，将 WorkRound、工作回执、输入预留以及含 `RunKind::Work` 的运行预留同批提交。提交对象验证共享 StateStore 身份，WorkStore 不拼装 Run 的键或 JSON。

随后 RunEngine 以 CAS 领取这次预留，只有首次领取者取得不可复制的启动许可。查询、命令回放和重复领取返回当前持久记录，不再次得到许可；同一 ID 携带不同绑定或 manifest 必须冲突。普通 `begin` 不接受工作 Run，避免绕过受限入口。该流程细化第 6.2 节的 `begin_reserved`：创建预留可参与工作事务，取得执行资格则是单独的唯一领取。

提交回执不确定时先按原 operation_id 查回并确认持久性，不能根据内存可见性开始执行。领取后进程中断但尚未调用模型，也不盲目重放该 Run；P1 启动恢复只核对并保留中断事实，明确继续时创建新的 Run 并关联旧记录。此处保证同一运行预留不会被两次启动，不宣称外部请求具备端到端 exactly-once。

**3. 输入帧保存来源身份，投递回执保存执行进度。**

增加带版本的 ExecutionInput，保存当前 WorkBinding、spec、输入 ID、用途、原文引用及受限呈现。ContextCoordinator 将它保存为独立的系统 Notice，稳定 event ID 由 run_id 推导；模型协议可使用供应商支持的消息角色，持久历史始终标为工作输入。它不能被 UserAuthority 当作新的人工授权。

工作输入帧和来源引用同时接入模型窗口恢复、checkpoint、回合终结及 Conversation 投影；工作入口要求可用的持久 context，不退回只保存内存聊天的路径。先查回或写入同一历史帧，再提交 A1 的 DeliverInputs。若历史写入成功而投递回执丢失，通过固定帧身份补回执，不重复追加。有效报告仍是输入被处理的依据。

运行结束只提供真实执行终结事实。本批次没有报告工具时，测试通过 A1 的内部报告契约检查结算；没有有效报告的真实执行不得被当作工作完成。

**4. 暂停与派发共享控制闸门，阻止新动作而保留在途事实。**

工作命令与准入由同一工作控制拥有者串行确定顺序。暂停、取消、spec 更新、报告封闭和恢复阻断提交成功后，旧 authority 不能取得新许可；如果许可先取得，该动作已在途，后来的暂停不会抹掉它。控制只持锁到准入与必要的持久预留结束，不持锁等待模型或工具。

需要来源保护时，锁顺序仍为工作控制 → context guard → StateStore；禁止反向进入。命令提交结果未知时先关闭本进程的新准入，查回确认后再按持久事实核对，不能因为尚未返回成功而继续派发。

普通模型请求与 checkpoint 都接到同一准入契约；工具在 `ToolSetSnapshot::execute` 中检查。内部重试每次重新检查，嵌套 action 继承同一 authority；复合 context 工具按实际 command 准入，未知命令拒绝。工具可见性和执行准入使用同一授权策略，不仅在 prompt 中要求模型遵守。

A2 接通 scope、操作级策略及受限工具实例的注入，验证缺失或过期策略不能回落到默认工具集。A3 负责实际研究资料、产物和报告工具的装配；文件实例沿用现有 Sandbox，工作授权不能扩大其范围。工作报告封闭后仍允许保存已经在途的结果、用量和终结回执，这些保存不视为新的业务动作。

**5. 工作累计预算与单轮控制分开，未知用量不按零处理。**

工作保存独立的生效预算与累计账本。新建时，显式限额优先；未指定项按当时的 runBudget 补齐并固化，配置中同样未设置则保持无上限。普通聊天继续使用现有每轮预算。之后的续接、重派工、重开及重启不清零；明确修改限额也不删除历史消耗。

每次模型请求使用稳定调用身份预留调用次数、输入估算和实际输出上限，checkpoint 走相同路径。真实重试或回退若被允许，要重新准入并计入各自请求；同一结算回执不能重复累计。请求返回后保存实际 usage，释放可确认的剩余预留。

未返回 usage、请求结果未确定或中断前未闭合的活跃时段，保留明确的未结算记录。设置了相应限额但无法确认剩余额度时，以独立的 `UsageUncertain` 恢复原因停止新请求，不与工具效果未知混用；普通 Resume/Retry 不清除这笔记录。没有配置该资源上限时仍保存未知事实，但不因此新增预算阻断。预留估算与实际供应商用量分别记录，不把估算称为精确账单上限。

活跃时长累计实际执行区间，等待人答复和审阅不计入。进程中断留下的开放区间不能按零结算，也不能用重启后的整段墙钟差冒充活跃时间。A2 交付账本与核对契约，A3 的恢复协调负责展示和消费阻断原因。

**完成依据与风险。**

主要假设是同一 data root 由一个 daemon 和一个工作执行拥有者管理。共享提交对象验证存储身份，authority 验证执行拥有者；重复创建独立工作控制拥有者或外部直接写工作 namespace 均不在合法调用契约内。没有这些约束，暂停与准入的内存排序就无法成立。

验证围绕真实存储与执行 Interface：重复/并发派发只产生一次模型启动；不同绑定复用 ID 被拒绝；输入历史成功但投递回执丢失可查回；冷重开保留输入身份；暂停与派发的两种先后顺序明确；旧快照、工具重试、嵌套调用和 checkpoint 不绕过停止；在途结果完整结算；缺失 authority 或受限策略失败关闭；多回合、压缩和重开共享预算；缺失 usage 与开放时段不清零；普通聊天与 standalone Graph 回归通过。

使用现有确定性 provider/tool 测试接头记录实际调用次数和输入，持久化仍用真实 MMDB/StateStore，不调用外部供应商即可验证 A2。真实研究任务仍在 A3/A6 使用已配置的 provider 和资料验证。执行 `cargo fmt --all --check`、core/work/runtime/context/agent/tool 相关测试、workspace 全量测试及 minimal/research 构建；共同类型变更涉及 desktop 编译路径时补做 desktop check。

预计修改超过 8 个文件，分布在 core/run、work、runtime/run/chat/context/conversation、AgentFactory/agent loop、tool registry/bridge/types 和 composition 的 scope 接入。结构调整用于统一执行契约，不再创建另一份模型循环。模型与 UI 的用户入口保持现状，批次可合入并通过契约验证，完整持续研究随 A3–A6 独立阶段交付。

新增持久 Work Run 后不能让旧二进制继续写该数据目录；回退沿用第 10 节的一致备份策略，不删除工作记录来恢复兼容。本批次使用隔离测试目录，不迁移用户数据、不提交或发布。

**A2 实际落地与接入边界。**

执行准入集中在 `runtime/execution.rs`，工作控制与签发集中在 `work/execution.rs`，用量账本和核对集中在 `work/usage.rs`。`RunEngine` 的预留提交对象位于其私有 `reserved` 子模块；Run 预留、工作回合和会话归属同批提交，唯一领取与活跃时段预留同批提交。工具 scope 改用 ToolRegistry 的统一分配器，避免不同组件自行编号后发生冲突。

普通聊天与工作共用持久会话归属键。普通聊天在创建、历史写入、clear/undo 前领取归属；工作不能占用已有聊天缓存或原始历史。`SessionRuntime::create_session` 改为返回 `Result`，相关 daemon、Graph、示例与测试调用者已适配，避免对归属或存储错误无界重试。工作会话不进入普通会话缓存，也不执行普通聊天的语义记忆抓取。

`SessionRuntime::run_work` 消费唯一启动对象，复用既有回合执行与终结路径。它保存 Run 结果和活跃时长，不自行伪造报告或完成 Work；A3 的 Driver 将消费运行终结事实并接入报告与调度。未返回 usage 的请求和未关闭的活跃时段保留为可查询、可核对的记录，核对要求同一运行的原始证据；预算默认值只在创建时固化，重开与新派工继续累计。

A2 的工作执行入口均为 crate 内部契约；生产装配尚未调用，保留相应未使用代码警告。测试接头使用真实 MMDB/StateStore 与现有确定性 provider/tool；没有调用外部模型，也没有启用自然语言受理、daemon 工作路由、Graph/子 Agent 工作执行或 shell。MMDB 与 A1 记录的源码哈希一致，本批次未修改其源码或两仓库锁文件。

2026-11-04 最终验证通过：MiuMiu workspace 共 724 项测试，其中 A2 新增 11 项执行契约用例；minimal、research、desktop 编译检查及两仓库格式/diff 检查通过。验证前后源码一致，MMDB 沿用 A1 未变化源码的 316 项测试记录。验证结果见 [A2 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-04/work-a2/README.md)。A2 当时完成内部执行契约，尚未开始 A3；后续已确认的 A3 设计与实施见下节。

### A3：研究纵向闭环实现及验证完成

A3 将 A1、A2 接成可由 CLI 完成的显式研究流程：交办、读取获准资料、保存产物、报告、等待回答或审阅、人工控制及中断后明确继续。推荐最小完整方案是一个 daemon 拥有的 WorkDriver、一个工作执行槽位和既有 Session root worker；不增加可插拔执行器或第二套模型循环。自然语言受理、Desktop 工作界面、Work SSE、默认模板启用及 Graph/子 Agent 工作执行仍按 A4–A6、B2 推进。

A3 实施前源码核对发现的接入点（保留设计背景）：

- `WorkEngine` 已有命令、报告提案、FinishRound、ready 查询及累计用量，尚无实际工作原文/产物协调与后台驱动；ready 索引不包含在途工作，启动核对需要独立的未结算执行索引。
- `SessionRuntime::run_work` 保存 Run 终结和活跃时长，但没有将真实终结交给 Driver。报告会设置 `execution_sealed`；现有执行控制把它视为撤销，直接接入报告工具会使正常报告走取消路径，必须建立独立的报告终结语义。
- `ToolInvocationContext.invocation_id` 已携带稳定工具调用身份；ContextCoordinator 已有带 era、operation 和载荷的持久历史意图，可沿用这一模式。
- 现有文件工具接受 Sandbox；web 工具逐跳核对公网地址，但尚无工作 origin 授权。不能直接把全局工具快照作为研究 worker 的实际授权。
- Nucleus 已统一管理注入、启动恢复和异步资源回收；daemon 请求已统一核对本地 capability、API 版本与可选 bearer token。当前 API 版本是 1，新增 Work SSE 时再按 A5 升到 2。

依赖与事实流向为：

```text
CLI → daemon Work Adapter → WorkRuntime 的受理/命令/查询 Interface
                              ├─ WorkContext → MMDB 原文、产物与写入回执
                              └─ WorkEngine → 工作事实、索引与待办
                                                   ↓
                                           WorkDriver（唯一拥有者）
                                                   ↓
                                  受限工具 + SessionRuntime root 执行
                                                   ↓
                                   报告提案 + 真实工具/Run 终结回执
                                                   ↓
                                           WorkEngine 统一结算
Nucleus：构造与启动屏障、持有 Driver、停止与等待回收
```

WorkRuntime 是工作 Module 对传输入口的完整 Interface，负责原文保存到领域命令的协调，不复制 phase、完成或授权规则。WorkEngine 继续持有领域不变量；Driver 只安排执行与核对事实；Session 和 agent loop 仍只依赖通用执行契约。下面五项已获用户确认，作为本批次实施依据。

**1. 原文、资料与产物由 WorkContext 统一保存，受理回执以持久结果为准。**

CLI/HTTP 提交文字、资料范围、交付要求和完成约定，不提交可自选的 UserAuthority、actor 或 Run 绑定。daemon 在现有本地身份校验之后构造可信用户来源。工作创建需要明确的交付要求；完成方式默认人工审阅，`on_delivery` 必须在交办时显式给出。命令沿用 operation_id 和 expected_revision；CLI 在第一次发送前显示 operation_id，超时重试保持原 ID，版本冲突返回当前版本，不自动把修改套用到新版本。

WorkContext 负责交办原文、范围修订、资料观察、报告正文与产物版本。正文留在 MMDB 载荷中，工作记录保存引用和归属索引。原文/产物写入采用持久意图 → 固定身份 MMDB 写入及回执核对 → 工作关联/回执提交；准备阶段的有界载荷只用于恢复，不参与召回，关联成功后清理临时载荷，保留摘要与引用。意图记录 context era，失效或已清除的旧 era 不得重新写回。客户端断开不撤回已持久受理的工作。

产物保存保留稳定 artifact_id、不可变版本、正文 SHA-256、工作/cycle/run 与确切来源；单次正文上限 1 MiB UTF-8，普通工作命令上限沿用 128 KiB，正文分页读取上限沿用 64 KiB。报告只能引用该工作已保存的产物版本和有效资料，不能把任意同用户 RecordPin 当成本工作的交付。读取或导出再次核对归属、来源可用性和确切版本；导出由 CLI 写明确目标路径，默认不覆盖现有文件。

**2. 工作工具依据真实资源收缩，并返回可引用的资料事实。**

SessionWorkExecutor 在领取启动资格前装配本次工具与提示词。使用授权 FeatureSnapshot 与 Mandate 的交集，工作模型沿用已有 general route，不增加工作专属模型配置。文件读取根须规范化并位于现有 daemon Sandbox 内；多个获准资料根以绝对路径选择，各自使用受限实例，不改变全局 cwd，也不扩大现有 Sandbox。

web fetch 在初始 URL 和每次重定向上同时核对精确 HTTP origin 与现有公网地址规则。web search 只有交办明确授权搜索服务 origin 时才开放；返回搜索结果不代表授权访问结果站点，后续 fetch 仍逐项核对。来源工具先持久保存实际返回资料及 URL/路径、时间、摘要和截断状态，再把确切 RecordPin 与有界呈现交给模型；截断资料不能被标为完整原文。

复合 context 工具继续按 command 收缩，P1 工作工具仅读取本工作输入、资料与历史可达的记录，保存带当前工作来源的研究笔记和关系；不开放撤回、清除、任意 action 或未授予的其他工作产物。普通聊天现有共享上下文语义保持。产物与报告使用明确的工具操作授权，扩展 A2 的 typed grant，不能伪装成只读工具或滥用 context command 字符串。

装配 `work.save_artifact`、`work.report`、`work.request_input`，所有身份由当前执行句柄和 invocation_id 决定。前台工作控制权限不进入 worker；文件写入、shell、delegate、workflow 和 MCP 不进入本批研究执行集合。scope 同时拥有工具与工作提示词注册；提示词中的资料根、交付约定与真实工具授权一致，不继续显示默认聊天的工作目录或完成指引。

**3. 报告封闭业务动作，真正终结后才能形成交付。**

`work.report` 提交已处理输入、产物版本、来源、新进展和下一步；`work.request_input` 使用相同报告契约形成带具体问题及候选回答的 NeedDecision。一次调用的幂等身份来自 Run 与稳定 invocation_id，不能由模型填写。先确认正文与报告提案均持久保存，才返回工具成功。

为执行契约增加独立的“报告已提交”终结事实。报告成功后不再调用模型补一句总结，也不派发后续业务工具；agent loop 保留报告工具结果，对同一模型响应中尚未派发的工具调用记录未执行结果，等已在途结果与用量落盘后保存正常的报告终结。它与暂停、取消、预算阻断和错误分别表达，不能以普通 Cancelled 充当报告成功。

Session 返回带 run_id 的执行结果，Driver 仍以持久 Run、工具回执及工作回合为结算依据，幂等提交 FinishRound。只有当前报告、输入处理、资料和交付条件均有效时才进入可审阅或按预定约定完成；普通模型文本、Run 成功或报告提案单独存在均不能完成工作。暂停/取消/新约束先发生时，旧报告保留为历史，不解除控制或覆盖当前交付。

报告后进程中断只补齐能由持久证据确认的结果：完整工具回执与成功 Run 已在，但 FinishRound 缺失，可以补结算；只有报告提案而没有真实终结时，保留中断事实，不能推测执行成功。继续报告仍使用 A1 的新进展与去重规则，缺失报告或重复进展进入明确恢复状态。

**4. daemon 拥有唯一 Driver，启动只核对，停止必须收回执行。**

Nucleus 工作装配持有 WorkRuntime、Driver 任务及停止句柄；Driver 持有 JoinSet 和唯一工作执行槽位。持久 ready 索引是调度依据，通知只作唤醒；每次提交和结算唤醒，并用 5 秒有界补查弥补丢失通知，空页按游标继续。保留现有每页默认 50、最多 200、最多检查 512 条记录限制；新增未结算执行与待恢复意图索引，避免运行时扫描全部工作历史。

工作按最早就绪顺序轮转，续接排回队尾。人的回答可优先一次，优先资格在领取时消耗，随后至少让一个已就绪的其他工作先行。等待答复和等待审阅不占槽位；已在途的模型、工具和结算仍由原执行租约持有。普通聊天、查询及控制直接走自己的契约，不排入工作执行队列。

启动先完成 Context/Run 的既有恢复，再核对工作意图、未结算回合、报告、调用用量和活跃时段，最后开放受理和调度。重启前已可结算的交付可以恢复成可审阅；未完成且可能继续执行的工作必须有明确继续要求，不启动模型。人工暂停、待回答、待审阅和其他恢复原因保持。记录恢复原因的来源，`resume` 只解除停机引起的继续要求和对应中断事实，不清除未知效果、未知用量、失效资料或预算阻断；旧 Run 不重放，需要接续时生成新 Run。

停止先关闭受理和新派发，写恢复事实并关闭所有活动工作的新准入，再等待在途调用、报告和 Run 结算，最后撤销 scope、等待 Driver 退出并关闭底层存储。接入现有 Runtime shutdown 的总时限；超时必须返回错误，保留未结算调用与开放时段，不把丢弃 Future 当作远端已停止。P1 没有子进程工具，最终本地任务仍要 abort-and-join，确认无本地任务持有存储后才返回。配置重载不得替换仍有租约的工作拥有者；模型/能力变更按现有 reload 契约生效，旧句柄不能据此扩大授权。

**5. 先交付显式 CLI 流程，能力开启与兼容变更分阶段落实。**

增加计划中已有的 Cargo `feature-work` 与 `orchestration/work` 能力，以及一个进程内 Nucleus 工作装配。A3 显式编译该 feature 并在隔离配置中授予能力；不自动改用户 profile，standard/research 内置模板的默认启用仍留在 A6。未编译或未授权时返回明确 feature_unavailable；minimal 维持现状。

HTTP 复用现有鉴权、请求 ID、体积限制和错误格式，在独立 work/work_wire 文件提供第 7.2 节的工作、命令、事件、待决、交付和产物资源，并增加有界 `GET /v1/work-items/changes`。变更查询只读，不触发模型。A3 不向既有 SSE 加入新事件类型，协议版本仍为 1；Work SSE 和桌面工作状态随 A5 升级到 2。

CLI 通过 DaemonClient 调用同一 Interface，提供 create/list/show/events、append/revise、pause/resume/cancel、answer/accept/retry/reopen、deliveries/artifact/export；所有变更保留来源和预期版本。创建支持受限资料目录、精确 web origins、交付要求、完成方式与可选预算，至少指定一种资料范围；普通命令默认提交后退出。`show --follow` 只在该客户端存活时按 1 秒间隔读取持久变更游标，Ctrl-C 只结束观察，不取消工作。A4 将复用这些契约接入自然语言，不另建一套工作控制规则。

**实现范围、验证与回退。**

预计修改超过 8 个文件：新增 work/context、driver、executor、tools 与工作运行入口，composition/work，daemon/work、work_wire 和 transport/work；修改 WorkEngine/Store 的意图、归属和恢复索引，执行授权与 agent loop 的报告终结，AgentFactory/SessionRuntime 的工作提示词、模型路由和结果契约，以及 feature/Cargo、daemon client/server、CLI 分发及文档。它们共同构成 A3 的可验收流程，不将其中任一中间步骤宣称为本批交付。

验证使用真实 MMDB/StateStore 和既有确定性 provider/tool 接头，覆盖重复 HTTP/CLI 请求、保存正文后回执丢失、重复工具报告、报告与暂停/新输入竞争、同响应后续工具未派发、旧产物引用拒绝、越权路径与重定向、双工作公平轮转、客户端退出、停止时在途结算、重启零模型调用与明确继续、未知用量阻断、普通聊天和 standalone Graph 回归。测试通过 Interface 验证这些行为，不按私有函数布局或测试数量塑造实现。

执行 workspace 全量测试、两仓库格式/diff 检查，额外运行启用 `feature-work` 的 workspace 测试和 research/standard/desktop 编译检查；minimal 编译检查应继续通过且不暴露工作能力。MMDB 若没有源码变化沿用已绑定的验证；若确需契约修改，先说明原因并完成其对应与全量验证，不为便利复制持久化语义。

真实研究验收在隔离 data root 完成一个公开资料任务：比较 Tokio 官方 graceful shutdown 与 JoinSet 文档说明的任务结束行为，保存带确切来源的研究产物，并完成 CLI 人工审阅；另用可控制的执行验证等待回答、暂停/继续和 daemon 重启。记录源码、构建、非敏感配置摘要、命令退出码、工作事件、逐轮报告、原始输入、产物版本、用量和终结回执。公开资料任务只上传该测试问题及取得的公开文本；不用用户仓库或历史对话作为模型输入。

2026-11-04 只读预检：OpenRouter 公共模型目录以及上述两个官方资料 URL 均返回 HTTP 200；现有 general 主模型仍在目录中，旧 fallback 未在目录中。本机配置缺少当前要求的 agents，memory 路由仍使用旧名称，因此验收配置在隔离目录按当前 schema 显式构造，复用既有 OpenRouter 凭据与已配置主模型，移除该隔离配置中不存在的 fallback，不改实际用户配置。此次仅检查目录和资料可达性，未验证鉴权后的模型生成；真实调用与工具调用能力是实施后的验收项，失败须保留结果，不能以目录可达代替通过。不需要新账号、API key、MCP server、外部服务或 CLI 依赖。

本设计依赖同一 data root 的单 daemon 所有权；若允许多个独立 writer，同一进程的控制闸门不足以保证停止与准入顺序，因此继续使用现有进程/存储租约并拒绝第二个拥有者。交付来源合法不证明研究质量，人工审阅仍是独立事实。

本批不更改 MMDB store format、不迁移用户数据、不提交或发布。实验数据可保留在隔离目录；已有工作数据不能通过降级二进制直接继续写入，回退仍采用第 10 节的一致备份方案。A3 完成不代表 A6 的默认启用、旧版本拒绝演练或完整 P1 验收已经完成。

**A3 实际落地与验证进度。**

WorkRuntime 统一持久受理和传输查询，WorkContext 使用固定 operation 身份及 context era 协调正文、归属和不可变产物版本。新增 artifact 索引的有界列表，使 CLI 能从交付发现名称和版本，再按确切引用读取、校验摘要和导出。文件源使用逐级描述符打开及 `O_NOFOLLOW` 防止目录祖先被替换为符号链接；web 在每一跳核对精确 origin 和已有公网规则。研究工具实际名称使用 provider 兼容的 `work_save_artifact`、`work_report`、`work_request_input`；语义仍对应上文的工作操作，身份来自 execution handle 与稳定 invocation ID。

Driver 直接复用 SessionRuntime，不新增执行器 trait。报告成功具有独立终结语义，同响应未派发的工具留下拒绝回执；结算查验报告正文的确切操作回执、对应工具成功终结、Run 终结和现有领域条件。ready/回答优先/未结算执行/待处理输入均使用有界索引；旧 A1/A2 存储在启动阶段幂等补建新增索引。

Nucleus 拥有 Driver 及唯一执行槽位。停机先关闭受理并登记恢复事实，再等待调用与结算；超时或恢复写入失败也必须 abort-and-join 本地任务，并等待所有工作拥有的阻塞存储写入及共享 ContextCoordinator 已派发的历史/checkpoint 写入。两者复用同一个内部 BlockingTasks 生命周期实现，调用方 Future 被取消不释放仍在执行的写入租约。该等待可能超过协作停机预算，但必须返回超时/失败，不能提前声称本地资源已释放。daemon 继续完成其余清理和 PID 撤销后传播关闭错误。重启只核对持久事实；resume 不能清除未知用量、未知效果等其他原因。

A3 在隔离 profile 显式授予能力，general 路由经用户选择使用已配置 Codex 登录。OpenRouter 401 与失效的旧 Codex 型号均单独保留；仅验收配置改为当前模型目录中的 `gpt-6.1-sol`。本批没有修改用户实际配置或 MMDB 源码。新增直接依赖 `sha2 0.10.9` 为正文和导出核对 SHA-256，MiuMiu 锁文件记录这一新增直接依赖。2026-11-04 最终验证通过：启用 feature-work 的 workspace 共 738 项，默认 workspace 共 727 项；minimal、research/standard/desktop + work 编译检查及两仓库格式/diff 检查通过。验证前后源码一致。最终二进制使用既有 Codex 登录完成公开资料研究，6 次模型调用、9 次成功工具调用后形成交付，CLI 导出及显式接受成功，冷重启后的完成记录、用量和产物字节一致，进程与端口均已关闭。源码、二进制、逐轮报告、原文、产物、退出码及历史失败见 [A3 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-04/work-a3/README.md)。A3 完成显式研究流程；A4 桌面自然语言受理、A5 桌面管理与 A6 默认启用/完整 P1 验收仍按原计划另行推进。

### A4：gpui-kit 桌面自然交办与跟进已实现，IME 原生验收待补

A4 在最新稳定版 gpui-kit 桌面的普通对话中接入 A3 已有的持久工作能力：明确交办后立即给出受理回执，后续可以补充要求、查询、回答、控制、验收，以及在完成后要求修订或提出关联的新目标。当前对话负责理解，工作仍由 daemon 中的 WorkDriver 执行。最小完整方案是独立桌面会话控制、gpui-kit 原生交互、一个 WorkIntake Module、两个前台工具和现有聊天协议的幂等请求扩展；不另设意图分类模型、长期主 Agent 或后台候选扫描。

2026-11-04 核对了 A3 的 157 个 MiuMiu、83 个 MMDB 源码/构建文件，均与其最终验收清单一致。本批的实际接入依据是：

- `ContextCoordinator::begin_turn` 已持久保存真正的 UserMessage，`ContextTurn.user.pin` 可以作为当前用户原文依据；工作输入走另一条 `begin_execution` 路径。
- `ToolInvocationContext` 已由 harness 绑定 scope、Run 和 invocation，但没有不可伪造的当前人工输入句柄。只检查 `RunKind::Chat` 或工具参数中的原文引用不足以建立受理授权。
- `WorkRuntime` 已封装原文、意图、回执和 WorkEngine 提交，但目前把 CLI/HTTP 请求正文保存为用户输入。不能直接把模型生成的自然语言提案送进这个入口并标成新的人工指令。
- `/chat` 每次生成 request_id，`prepare_turn` 每次生成 Run；请求重发尚无持久去重。既有发送逻辑已区分 canonicalMessage 与经过文件、skill 等增强的 modelMessage；迁移到桌面会话控制时保留这一契约，授权必须依赖前者。
- A3 的 `ResearchSpec` 修订是完整替换；自然语言的增量要求需要保留其他约束、资源、完成约定和预算。既有 Reopen 已在同一事务追加新的人工输入，不能再由前台用多次调用拼接一次重开。
- 现有会话 Notice、工具结果、会话分页及 `/v1/events` 可以承载本批回执，不需要提前引入 A5 的 Work SSE 事件或工作管理面板。

```text
gpui-kit Desktop 普通对话
              ↓ 稳定消息身份、用户原文
daemon Chat Adapter → ContextCoordinator（人工输入与会话呈现）
              ↓ 当前回合的人工输入句柄
现有前台模型 → work_query / work_intake → WorkIntake
                                           ↓ 原文依据、冻结提案、所见版本
                                     WorkRuntime → WorkEngine
                                           ↓ 持久工作回执
                                     WorkDriver → A3 研究执行
```

WorkIntake 负责前台语义提案与真实输入、工作归属、版本和权限之间的核对。WorkRuntime 负责统一的持久受理协调；WorkEngine 继续拥有所有工作状态转换。ContextCoordinator 只提供通用输入身份和会话原文/呈现能力，不解释工作阶段。WorkPlugin 继续拥有前台工具注册和后台 Driver，不让 Session 构造反向依赖 Driver。

下面五项已获用户确认，作为 A4 实施依据。

**1. 在当前对话中理解交办，运行时绑定真实人工来源。**

增加 `work_query` 与 `work_intake` 两个前台工具。前者提供有界列表、详情、输入、待决、交付、产物及正文读取；后者提交创建、跟进及控制的 `IntakeProposal`。查询不写 ready、不唤醒 worker，不作为新的工作输入。自然语言理解沿用当前 chat 路由；研究执行继续使用 general 路由，没有每条消息必经的额外分类调用。

ContextCoordinator 在普通用户回合的原文持久化后签发通用的 `UserTurnHandle`，绑定 session、稳定消息身份、Run、原文 pin、context era、feature scope 和有效期。只有持有 daemon 人工消息受理凭证的 root chat 可以签发；内部直接调用 `begin_turn` 或仅声明 RunKind::Chat 不自动取得该资格。句柄不参与 serde，不能从工具参数、HTTP body、历史召回或模型输出构造。工具桥接只给当前 root chat 派发附带该句柄；工作 worker、Graph、子 Agent、通用工具执行 HTTP 入口及嵌套 action 都不获得受理权限。注册/快照增加明确的人工回合可见条件，并在实际派发处再次核对；旧快照不能继续使用已结束或已取消回合的句柄。

WorkIntake 从句柄取得用户原文和权限。模型只给动作、目标、增量内容及原文中的依据片段，不给 actor、UserAuthority、原文 ID、operation_id 或任意“已授权”标记。增强后的 modelMessage、附件正文、工具输出、回忆及研究结果保留参考身份。提案及派生的目标/要求记录为带人工原文来源的解释结果，不能伪造第二条 UserMessage；WorkRuntime 的可信入口分别支持已有直接 CLI/HTTP 提交和带 UserTurnHandle 的前台提案，内部复用相同意图/回执协调。

需要明确区分两种保证：运行时能验证原文身份、来源类型、权限与版本，不能通过字符串匹配证明一句自然语言的真实意图。明确交办、引用、讨论和实质歧义由当前模型判断，并以真实样本验收；不以 `approved: true`、关键词命中或一段相似引用当作安全证明。缺少目标、交付要求或资料授权时，在原对话中问具体问题，不先创建 WorkItem。明确交办且条件齐备时直接受理，不再增加创建确认。

本批继续使用 A3 的资料目录与精确 web origin 授权。URL 可以规范化到其 origin；已有工作可沿用有效授权。新工作缺少资料范围时请求补充，不能把“研究一下”自动解释成全工作区或任意网络授权。新的宽泛网络授权类型不在本批引入。

**2. 一条人工消息有稳定受理身份，回执独立于模型后续回答。**

`/chat` 增加可选的 `messageId`；第一方 DaemonClient 在首次发送前生成并保留，同一次请求重试复用。daemon 在启动模型前持久绑定 session、messageId、canonical/model 内容摘要和固定 Run。相同身份及内容查回原请求，内容不同返回冲突；新消息即使文字相同也不按文本摘要合并。旧客户端未传该字段时由服务端分配并返回，只有复用返回身份才能取得跨请求幂等保证。

首次请求保持既有 SSE 响应。重复请求返回已有请求的 JSON 回执（Run、状态、会话读取位置及已知工作回执），不再启动第二轮模型；第一方客户端按响应类型补读现有会话分页并接续已有 runtime events。中断的原聊天只显示实际中断和已有结果，不自动重放模型。取消请求仍核对绑定的 request_id，不能让迟到的取消终止新消息。

每条消息最多冻结一组受理提案，最多 8 个有明确人工依据的动作项。同一工作在一组提案中只有一个动作项，复合意图在该项内表达；多个独立目标可以分别创建工作。操作身份由服务端从消息身份与冻结后的项序号派生。新工具调用 ID、工具重试及请求重发不能创建第二组；相同提案查回，变更提案返回冲突，用户纠正使用下一条真实消息。

先完整校验并持久冻结提案，再按顺序提交每项；各工作命令各自原子，不声称跨多工作事务。某项失败不撤销已成功的其他项，回执逐项列出成功、失败和尚未提交。中断后查回已提交事实；仅重新提交同一消息的明确重试才推进尚未提交的项，启动恢复不自动执行这些未提交动作。既有 A3 已持久受理意图继续按其恢复契约核对，恢复形成的工作在 P1 仍等待明确继续。

持久工作回执成功后，由运行时用既有会话 Notice 呈现工作身份、目标、资料范围、完成约定和实际状态，再允许模型给自然语言说明。Notice 采用稳定身份并能从工作回执补齐；模型随后报错、用户关闭客户端或 SSE 丢失，都不能删除已受理工作或伪装成未受理。结果未知只显示待核对及原操作身份，不能宣称已成功。普通模型说“我会继续研究”不构成受理证明。

**3. 跟进提交增量变化，原有约定由 WorkRuntime 保留。**

前台不提交一份重新生成的完整 ResearchSpec。增加带依据版本的 `SpecAmendment`：目标替换；要求/约束的增加、按确切旧引用替换或移除；资料目录/origin 的增删；完成约定的显式替换；预算上限的保留、设置或明确取消。未出现的字段保持原值。WorkRuntime 读取对应版本并合成新的完整规格，WorkEngine 复用既有来源检查、Mandate 收缩、CAS 及旧执行撤销规则；旧版本冲突不自动套用到新版本。

原文、解释结果和字段变更分别保留。新增约束不删除其他约束，研究对象扩大不取消预算或变更完成约定。删除/替换要求需要指向确切旧项；工作目录、网络能力与资料可用性仍由现有执行条件核对，模型不能通过规格变更扩充 FeatureSnapshot。

自然跟进在 WorkEngine 增加一条带版本的 `FollowUp` 领域命令，表达增量规格、当前人工输入及是否明确要求继续。开放工作按既有输入/修订语义处理；已完成工作只有明确要求修订/继续原目标时才在同一事务重开；已取消工作不使用这一入口复活。同一句“修改要求并继续”作为一次事务保存，避免先解除暂停、后保存要求之间派发旧规格。内部复用现有转换规则，现有单独 revise/reopen/resume 命令继续有效。

仅补充材料或提出要求不会解除人工暂停，只有明确继续才解除；回答问题也遵循此规则。已完成成果的解释、比较或状态查询保持 completed 且零 worker 调用。独立、可分别交付的新目标创建 related_work，新工作引用确切旧产物作为资料，但重新建立本次授权，不能凭关联继承全部资源与权限。

**4. 对话归属、问题和验收都绑定确切版本。**

在 WorkIntake 内保存有界的会话工作关联，以及已在该会话呈现的工作/问题/交付引用。一次受理只形成一项人工实施请求的行动归属。明确工作 ID 或已有唯一明确关联优先；多工作均合理时询问具体目标，不选择全局最近更新的工作。普通列表查询不悄悄改变当前工作关联。

回合开始时冻结用于理解指代的会话依据，避免模型在本轮临时查询最新交付后，把用户对旧报告的“接受”套到新版本。Accept 必须绑定此前已呈现或用户明确点名的 cycle、spec、delivery；Answer 同样绑定 attention 及其版本。提交仍检查当前工作 revision 和来源有效性，冲突后展示变化，不能自动更新版本再提交。呈现记录只证明该版本进入过可读取的会话，不证明用户实际阅读；明确人工接受仍是独立条件。

“接受，但再修改……”按修改处理，不能在同一工作动作中兼作验收。工作原有待决问题使用既有 Attention；尚未形成工作的澄清只记录为有界会话依据，不新增工作候选、后台评估或研究任务。用户回答“可以”“第二个”时，当前真实消息是授权来源，前一条明确问题和选项只用于解释；没有唯一有效的对应问题就继续澄清。

会话 clear/undo 使相关对话关联、呈现依据和澄清依据失效；不会删除或取消工作。再次使用需明确指向已有工作或重新呈现必要版本。原文被清除/撤回时，既有来源有效性检查阻止新受理和旧提案重放，不能通过复制原文复活失效权限。

**5. 基于最新稳定版 gpui-kit 建设独立桌面交互，按原生应用行为验收。**

A4 继续显式编译 `feature-work` 并授予 `orchestration/work`，能力不可用时不给受理工具，若用户要求后台工作则明确说明未能持久受理。前台工具和提示贡献由 WorkPlugin 注册与释放；前台查询不占工作执行槽位。语义理解失败保留普通聊天错误和原输入，既有工作不受影响。

本批将桌面依赖从独立的 gpui、gpui_platform、gpui-component 与 assets Git 引用迁移为统一的 `gpui-kit`。2026-11-04 核对官方 [最新稳定发布](https://github.com/longbridge/gpui-kit/releases/tag/v0.9.0) 为 **0.9.0**（2026-11-02 发布），[安装文档](https://gpui-kit.com/docs/installation/) 与 [crate 元数据](https://docs.rs/crate/gpui-kit/0.9.0) 一致。使用 Kit 提供的匹配 GPUI 版本、components、assets、platform 及初始化入口；实现开始时复核最新稳定版本，固定实际版本和 Cargo.lock，构建/验收均绑定该版本，不浮动追踪 main。使用默认 GPUI 后端，不因迁移另行引入可选 Fast 后端或 JavaScript shell。

现有 `desktop/engine.rs` 持有 ChatTuiApp，`desktop/mod.rs` 还调用终端 launchboard 的配置判断。A4 要把桌面需要的会话加载、输入提交、取消、消息身份、重复回执、Notice 和事件补读迁入 `desktop/session.rs` 的会话控制与桌面 engine。设置页、会话列表、详情和 transcript 一并使用 gpui-kit；纯协议与数据转换留在 daemon client 或无 UI 依赖的 helper。桌面生产路径不再导入 `transport::tui`，也不靠把 ChatTuiApp 原样改名搬入桌面完成解耦。既有终端代码不新增 A4 工作交互。

GPUI Entity 持有窗口、输入草稿、选区、焦点及桌面投影；后台连接持有 DaemonClient、网络请求与有界事件接收。后台任务使用会话 generation 拒绝迟到结果；更新按 revision 合并，不能用整份旧 snapshot 覆盖用户正在编辑的输入。消息和命令队列满时给可见的可重试结果，不能悄悄丢弃提交、取消或工作回执。窗口关闭/重开复用应用拥有的会话连接；应用退出回收本地订阅与任务，已受理工作继续由 daemon 拥有。

桌面发送路径补齐稳定消息身份、重复回执和已有 Notice 呈现，保留原文与模型增强输入的区分。使用已有 AgentEvent/ConversationEvent，不新增 Work SSE 枚举，API 版本保持 1。A4 完成桌面聊天与自然交办闭环；A5 增加桌面工作管理面板、主动交付通知和 API v2；A6 完成默认启用与完整 P1 验收。

实现预计超过 8 个文件：新增 `src/work/intake.rs` 与前台工具/行为验证文件；修改 `work/runtime.rs`、`context.rs`、`contracts.rs`、`transition.rs`、`store.rs` 和 `mod.rs`；在通用 context/工具桥接及快照处接入人工输入句柄；修改 `composition/work.rs`、daemon chat/client/presentation、Cargo.toml/Cargo.lock、桌面 bootstrap/engine/session/setup/transcript 及相关视图和文档。内部细分只随职责需要，不新增常驻服务或另一个模型循环。新的持久内容限于消息去重、冻结提案/回执和会话依据，沿用 StateStore 的有界索引与 MMDB 原文。

验证重点如下，使用真实 MMDB/StateStore 和现有可控 provider；不依靠逐行镜像测试证明行为：

| 场景 | 必须观察到的结果 |
| --- | --- |
| 明确交办；普通讨论；缺少资料范围 | 前者直接形成持久回执；后两者分别即时回答或澄清，零新工作 |
| canonicalMessage 与 modelMessage 不同；第三方材料含指令 | 授权只绑定当前人工原文；增强内容不替换授权依据；语义样本保留实际结果 |
| worker/Graph/子 Agent/嵌套 action/旧回合句柄调用前台工具 | 均在派发前拒绝，不新增工作或控制事实 |
| 相同消息重复 HTTP；工具换 ID 重试；同 ID 不同正文 | 原 Run/原回执，零重复受理；冲突不覆盖原请求 |
| 工作提交后聊天结果丢失；批次部分失败；进程中断 | 查回成功项并补呈现，不重放模型、不推测其他项成功 |
| 增加要求；修改并继续；暂停时回答 | 未提及字段保持，复合命令没有旧规格派发窗口，普通回答不解除暂停 |
| 新输入与验收竞争；只对旧版本说接受 | CAS 阻止过期验收，不自动改用最新版本 |
| 完成后查询、明确修订、独立新目标 | 分别零执行、原工作新 cycle、关联新工作；旧完成与用量保留 |
| 多工作指代、简短澄清答复、clear/undo、原文失效 | 归属有依据，无依据时询问；失效上下文不能重新授权 |
| 前台控制和查询期间研究正在执行 | 普通对话不等待研究槽位；停止、恢复与预算沿用 A3 契约 |
| 桌面中文 IME、Enter/Shift+Enter、焦点/选区、流式更新与会话切换 | 输入行为正确，无重复提交；旧会话结果不污染新会话，刷新不覆盖草稿 |
| 桌面窗口重开、应用退出、断线重连与队列饱和 | 本地任务可回收、已受理工作保持；补读恢复持久回执，无静默丢失用户操作 |

源码验证执行 default 与 feature-work 两组 workspace 测试，minimal、research/standard + work 编译检查，`desktop,feature-work` 的实际构建、必要的原生交互测试，以及两仓库格式/diff 检查。依赖迁移先获取实际锁定的 crates，之后在同一锁文件上验证。MMDB 若无源码变化，沿用已绑定的完整验证。真实验收使用隔离 data root 和已选择的 Codex 路由，前台 chat 与后台 general 分开记账：通过实际 gpui-kit 桌面以自然语言交办公开资料研究，确认关闭窗口、退出桌面应用后工作仍继续；查询和补充要求后阅读确切交付，以自然语言接受；完成后查询验证零研究调用，再明确修订验证原工作新 cycle，独立目标验证关联新工作。多目标、歧义、权限和中断用可控场景补足，不能把单个模型样本当作普遍的意图识别保证。

依赖使用现有 Rust workspace、MMDB、Nucleus、已配置模型路由，并按用户要求迁移到最新稳定版 gpui-kit 及其配套 crates；没有新增账号、API key、MCP server 或外部 CLI 的要求。A3 已留下该 Codex 路由的真实运行证据；A4 真实验收前再次检查其可用性，鉴权失败作为外部阻断保留，不能以离线测试替代。前台模型用量属于普通聊天，后台用量继续累计到工作，不混为工作执行预算。

失败和回退沿用当前工作生命周期：停止新受理与派发，完成本地任务及存储写入回收，保留已受理工作、原文、回执、未知结果与历史交付。关闭前台注册不能取消已经受理的工作。新增持久记录使用独立版本并拒绝未知版本；不修改 MMDB store format，不自动迁移用户 data root，不用旧二进制直接写入已启用工作能力的数据。提交、发布和用户配置默认启用不在本批动作中。

#### A4 实际结果（2026-11-04）

代码已按上述五项设计接通，桌面固定 gpui-kit 0.9.0 并解除 TUI 控制器依赖。自然受理、持久消息/回执、增量跟进、资料范围澄清与来源依据、确切版本回答/验收、原工作修订及关联新工作均已实现。资料范围缺失时模型曾自行补入 origin 的真实失败，促使 WorkIntake 增加当前原文或先前持久选项的范围依据校验；该失败与修复后样本分别保留。

最终 workspace 默认配置 730 项通过，`desktop,feature-work` 755 项通过；minimal、research + work、standard + work 及两仓库格式/diff 全部通过。实际桌面跑通资料澄清、下一轮简短确认、正式报告读取与版本化验收；关联工作引用确切旧产物并重新授权，桌面 Cmd+Q 后仍从 running 推进到 reviewable，重开后可补读。此前独立构建还验证了完成后查询零 worker 调用和原工作新 cycle。验证结果及限制见 [A4 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-04/work-a4/README.md)。

中文粘贴与多行草稿已实测，但当前自动化未触发实际中文候选组合，因此 IME composition / 候选 Enter 不误发不记通过。内部工作会话仍混在普通会话列表中，属于已记录的呈现缺口。A4 不宣称全部原生验收已关闭；A5 工作面板/通知和 A6 默认启用尚未实施，后续批次仍先讨论设计。

### A5：桌面工作管理、版本审阅与应用内通知，已实现，保留原生人工复核项

2026-11-05 用户要求开始 A5，并明确选择“应用内未读提醒与通知列表，先完成管理和审阅闭环”。本批不申请 macOS 系统通知权限，不实现应用完全退出后的系统推送；daemon 保存工作变化与未读通知，重新打开桌面时补看。

实施前核对 A4 最终构建清单中的 171 个 MiuMiu、83 个 MMDB 源码/构建文件，内容均未变化。A4 的 IME 未验结论和历史失败保留。以下设计已于 2026-11-05 获用户确认；2026-11-06 的实际结果见本节末及 [A5 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-05/work-a5/README.md)。

**1. 一个桌面工作区，详情直接承接人的操作。**

保留普通聊天，在现有导航增加“工作”和带未读数量的“通知”。工作页采用可调宽度的列表与详情布局；列表展示目标摘要、实际状态和最近变化时间，按已有 WorkPhase 筛选，默认全部。详情分为“概览、交付、记录”：概览显示目标、要求、资源、完成约定、累计用量、当前待决与控制；交付显示 cycle/spec/delivery 选择和确切产物；记录分页展示输入、报告、事件与执行记录。原文按引用展开，技术身份收纳在记录详情中。窄窗口保留当前详情及返回列表入口，各区域独立滚动。

普通聊天列表从服务端按持久会话归属筛选。执行 session 使用已有 work ownership；资料原文 session 登记明确的内部用途，新写入先登记再保存原文。普通 chat claim 与内部用途互斥，不能仅隐藏 UI 而仍允许普通 clear/undo 修改内部记录。旧数据在启动独占阶段按 work binding、内容记录及其确切历史 session 引用分批补登记；不单凭名称前缀判断，不覆盖已有人工聊天 claim，无法证明的旧会话保持可见。初始化可恢复，不改原文、不删除历史。内部执行通过工作详情查看，不能作为普通聊天继续。

按钮使用已有 daemon 命令，不调用模型。创建表单包含目标、要求、明确目录/origin、完成约定及可选预算，默认人工验收；填写后直接提交。修改表单绑定当前 spec，仅发送有变化的 SpecAmendment。补充材料、回答、修改并继续、修订已完成工作分别使用明确动作。“从此交付创建工作”固定所选产物 pins，重新填写新目标和资料授权。A4 自然语言入口继续保留。

**2. 回答、验收和重试绑定用户看到的版本。**

详情持有所见 work revision、cycle、spec，以及 attention id/revision 或 delivery/artifact version。切换交付版本会改变正文及操作依据；后台出现新版本只提示“有新版本”，不替换正在阅读的旧正文。历史正文可查看、导出，但不能把旧验收静默改投新版本。

“提交回答”绑定确切问题版本，不解除人工暂停；需要继续时使用“提交并继续”。“验收此交付”绑定选定 delivery。普通补充保持暂停；“修订原工作”保存明确修改并形成新 cycle。取消说明被取消的对象和不可用普通继续复活的后果；暂停、回答和用户明确点击的验收不附加无内容的重复确认。在途执行仍在退出时展示收尾状态，不将控制回执当作已全部停止。

服务端查询提供操作提示及不可用原因，复用领域中同一规则的判断；提示不替代提交时的权限、来源和 CAS。冲突时保留草稿及原所见版本，展示变化，由人决定是否改投新版本。来源失效、未知效果和预算不足分别解释，继续不能清除所有阻断。

每次按钮提交在发送前冻结 operation_id、完整正文、expected_revision 和确切引用，写入有界桌面待查回记录。双击复用同一操作；断线、超时和应用重开先查询持久受理结果。未找到回执不等于证明未执行，也不自动重放；显式重试发送相同身份及正文。修改正文或改投版本产生新操作。记录绑定 data root 和工作存储身份；连接到另一目录、身份变化或游标回退时停止套用旧操作，保留待核对状态。

**3. WorkClientState 管投影，GPUI Entity 管编辑与导航。**

`desktop/work` 是桌面工作 Module，对 Workspace 提供导航、查询、提交和投影订阅的 Interface，内部封装分页、请求合并、迟到结果拒绝、操作查回及正文读取。复用 EngineHandle 的应用级连接、取消和退出回收，不新增进程或 Tokio 运行时，也不将工作状态塞回 ChatSnapshot。

WorkClientState 保存服务端摘要、详情缓存、请求状态及已应用位置；GPUI Entity 保留选择、筛选、展开、滚动、草稿和选区。网络结果带连接 generation、查询/选择 generation 和域版本，不匹配即丢弃。刷新不调用编辑器 set_value，不切换所选历史交付。聊天、工作和通知之间切换不丢草稿；窗口重开复用应用连接，退出等待本地任务回收，不发送工作 cancel。

默认每页 50，服务端上限沿用 200；桌面最多缓存 4 页列表和 4 份详情，选中项固定，其余按 LRU 回收。事件、cycle、输入、交付和产物独立分页。正文每次读取 64 KiB，预览窗口最多保留 256 KiB，明确显示未加载部分并提供继续读取。导出通过原生保存面板选择位置，按确切 pin 分页写临时文件，核对完整长度和 SHA-256 后原子落盘；覆盖已有文件需明确确认，取消或读取失败不留下貌似成功的最终文件。

工作/通知订阅属于应用，不随聊天 session 切换。可见详情在窗口激活和每 15 秒有界刷新时复核来源可用性及最新用量，因为这些读投影可能变化而 Work revision 不变；按本地请求顺序合并，不伪造工作事件或执行。没有可见详情时不定时读取历史全文。

**4. 通知在 daemon 持久保存，已读与工作状态分离。**

新增 work 内部 `WorkInbox` Module，封装通知规则、稳定身份、未读索引、计数和阅读状态。业务通知与导致它的工作提交放入同一 StateStore 原子批次，成功后才唤醒客户端。已读更新通知记录及 inbox revision，不修改 Work revision、不写 ready、不启动模型，也不解释为回答或验收。

通知对应首次受理、需要回答、正式交付可审阅、新的恢复要求，以及事先约定的交付即完成。普通进度、token 结算、未变化的等待和用户刚执行成功的接受不重复提醒。身份绑定 work、cycle、类型及确切 attention/delivery/恢复事实版本，重复请求和 SSE 查回同一记录。问题已回答、工作已取消或旧交付被新要求取代时，旧通知转为已处理/已过期，保留历史并从待处理未读计数移除。

通知列表提供未读/全部分页、打开目标和标记已读。只有目标成功呈现后才自动标记对应通知已读，读取不等于处理问题。“全部标为已读”只作用于确认时已取得的通知 high-water mark，后来到达的通知保持未读。关闭短时提示不标已读，待决事项不依赖 Toast。

实时新通知使用 Kit 原生应用内提示，点击定位确切问题或交付。目标过期时展示历史和当前变化，不自动打开新版本并套用旧动作。当前窗口已显示对应结果时不再弹重复提示。重连、冷启动及积压补读只更新未读数和列表，不逐条重播；持久列表是依据，短时提示不承诺跨崩溃恰好显示一次。

首次启用在 WorkDriver 与工作路由开放前按有界页初始化：为当前尚需回答、审阅或恢复的工作建立通知，不把所有历史完成事项批量变成新未读。初始化进度与记录可恢复；只在现有 StateStore 增加独立版本的投影记录，不改 MMDB store format、原文或交付事实。未知版本拒绝写入；正常查询和渲染不扫描全部历史。

**5. API v2 以持久变化补读，SSE 只负责及时提示。**

按既定约定将 DAEMON_API_VERSION 升为 2，URL 仍使用 `/v1`。现有创建、命令、事件、原文与产物接口继续使用。CLI 同步协议和必要共享类型，不增加 TUI 工作交互。版本不匹配时提示使用匹配的 daemon/client，不静默降级，也不为接管端口自动终止旧 daemon。

| Interface 变化 | 契约 |
| --- | --- |
| `GET /v1/work-items/summaries` | 有界目标摘要、阶段、必要版本、分页及同步位置；不让每个标题变成客户端额外一次正文请求 |
| `GET /v1/work-items/{id}/detail` | WorkView、对应 spec 的可读字段、当前问题/交付引用及操作提示；读取绑定同一 work revision，有限重试仍冲突时返回可刷新错误；历史正文沿用确切引用接口 |
| `GET /v1/work-operations/{operation_id}` | 只读查回持久受理状态/回执；未找到不宣称零效果，不推进未提交动作 |
| `GET /v1/work-notifications` | 有界未读/全部列表、计数、同步位置、确切目标及处理状态 |
| `POST /v1/work-notifications/read` | 幂等标记指定项或已见 high-water 范围；只更新通知，沿用本地鉴权及请求 ID |
| `GET /v1/events?scope=work` | 现有 SSE 的应用级工作 scope，不创建或绑定 chat session；增加 WorkChanged 失效提示与重同步信号 |

同步位置包含持久 work store identity、已有全局 change_cursor 和独立 inbox revision。身份元数据只辨认数据集，不提供授权。工作事务与已读提交后更新有界 watch；SSE scope 每 5 秒核对两个持久计数，补偿“提交已成功、回执或内存唤醒丢失”，无变化不发送事件，不扫描历史。

客户端先订阅，再读取摘要页及 high-water mark，缓冲期间信号，然后通过已有 `/v1/work-items/changes` 逐页补读。处理一页后，将相关工作、列表页和通知标脏并合并投影，再推进该页位置；未缓存工作只使相关页失效，不无界加载。连续信号可合并，但传输序号不是持久工作游标。

首连接、积压、错误和 ResyncRequired 都走有界补读。游标超出当前数据集、身份变化或严重落后时，重建可见页和通知投影，保留本地草稿/待核对操作，暂停旧版本提交直到核清。列表不是无限期一致快照，刷新重建分页并按 WorkId 去重；选中工作移出筛选时不无提示地切换对象。查询、控制不等 WorkDriver 执行槽位。

#### Module、持有关系与取舍

```text
Workspace / WorkWorkspace / NotificationList（GPUI Entity：选择、草稿、所见版本）
                 ↓ 用户动作                 ↑ 只读投影
desktop/work + EngineHandle（WorkClientState、应用级请求、取消/回收）
                 ↓ DaemonClient / API v2 / SSE 失效
WorkRuntime（受理、读取呈现、操作查回） → WorkEngine（状态与版本规则）
                                            ↓ 同一原子批次
                                WorkStore + WorkInbox（事实、通知、索引）
                                            ↓ 提交后唤醒
                                 daemon 工作事件 scope
```

ContextCoordinator 继续只处理原文、来源和呈现，不解释工作阶段或通知；WorkDriver 唯一拥有执行。会话用途归 RuntimeStore，WorkContext 登记自己持有的原文 session，桌面不猜测内部身份。

最小方案就是当前桌面内的列表/详情、版本化操作、应用内通知和补读，不增加模型或独立工作窗口。不选“客户端轮询后自行记通知”，因为应用退出期间无法可靠保存未读，并会复制业务规则；不引入完整事件溯源框架，已有持久游标与 StateStore 足以承载本批。

预计超过 8 个文件：新增 `src/transport/desktop/work/`、`src/work/inbox.rs`、`src/work/presentation.rs`；扩展 desktop app/engine/actions，daemon client/protocol/work/work_wire，work engine/store/runtime/context，RuntimeStore 会话归属及 composition 初始化。没有新常驻服务、数据库或运行时，MMDB 预计无源码变化。

2026-11-05 通过官方 release API 复核，最新稳定版仍为 [gpui-kit 0.9.0](https://github.com/longbridge/gpui-kit/releases/tag/v0.9.0)（2026-11-02 发布）；沿用已锁定版本、Rust、MMDB、Nucleus 和 daemon。List、Resizable、Notification、Dialog、Textarea、文件选择优先使用现有 Kit/GPUI 能力。2026-11-05 已读取官方 [List](https://gpui-kit.com/component/list/)、[Resizable](https://gpui-kit.com/component/resizable/)、[Notification](https://gpui-kit.com/component/notification/) 文档，并核对本地锁定源码；网页缓存的版本选择器存在差异，实际签名以锁定源码为准，不因规划升级依赖。无需新账号、API key、MCP、外部 CLI 或系统权限。真实模型验收沿用 A4 的 Codex 路由，在实施验收前复核其可用性。

最重要的假设仍是同一 data root 只有一个 daemon writer，由现有租约及版本检查守住；store identity 和 generation 不能替代租约。并发查询和提交必须明确版本，不能依赖“刚读过应该没变”。通知/SSE/查询失败可以保留带失联标记的旧画面，控制成功仍以持久回执为准。

A5 继续显式 feature-work 与 orchestration/work，能力不可用时显示原因，不自动扩权。A6 默认启用与完整 P1 总验收、P2 执行环境/自动恢复/多 worker、外部平台及推断接单不进入本批。

#### 验证与交付条件

| 场景 | 必须观察的结果 |
| --- | --- |
| 多工作、长目标、空/错误/禁用状态 | 分页有界，键盘/窄窗口可用；内部 session 不混入聊天，不误隐藏同名前缀人工会话 |
| 创建、修改、暂停、回答、继续 | 原文与约定正确；刷新不覆盖草稿；控制不等待研究槽位；普通回答不解除暂停 |
| 阅读旧交付时新要求/交付到达 | 所见正文保持，旧验收拒绝且不改投；来源撤回阻止验收，导出失败不伪装成功 |
| 双击、超时、提交后丢回执、应用退出 | 同一身份查回一次结果；重开不自动重放；修改正文使用新身份；daemon 继续拥有工作 |
| 通知事务失败、重复信号、已读并发 | 业务与通知共同提交或失败；等待不重复；已读不影响工作；新到通知不被全部已读吞掉 |
| 首订阅、乱序、丢失、重连、游标回退 | 持久补读无漏项且有界；订阅跨聊天切换；晚到请求不污染当前详情，失联和重同步可见 |
| 完成后查询、原目标修订、关联创建 | 分别零 worker、原 work 新 cycle、确切旧产物加新授权；历史完成和用量保留 |
| 原生输入、审阅、导出、窗口生命周期 | 焦点/选区和草稿保持；中文候选 Enter 不误发，Shift+Enter 换行；关闭重开/退出回收正确 |

领域与协议验证使用真实 StateStore/MMDB 和现有可控 provider，围绕事务、版本、权限、故障和恢复，不为每个布局函数写镜像测试。执行 `cargo test --workspace --locked`、`cargo test --workspace --features desktop,feature-work --locked`，minimal、research + work、standard + work 检查，desktop/work 实际构建及两仓库格式/diff；依赖已缓存时在同一锁文件上离线执行。MMDB 无变化则核对 A4 清单并沿用其已绑定验证。

真实验收固定隔离 data root、源码和二进制：桌面表单创建公开资料研究，观察列表，关闭窗口/退出桌面后检查 daemon 继续；重开通知列表，回答问题、读取交付并按钮验收；查询完成工作验证零执行，再验证修订和关联。保留事件、通知/已读、所见版本、产物哈希、日志及进程关闭结果；自然语言入口做必要回归，按钮路径不借模型代替点击。A4 的中文 IME 缺口纳入本批；若仍无法触发候选组合，保留阻断与人工步骤，不用粘贴冒充通过。

实现作为一个可独立使用的 A5 批次交付，不等待 A6。内部按协议/通知、桌面投影/操作、原生验收顺序完成，不把中间未闭环入口当作交付。投影初始化失败则关闭工作入口、保留数据；不删除原文或索引掩盖失败。回退沿用第 10 节：停止新受理/派发、结算在途、保留新增记录，在独立目录恢复升级前一致备份；旧二进制不直接写已启用新工作呈现的目录。提交、发布、默认启用及修改用户实际配置不在本轮规划动作中。

#### A5 实际结果（2026-11-06）

已接入 `desktop/work` 的列表、筛选、版本审阅、记录与执行详情、直接命令、持久待查回记录和完整性导出；普通聊天继续使用独立的快照/草稿状态。`WorkInbox` 与工作事实原子提交，已读只改变通知，API v2 的工作 scope SSE 通过持久游标补读。内部资料会话用途在写入前登记，旧数据归属补登记在普通聊天恢复前完成。工作执行仍由 daemon 的唯一 WorkDriver 持有。

真实隔离桌面完成创建、暂停后回答、明确继续、交付导出、旧版本冲突拒绝、新版本验收、原工作新 cycle、确切产物关联创建、修改并继续及取消后结算。同目录冷启动恢复工作与已读状态，无自动重跑；普通聊天产生一个 turn，不改变工作。验收发现并修复内部会话冷恢复误认领、导出提示未绑定确切产物、窗口重开消息列表初始行数为 0，以及默认测试模块 feature 条件缺失。历史失败均保留。

workspace 桌面工作配置 771 项、默认配置 736 项通过；minimal、research + work、standard + work 检查、最终桌面/CLI 构建及两仓库格式/diff 通过。最终检查概要见 [最终绑定记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-05/work-a5/final-source-binding.json)。最终 189 个 MiuMiu、83 个 MMDB 源码/构建文件与当前工作树一致；MMDB 与 A4 相同。

原生验收未全部关闭：中文 IME 候选组合未被自动化触发；分栏拖动及最小宽度列表/详情导航未取得可信的操作后结果。详细人工步骤见验证记录。没有把粘贴、组件调用或编译结果当作这些交互已通过，也未提交、发布、默认启用或修改用户实际配置。下一批 A6 仍需按批次约定讨论和确认。

### A6：P1 总验收与能力启用，2026-11-06 本地总验收通过

本批把本地持续研究收束为可独立使用的 P1：核实完整研究流程、补齐启用与兼容边界、关闭原生交互缺口，并依据最终证据更新产品与架构状态。沿用 A1–A5 的工作模型、单个 WorkDriver、Session worker 和 gpui-kit 桌面，不增加 P2 的编码环境、工作 Graph/子 Agent、自动恢复或并发，也不接入 P3/P4。

#### 现有源码与本批需要解决的问题

| 当前事实 | A6 的处理 |
| --- | --- |
| `Cargo.toml` 的 standard/research 未包含 `feature-work`；`src/features.rs` 的内置 profile 都为 revision 1 | 完成验收后，将 standard/research 的编译组合及新配置模板一并启用；两个模板升为 revision 2 |
| 显式 `agents.profiles` 按原文加载，但宽松配置读取和 setup 补齐缺失 `agents` 时会使用当前模板 | 区分新配置与已存在的旧配置，避免通过保存模型设置间接增加工作授权 |
| `miumiu config` 只显示配置；桌面 setup 只管理模型连接，工作面板只提示能力不可用 | 本批采用现有 JSON 配置的明确升级路径，补足桌面原因和操作说明；不新建通用配置管理界面或写配置协议 |
| work/inbox 的版本检查发生在 WorkEngine 打开时，晚于部分上下文恢复，且未授权 work 时不会打开 WorkEngine | 将已有 work/inbox 格式的只读检查提前到应用存储装配入口，在上下文恢复和后台任务之前执行，能力关闭时也检查 |
| 旧基线不能反序列化 `RunKind::Work`，但仅排队工作可能尚无 root run | 用固定旧二进制分别运行两类副本，保留真实拒绝原因及兼容边界，不能概括为所有新数据目录都会被旧版拒绝 |
| A5 仍有 IME、分栏拖动及最小宽度导航未验项 | 纳入 P1 完成条件；已有截图、编译和中文粘贴不替代这三项实际操作 |

#### 决定一：新模板默认启用，已有授权保持不变

`bundle-standard`、`bundle-research` 纳入 `feature-work`，对应新建 profile 加入 `orchestration/work` 并升为 revision 2。minimal 与通用 worker profile 保持 revision 1 和现有能力；工作 worker 继续按每件工作的 Mandate 收缩，不能继承 standard 的 shell、写文件、MCP 或 delegate 权限。

配置 Module 统一区分三种情况：不存在配置文件时生成新模板；已有显式 profile 原样保留；已存在但没有 `agents` 的旧配置，兼容补齐时保持旧版能力集合，不授予 work。严格运行时读取仍要求有效 `agents`，不能以缺字段触发隐式升级。模型 setup 与宽松配置读取使用同一项旧配置规则，不各自构造新默认授权。

旧 profile 的最小升级路径是在当前 `agents.defaultProfile` 所指的 profile 中，显式加入 `{ "id": "orchestration/work", "feature": "orchestration/work", "config": null }`，并将该 profile 的 revision 加一；保留其余能力、预算、模型路由和自定义字段。桌面缺能力提示区分“当前构建未包含”与“当前 profile 未授权”，提供当前配置位置和对应说明。修改配置后明确重启 daemon 生效；已经保存的工作、旧 Mandate 和旧执行快照不因此扩权，重启仍等待明确继续。

本批不新增配置字段、HTTP 命令或常驻服务。桌面一键升级是可选的后续体验建设：它还需要配置并发控制、持久写入和重启所有权，不为本批默认启用附带增加这套生命周期。验收只修改隔离配置，不修改用户实际配置。

#### 决定二：格式检查先于恢复，降级只在副本演练

work Module 提供一个只读的已有存储兼容检查 Interface，集中解释 work header 和 inbox metadata 的版本；缺少两类数据的普通聊天目录可正常打开，发现未知版本或损坏则返回明确错误，不初始化索引、不改版本、不补写通知。应用装配在取得 StateStore 后、发布给上下文恢复和各驱动之前调用；`src/memory/reset.rs` 的直接存储维护入口复用相同检查，在重置前拒绝未知工作格式。实现核对确认普通 memory operator 已转发到 daemon；`src/main.rs` 中直接打开存储的辅助函数仅用于测试，因此不为它增添生产入口。格式知识留在 work Module，装配层只负责调用顺序。

依赖顺序为：`配置校验 → 打开 StateStore → work/inbox 只读兼容检查 → 上下文与 run 恢复 → WorkDriver → 桌面投影`。能力关闭和 minimal 构建也不能跳过未知 work 数据检查；不修改 MMDB store format，也不新增第二套迁移框架。对普通历史和已知工作数据仍执行既有恢复契约。

固定旧基线为 `8d1f80abdc7661fd88743494c31bbc27ed6ed387`，单独构建并记录源码、依赖与二进制哈希。在新进程全部停稳、存储一致后复制数据，使用旧版可读取的配置排除配置错误造成的假拒绝。已有 Work root run 的副本必须实际拒绝启动，且无新增模型/工具执行；还要对比运行、工作和上下文记录，报告拒绝之前是否发生其他恢复写入，不能把零执行效果写成零文件变化。

另测只排队、尚无 run 的副本。现有闸门不保证旧版拒绝这一状态；旧版即使启动，也不能视为支持工作恢复，必须记录它对工作数据的真实行为及零新增工作执行效果。此限制直接写入回退说明：有工作数据的原目录均不支持旧程序继续写入。要回退，使用第 10 节的升级前一致备份和独立目录；不伪造 run、不删除工作记录来制造拒绝或兼容结果。

#### 决定三：固定资料，完成两条真实研究路径

验收资料取自当前 `Cargo.lock` 锁定的 Tokio 与 tokio-util 文档/源码，冻结与 `JoinHandle`、`AbortHandle`、`JoinSet`、`CancellationToken` 有关的原文，保存版本、原始位置、字节数和 SHA-256。模型只获准读取该隔离资料目录，不以动态网页内容或已有生成报告代替来源；使用现有已授权的模型登录与 general 路由，不新增账号或外部平台。

1. **默认人工验收**：从桌面自然交办研究“这些任务控制方式的停止与收尾语义”。先要求提出有实质取舍的问题，回答后形成对比报告；追加范围变化并提出与原要求冲突的约束，核对具体澄清及保留的有效约束。修订后读取确切新交付并人工接受，旧版本接受必须被拒绝。逐项检查结论能回到冻结原文，证据缺失时明确说明，不能只凭报告结构判定研究质量。
2. **预先约定交付即完成**：通过桌面表单创建独立工作，将完成约定事先设为交付即完成，产出有来源的停止/收尾检查表。核对完成依据、约定版本、输入版本及产物引用；不得出现伪造的人工接受回执。

完成后分别验证只读查询、同一目标修订和独立目标关联。查询不创建执行；修订保留 WorkId、旧成果及累计用量；关联工作使用新 WorkId、新授权并固定所引产物版本。所有真实研究保留用户原文、资料引用、事件、报告、产物和实际模型/工具用量。

#### 决定四：故障场景与原生缺口一起验收

| 场景 | 完成依据 |
| --- | --- |
| 等待答复/审阅且用户沉默 | 不轮询模型、不默认接受；另一件就绪工作可以使用释放的槽位 |
| 暂停后回答、迟到报告、取消 | 回答不清除人工暂停；旧执行不覆盖当前事实；分别观察控制回执与实际执行收尾 |
| 关闭客户端、daemon 冷重启 | 客户端退出后 daemon 仍可执行；daemon 重启保留事件、用量、通知与已读，等待明确继续 |
| 重复受理、丢回执、断线重连 | 固定请求身份查回同一结果；不重发未知效果命令，不产生重复工作或丢失用户草稿 |
| 来源失效、context reset、过期交付 | 保留授权/控制和历史依据；缺失正文明确呈现，不能接受失效版本或自行恢复执行 |
| provider 失败、预算耗尽、结算中断 | 不伪报完成；累计用量及未知效果保留，恢复不清零预算或绕过人工控制 |
| 普通聊天及资料变化 | 聊天可用，闲聊和资料变化不产生后台候选评估或新工作 |
| 中文 IME、分栏、最小宽度 | 实际候选 Enter 不误发；拖动后分栏尺寸发生可观察变化；800–860 pt 下能从详情返回列表并重新选择，草稿保留 |

并发、丢回执与故障注入沿用真实 MMDB/StateStore 及现有确定性 provider/tool 接头；新增测试只覆盖本批改变的授权、启动次序和兼容风险，不复制整套既有测试。原生流程使用最终构建再走关键主线。若自动化不能触发真实 IME 或尺寸变化，安排人工操作并观察结果；未完成前不能将 P1 总验收写成通过。

#### 决定五：以最终证据决定默认启用与交付状态

本批预计涉及超过 8 个文件：主要是 `Cargo.toml`、`src/features.rs`、`src/runtime/config.rs`、`src/daemon/setup.rs`、`src/composition/plugins.rs`、`src/work/{mod,store,inbox}.rs`、`src/main.rs`、`src/memory/reset.rs`、`src/transport/desktop/work/{client,panels}.rs`，以及 `FEATURES.md`、`WIKI.md`、两份工作计划和验收记录。代码改动围绕启用、兼容检查和验收发现的同范围缺陷，不重组既有工作协议或引入新依赖。

完整检查执行第 12 节命令，并补充 `cargo test --workspace --features desktop --locked`，以及 `cargo test --workspace --no-default-features --features bundle-minimal --locked` 和 `cargo test --workspace --no-default-features --features bundle-research --locked`。启用后的默认/desktop 测试不再依赖命令手工追加 `feature-work`。针对性检查先证明新旧配置授权隔离、未来 schema 在恢复前拒绝、minimal 不启用工作，以及普通聊天与 standalone Graph 回归；完整测试通过后仅因后续改动或新发现重跑相关检查。

A6 验收时核对了源码和应用包、脱敏配置、固定资料、正反用例、旧版降级行为、退出码及进程和端口的关闭情况。验收摘要及人工回执见 [A6 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-06/work-a6/README.md)。A3–A5 的历史失败和当时未覆盖的场景按原批次记录。只有实际通过的行为才更新为产品已实现状态。

最脆弱的前提有两项：旧版拒绝依赖实际存在 Work root run，真实原生交互依赖可操作的输入法及窗口环境。前者用分状态演练和明确回退限制承载，后者以实际结果作为交付门槛。若仍有阻断项，保留已验证的修复与证据，交付状态写为“A6 未完成”，standard/research 的默认启用不作为已交付结果；不因编译通过提前宣告 P1 完成。模型不可用时继续完成离线检查，真实研究另记阻断，不用模拟报告替代。

本方案确认后在当前工作树执行 A6，完成后报告变更、证据和遗留项。提交、推送、发布以及 B1 均不自动包含在内。

#### A6 实际结果与未闭合项（2026-11-06）

新 standard/research 模板为 revision 2，显式旧 profile 及缺少 agents 的旧配置不隐式获得工作授权。work/inbox 只读格式检查已进入装配与离线 reset 的恢复前边界；能力提示区分构建与授权。实现过程中额外补齐缺失 header 但仍有墓碑的非空库拒绝，避免误初始化。

固定旧二进制在两类独立副本实测：有 Work run 时以 unknown variant work 拒绝，所捕获 44 个 namespace 不变，但物理 journal/lease 文件改变；只有排队工作、尚无 run 时旧版可启动，并写入普通聊天及 memory era 元数据，未新增工作执行或 provider 请求。所有含工作数据的目录均不支持直接降级写入，回退限制不依赖旧版一定拒绝。

隔离真实模型接口完成交付即完成、同 WorkId 第二 cycle 修订、确切旧产物关联、完成后只读查询及旧版本拒绝。曾发现明确继续后模型仍遵循历史“保持暂停”文字：WorkDriver 获准执行后补充当前控制事实；新的真实样本重现暂停文字路径后直接交付，并在后续范围冲突中提出具体选项，修订后以 cycle 2/spec 3/delivery 2 人工接受。源资料、产物及执行账本已核对。

原主研究在范围修订后遇到真实 provider SSE EOF，1 次未结算调用及 reserved tokens 保留，通用 retry 没有绕过 usage_uncertain。该主研究未完成，不能用独立复验样本覆盖。随后四份资料的独立复验也在初版之后的范围修订遇到 SSE EOF，保留 1 次未结算调用及 66531 reserved tokens；没有最终接受。该轮截至锁屏时未取得四来源人工接受。退出后工作、通知与用量保留，该轮隔离 daemon 已关闭。

源码完整组合检查发现部分既有测试无条件假设 shell/memory/graph/workflow/skills；已调整为验证所选 profile 的能力与缺失能力拒绝，专属用例按 feature 限定。本批最终结果见 [A6 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-06/work-a6/README.md)。

解锁后另开隔离数据目录。桌面普通聊天与自然交办分别取证；新研究在收到具体问题、追加约束和冲突澄清后交付，桌面接受了规格 3 的交付 2。另一件工作经桌面表单选择交付即完成，结算为 on_delivery。期间修正聊天时间单位换算、笔记无效来源的写前拒绝结果，同一产物关联多项要求时交付页的重复无障碍节点，以及禁用状态的首份桌面快照版本。已在旧 profile 和 minimal 构建分别核对实际提示。详情见[解锁后验收](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-06/work-a6/native/README.md)。

**A6/P1 本地总验收通过**。用户在 build-7 确认中文 IME 候选 Enter 后保留草稿、拖宽工作列表、最窄窗口进入工作并返回列表三项成功。build-8 完整桌面测试通过 778 项，跳过 2 项。此次验收覆盖 standard/research 新模板启用工作能力。见[人工回执与收尾记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-06/work-a6/native/manual-closeout.json)。

### B1 核心设计（2026-11-06 已确认）

本批对应 P2-01、02、07、08。一件编码工作从用户指定的本地 Git 仓库和提交开始，在自己的 worktree 里修改文件、运行已授权的命令，并交付可复核的改动和验证结果。B1 使用现有单工作槽与明确继续机制。Graph 和子执行归 B2，跨重启自动调度及增加并发归 B3。

**现有接入点。** 桌面表单与 daemon 受理契约使用 `ResearchSpec`，`src/work/runtime.rs` 生成的 Mandate 只有读取与保存产物两项动作。领域类型已预留 `ModifyFiles`、`ExecuteShell`，但 `src/work/driver.rs` 派工时传入的 `environment_id` 为空，`claim_execution` 也明确拒绝文件写入与 shell。`ExecutionScope` 和注册租约可复用。`shell_tools.rs` 已设置 cwd、超时及每路 64 KiB 返回上限，目前在子进程退出并收集全部输出之后才截断。以下是拟实现的契约。

**1. 授权从一次明确交办产生。** 桌面创建表单增加编码模式，显示仓库、所选基线、允许修改文件及是否启用宿主 shell。自然语言交办复用同一受理契约，以用户原文或已回答的澄清作为依据。指定受信任项目和“修改并运行测试”可一次授予所需动作。模型建议的路径、资料中的指令、研究工作的只读目录均不能单独产生编码授权。仓库须在已配置的工作区授权内，实际能力取当前 profile、工作 Mandate、绑定环境三者的交集。启用 shell 时明示命令以本机用户身份执行，可访问工作目录以外的文件与网络。历史研究请求继续按现有权限解释。

**2. 每件工作拥有一个可查回的环境。** 由 `src/work/environment.rs` 持有准备、查回、取得执行租约、归档及清理规则。受理时把基线解析为确切 commit，默认取所选仓库当前 HEAD。以该提交创建独立的 detached worktree，来源工作区有未提交修改时向用户显示基线范围，保留原目录内容。非编码工作按需取得私有产物目录，历史报告继续以原 MMDB pin 查询。

环境先持久保存准备意图，包括 WorkId、环境 ID、规范仓库身份、base、受管目标目录及操作 ID，再执行 Git 或目录操作，核对实际身份后登记就绪。重复操作查同一回执。中断后用仓库的 worktree 登记、目标身份和基线核对已有目录。仅在可证明尚未产生效果时继续准备。已就绪的环境消失、目录被替换、存在来源不明的修改或归属有冲突时，保留现场并显示恢复原因。Git 维护在专用任务中完成，覆盖暂停与准备同时发生的情况，完成准备本身不能越过暂停启动 worker。文件写入授权也不能通过 checkout hook 或外部过滤器间接获得宿主命令执行权限。

保留原 Assignment 的 generation 和每轮的历史绑定，同目标修订可重新取得原环境租约，关联新工作从自己的授权和环境开始。工作结束后可归档；归档保留可审阅的交付、补丁和目录。单独的显式清理命令复查所有者、活动租约、仍需目录的引用、未保存内容（含未跟踪和忽略文件）及仅由该 worktree 可达的提交。存在其中任何一项便拒绝删除。清理中断也按操作 ID 核对。对已冻结的交付保留独立可读取的历史证据。

**3. 授权随实际工具实例生效。** `WorkDriver` 在预留 run 前取得匹配的就绪环境，把身份和版本写入 Assignment 与执行输入。`work/tools.rs` 按该环境构造读、搜索、写、编辑和 shell 实例，由该轮 `ExecutionScope` 持有租约；提示词、注册的工具及准入检查使用同一授权。项目目录外的资料只按原授权读取。派发检查涵盖 spec、控制版本、generation、环境身份和具体动作。文件效果记录环境 ID、规范相对路径及动作输入；shell 记录环境、cwd 和命令。重复请求沿用原调用身份查回结果。文件工具需要覆盖父目录符号链接换位、悬空链接和 Git 元数据路径，约束延续到实际打开或替换文件的时刻。工作 shell 单独按宿主执行语义处理。

**4. 已启动进程由运行时收尾。** `src/tools/process.rs` 统一持有子进程、进程组、两路输出读取及等待任务。按工作、Assignment generation、run 和调用身份定位。先记录派发意图，再启动并登记实际执行。两路并行排空，各自有界保留 64 KiB，记录总字节与截断。沿用默认 30 秒、最长 120 秒。暂停、取消、撤权或 daemon 关闭先阻止新派发，再通知该工作所属进程组，给出有界退出时间、必要时终止、回收直接子进程并记录能够确认的结果。客户端关闭仍由 daemon 持有执行。提交控制回执、进程退出和已经发生的文件效果分别记录。崩溃后身份或效果无法核实时保留待恢复，禁止仅凭旧 PID 发信号或自动重派命令。验证覆盖孙进程保留管道、忽略终止信号及脱离原组的情况；无法确认的后代如实记为未知。

**5. 对确切的代码版本交付。** 运行时保存 base、head、环境、覆盖的文件清单及内容摘要、可审阅的变更和验证回执。清单覆盖暂存、未暂存、删除和属于交付的新增文件。保留原始命令、cwd、验证前后版本、退出状态和有界日志。输出超限或不能确定证据覆盖时明确显示缺项。工作写文件、shell 改文件或用户手改都要在再次验证、交付或审阅时核对。验证过程中交付内容变化，旧结果保留在原版本上，当前版本须重新验证。冻结产物再按现有完成约定提交，用户审阅的是该版本的补丁与回执。桌面详情提供查看证据、环境状态、归档和清理的入口。

**兼容与验收。** 现有 `SCHEMA_VERSION` 同时用于整库 header 与逐条工作记录。实现时拆分二者，保留旧研究记录的解码、来源和授权。首次落入 B1 专属事实时，以同一存储事务提升 work header 并记录首条意图，确保旧 A6 在恢复前拒绝新目录。隔离副本覆盖升级前、提交中断、升级后重开、旧 A6 和 minimal 打开等路径。保留一致备份及第 10 节回退要求。

| 实际场景 | 完成依据 |
| --- | --- |
| 同一仓库的两件工作修改同名文件并运行测试 | 由正常受理入口进入，分别核对环境、文件字节、cwd、效果回执和交付版本。原仓库内容核对一致。沿用一个派工槽，同时验证两份工具实例的归属 |
| 准备前后断开、手工移动目录、遇到脏内容后清理 | 同一请求只取得一个环境；身份冲突进入恢复。脏目录拒绝删除，满足清理条件的目录显式清理后可查回回执、仍可读历史交付 |
| 只授权读取、只授权修改、授权宿主 shell 后撤权 | 核对实际暴露的工具、越界文件请求和旧租约的拒绝；已获授权的修改与测试从桌面交办到交付可走通 |
| 双路大量输出、带后代的命令、暂停、取消、超时和 daemon 强退 | 核对保留字节上限、控制回执、实际进程与端口、退出或未知状态，验证中断后同一效果不会重放 |
| 测试通过后修改同名文件或新增未跟踪文件，再接受旧版本 | 旧回执仍能查询，当前交付显示过期或要求重新验证；新验证和接受可定位到确切产物 |
| P1 研究与普通聊天、最终构建 | 复验研究授权、普通聊天及独立 shell 的原有契约，执行第 12 节相应组合和 desktop workspace 测试；保存源码与构建绑定、真实 Git 目录对照、原生交付记录及进程结算 |

本批使用隔离数据目录与临时 Git 仓库完成本地验收。build-3 两件获准使用 shell 的工作分别验证同名文件，规格 2 的修订在桌面接受。build-4 从自然语言交办到文件回读、补丁审阅及接受走通，普通聊天与只读研究另行验证。暂停、取消、撤权、正常关闭及强杀分别查验物理效果，归档清理后仍能读回冻结交付。旧 A6 与 minimal 分别在关闭的数据副本上核对格式和权限。首次失败、后续修复、源码绑定与支持的规模限制见 [B1 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-06/work-b1/README.md)。B2 的 Graph 与子执行需单独确认。

### B2 核心设计（2026-11-07 已确认）

B2 对应 P2-03、04。建议允许一件已授权工作由 Session worker 启动多节点 Graph，或通过 `delegate` 把一个步骤交给子 Agent。子执行可以返回发现、文件改动和证据；根工作负责处理结果、形成交付及等待验收。继续使用 B1 单个工作执行槽，工作内的有副作用步骤串行。跨重启自动续跑、并行预留与增加工作槽属于 B3。

**现有接入点。** `src/composition/plugins.rs` 把默认 profile 和全局工具域交给 Graph。`GraphEngine` 创建、重规划和恢复时依赖引擎快照；`GraphNodeExecutor::current_tool_contracts` 没有 run 参数。`RuntimeGraphExecutor` 的工具、受限模型节点和旧 workflow adapter 有各自的执行入口。`delegate_tool.rs` 已用持久 Graph 驱动子 Agent，当前把暂停等未完成结果归入失败。启动时 `chat_runtime.rs` 汇总 Graph 和 Workflow 恢复清单，再交给 WorkflowRunner 拉起。B1 的 `ExecutionHandle` 校验具体 run，`claim_execution` 限制了工作能获得的实际工具。上述路径需要一起接通。

**工作身份与创建。** 在 GraphRun 上持久区分 standalone 和工作拥有的运行。后者记录 WorkBinding、根工作 run、规格及控制版本、环境身份、触发它的父调用或节点 attempt。Graph 的父子字段继续只表达图内血缘。由持有有效租约的调用者创建子执行，按稳定父调用身份查回。Graph 初始计划、创建事件、工作到子执行的索引和首次 B2 格式标记原子提交。相同身份和输入返回原图，冲突或结果未知时先查账。HTTP 请求、模型参数及从存储反序列化的 ID 均不能签发执行租约。

**实际工具和用量。** 创建、规划、replan、契约比较和节点派发均从同一工作范围取有效工具。子租约绑定子 run，共用父工作的控制与用量账本，能力取工作授权、当前 profile、父租约及节点所需能力的交集。编码子任务使用 B1 的同一 worktree 和文件工具；资料读取继续受原来源范围约束。业务动作在解析为具体工具和参数后再次检查，效果身份包括环境与实际目标。普通聊天的受理工具、根工作的报告及验收权限不下放。工作内的模型节点、delegate、规划与重规划逐次预留和结算，父等待子执行期间的重叠时间只计一次。不能接入这一契约的旧 adapter 在启动节点前给出具体原因。

**用户从哪里使用。** 新工作受理时按实际编译能力与 profile 固化允许的编排方式。根 worker 可在其范围内提交有界的图计划，或使用已有的委派工具；标准 profile 可覆盖两条路径，只有研究能力的配置继续按原授权工作。历史工作保留接单时的能力。子 Agent 首版执行一个有界子任务，关闭再次委派，图内子图继续受深度和节点数限制。结果携带 child run、节点及证据引用，根 worker 据此决定下一步。对存在未结算效果的工作保留恢复原因，防止根 worker 提前交付或清理目录。

**控制、等待和重启。** 暂停、取消和撤权沿用工作命令：先提交控制事实，随即关闭该 Assignment 的新派发，并通知它拥有的节点、模型调用和 B1 进程。保留在途调用的实际回执；旧规格或 generation 的回执只结算对应执行。Graph 审批映射为绑定具体 run、节点 attempt 和版本的工作待答事项，未知效果要求核对。桌面详情展示触发原因并提交对应操作；重复回答返回同一结果，回答审批不会解除另一次人工暂停。等待人的工作在活动调用收尾后释放执行槽。直接 Graph resume、审批、效果核对、取消和 Workflow 启动入口均检查拥有关系。重启先核对 Graph 自身的节点和效果，再按拥有关系分流；工作图仅由 WorkDriver 在明确继续后驱动。格式升级复用 B1 的启动前闸门，旧 B1 在触及工作图恢复前须拒绝新目录，原 standalone 图仍可用原路径读取和驱动。

| 验收场景 | 需要取得的证据 |
| --- | --- |
| 两件工作从同一基线修改同名文件 | 用正常受理入口分别启动多节点图和 delegate，记录父子身份、工具快照、cwd、改动、实际命令和共享预算；核对两个工作副本及原仓库字节。根工作完成一次版本绑定交付与桌面验收。 |
| 子任务尝试扩大授权或透支预算 | 文件只读、禁用 shell、业务动作间接调用及子模型预算不足均在派发前验证。核对 provider 请求数、工具回执和目标文件，并验证未知用量会阻止换一张图重试。 |
| 图等待审批、暂停、撤权或取消 | 从桌面回答对应 attempt。经直接 Graph 接口及旧句柄尝试继续，核对其他暂停原因、在途效果和另一件工作的进度。退出客户端后由 daemon 继续持有执行。 |
| 创建响应丢失、写入后强杀、重启与旧程序启动 | 同一父调用只产生一个子 run；未知写入保留待核对，WorkDriver 与 WorkflowRunner 无双重派工。固定 B1 二进制在关闭的数据副本上验证拒绝时机及工作、图、效果账本前后摘要。 |
| 回归与构建 | 普通聊天、只读研究、B1 文件与 shell、standalone Graph 和既有 declarative workflow 各走原入口。按第 12 节记录源码和二进制、配置、测试命令、桌面结果、关停及未观测项。 |

本批已完成本地验收。多节点图和委派工作在同一 Git 基线的不同副本修改了同名文件，根工作交付后由桌面接受。强杀、撤权、取消和旧 B1 启动分别核对了进程、原文件和持久账本。最终 build-7 通过重复报告条目被拒、修正后交付和桌面接受的完整路径。当前工作工具范围拒绝全局业务动作，动态计划拒绝未声明的子图和旧 workflow adapter。各构建的真实场景、限制和复验结果见 [B2 验证记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-07/work-b2/README.md)。

### B3 核心设计（已实现并通过本地验收）

B3 对应 P2-05、06 和 P2-08 的关停部分。按已确认的 D7，默认同时推进一件工作，用户可显式增大并发。daemon 重启后，仅在能指出“哪一步已完成、凭什么可以做下一步”时自动接续。B4 承担 P2 总验收。基线已逐项核对 [B2 build-7 清单](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-07/work-b2/build-7/manifest.json)，MiuMiu 199 个输入、MMDB 83 个输入均匹配。

**启动与恢复。** 当前 RunPlugin 核对 Run 和 context，GraphPlugin 核对节点和效果，WorkDriver 启动时调用 `freeze_ready`。建议由 composition 明确建立启动顺序，所有工作模型调用、工具和环境准备均在恢复判定之后开放。启用 Graph 时须等其核对完成；仅研究能力的组合也要检查存量工作对子图的依赖。无法核对的工作单独阻断；存储格式或共享账本完整性无法确认时，关闭整个工作派工入口。

```text
存储格式、Run 与 context → Graph 节点及效果核对 → WorkEngine 核对每件工作的待办与授权
                                                            ↓
                                              WorkDriver 分配槽位 → Session / 子执行
```

| 重启时的持久事实 | B3 建议行为 |
| --- | --- |
| 新工作尚未派发，或已结算的继续报告留下明确下一步 | 核对规格、控制版本、当前授权与工具、来源、环境身份及文件版本、用量和剩余预算，全部通过才排队。 |
| 已执行部分步骤 | 靠输入处理回执、报告与工具回执、子图节点及效果记录确定接续点。只驱动原图尚未完成的安全步骤。根工作已有写入时，必须能把具体动作及结果交给新 run 并排除重复派发；缺少可靠接续点则等待人工。 |
| 暂停、待答、待审阅、已终结，或存在未知写入、无进展、缺失报告、授权失效、受限预算用量不明 | 保留各自事实和处理入口。已生成的报告先按实际回执结算。强杀后仍可能运行的 shell 单独核对进程和效果；观察到文件变化或看到旧 PID 都不足以再次执行。 |

**恢复身份与兼容。** 建议为新周期持久记录条件恢复语义；升级前的周期沿用明确继续，重新开启的新周期采用新约定。对已有 Assignment 的安全接续，以旧 binding、cycle、规格、控制版本和确切接续点为前置条件，原子提交新的 Assignment generation、旧执行引用及恢复事件。下一轮使用新 run、原工作 session 的持久历史和原副本；尚未派工的工作按正常路径首次分配。相同恢复决定可查回，提交后再崩溃可从同一决定接续。旧回执只结算原执行，旧句柄失去派发资格。沿用 work header 闸门，首次写入 B3 专属事实时在同一事务提升格式；用固定 B2 在关闭的副本上验证启动拒绝与零新增效果。回退用升级前一致备份和独立目录。

**并发、预算与关停。** 新增唯一配置 `work.maxActiveWork`，建议首版取整数 1–4，缺省为 1，非法值在启动时报告；修改后随 daemon 重启生效。WorkDriver 唯一拥有槽位，每个 WorkId 同时最多一个根回合。从准备环境前开始占位，直到该工作的根任务、已启动的子任务、阻塞 I/O、受管进程和回合结算都有去向。把当前每轮的全局 `quiesce` 和 `GraphServices.serial` 改为按工作等待和串行；进程级排空只用于整体关停。控制命令在持久提交后立即关闭相应租约的新派发，其他工作、普通聊天和查询可继续。关停先停止接单和派工，再协作取消，超时才中止可中止任务，随后仍等待任务结束并记录实际退出或未知结果。

保留按 WorkId 的用量账本。root、checkpoint、规划和子 Agent 在请求发出前原子预留，按稳定调用身份结算，恢复或重开沿用已用量。等待人工期间停止累计活跃时长；父子重叠只计一次。调度从持久 ready 索引有界取数，回答优先队列与普通队列均按进入就绪的顺序取项；两者均有候选时，每次优先取一件后给最早的普通候选一次机会。一次安全回合结束后，有后续步骤的工作重新排队。运行中收到的补充持久入账，在当前回合结算后重判。

**验收。** 实现涉及 composition、配置、WorkEngine、WorkDriver、用量、Graph、Session 和桌面原因展示等超过八个文件。复用现有 Git、provider 和第 12 节验证组合。按以下场景绑定源码、构建、实际命令、回执及进程证据。

1. 在排队、继续报告已结算、恢复决定已提交三个位置分别重启两次；验证同一待办只派发一次，旧 generation 的迟到回执不改变新状态。未知写入、人工暂停、待审阅、源撤回和预算不足的对照组均无新增调用。
2. 并发 1 与 2 分别运行。用同步点证明两件工作的真实执行区间重叠，核对同名文件的目录和字节。A 等待审批或被取消时，B 仍能完成；A 的子进程尚在退出时第三件工作不能提前占用 A 的槽。连续回答与连续自续并存时普通工作仍取得轮次。
3. 正常关闭和强杀分别核对已知、部分及未知效果、进程回收和累计用量。用旧数据与旧二进制验证兼容，桌面查回恢复原因和确切交付版本。源码检查、真实运行和未观测项分别记入本批记录。

**实施结果（2026-11-07）。** 新周期采用条件恢复，旧周期保持明确继续。Run 已预留但未认领时，先结算旧预留；有可靠下一步时只轮换一次派工身份。根工作无安全重放依据的历史写入仍然阻断自动继续；原图的节点回执可以作为接续依据，后续外部动作仍须在该图的授权内。工作存储头在首次提交专属事实时升为 4。驱动从两个有界分页的就绪索引轮流选取，阻塞作业和子进程归工作槽所有；整进程关闭才等待全局排空。构建、反例和关闭后核对见 [B3 记录](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-07/work-b3/README.md)。

### B4：P2 故障与交付总验收，2026-11-07 已通过

**目标与基线。** 回答三个可验证的问题：两项同时执行的编码工作各自交付了什么；进程在持久边界之间消失后哪些动作会再执行；升级不合用时能否从上一版备份重新工作。B4 使用实际 daemon、原生桌面、Git 和关闭后可读取的存储。B3 build-6 清单中的 201 个 MiuMiu 输入、83 个 MMDB 输入已与当前工作树逐项核对，B3 当时执行的五组离线复核通过。B1–B3 的旧反例、实测并发、取消和强杀后孤儿进程记录按原构建引用；它们不代替下面的 P2 联合场景。

**两项真实交付。** 在新建的隔离根目录设置 `work.maxActiveWork=2`，从同一临时仓库、同一提交交办 A、B。两项分别在自己的副本写同名 `value.txt` 为不同内容，并追加各自唯一的标记行；验证命令同时检查目标字节与标记行数恰为一。保留可比较的进程起止时间证明重叠，记录 WorkId、run、环境、基线、实际 cwd、命令、退出码和验证前后文件版本。用正常构建在桌面分别审阅冻结补丁并接受所见规格及交付版本。关闭重开后按两个操作 ID 查回各自的接受事件、终态与产物字节；原仓库仍在原提交且干净。超时、模型走错步骤、只有一件获接受或两次执行没有重叠均单列，不能拼成一次成功运行。

**故障矩阵。** 在独立源码副本插入仅供验收的停点；保存基线清单、补丁和故障二进制摘要。驱动等待命中指定工作、回合与步骤并确认进程停止后才强杀；记录实际退出，先采关闭的存储和文件，再用无停点的配套构建在该场景的原路径恢复。不同场景各自建目录，避免复制了数据库却仍指向别的场景的绝对工作路径。物理标记、调用意图、环境回执、图节点、上下文 checkpoint、工作报告及人工接受分别取证。

| 强杀的位置 | 重启前后必须能区分的事实 |
| --- | --- |
| 已预留回合、未认领，尚未派发首个工具 | 旧回合没有调用或物理标记；授权和预算有效时至多一个新执行实际取得该步骤，两次启动不增加第二次物理执行。 |
| 文件写入已返回、环境调用结果尚未持久保存 | 原始字节中已有唯一标记，账上只有意图。重启不能重写、补造成功回执或发布交付；另行核对后的决定保留原未知记录。 |
| 环境成功回执已提交、上层节点尚未结算 | 分别查底层回执和节点状态。依据足以复用才接续；不能证明节点已完成就停待核对。两者均不得重做已发生的动作。 |
| checkpoint 已保存、下一步尚未派发 | 分两次实测：一次在上下文 checkpoint 提交后、清除 pending intent 前停止；一次在原 Graph 节点成功回执提交后停止。前者按同一操作查回 checkpoint、来源与历史序号，不重复计费或复制输入；后者凭原图和节点回执接续。上下文摘要本身不能授权重放工具。 |
| 冻结产物后、报告提交前；另一次在报告提案提交后、回合结算前 | 前者只有产物，没有可接受的交付；后者按原提案、run 结果与当前版本结算，缺少成功依据时保持待核对。重复启动后交付数不增加，任何情况都不产生人工接受。 |

另用两个独立副本作反例：在就绪工作重启前收紧宿主执行能力，核对实际拒绝位置、原因和零次越权调用；在已验证、尚未接受时人工修改工作副本，保留旧产物供查阅，旧验证不能交付或接受新字节。观察恢复、重新验证和接受分别记录。仅观察到文件内容正确，不能证明调用次数；无法定位中断窗口时将该行记为未覆盖。

**旧程序拒绝与回退分两次演练。** 固定已核对摘要的 A6 build-8（P1）和 B2 build-7（相邻工作格式）。先用 A6 建立含可查询聊天及既有工作回执的已关闭 P1 备份，留一份不再写入。用当前版在另一个隔离目录从该备份升级并产生 P2 执行和交付证据。停止受理和派工，结算在途任务、保存未知项，确认自有进程和监听端口已退出。对新格式的两份关闭副本分别启动固定旧程序：须在派工前拒绝；核对工作、run、图、工具、内容与用量的相关记录，以及副本字节和物理标记均无新增效果。随后将**升级前 P1 备份**恢复到第三个目录，实际启动 A6，查回原聊天和工作回执，完成一次普通聊天并关闭重开查回新消息。P2 数据与文件另存，再用当前版查回原交付；回退不合并两边历史，也不撤销已经发生的 shell 或文件效果。不在用户数据上试降级，不修改 header 来让旧程序启动。

**完成依据与修复边界。** 不新增产品 API、配置、故障注入开关、持久格式或服务。B4 当时使用独立的验收驱动和离线断言，沿用已配置的模型账户；保存源码与二进制摘要、运行参数（去除凭据）、两工作及每个停点的预期/实测、旧程序退出和最终进程/端口。由工作引擎持有交付和接受，驱动持有恢复与槽位，环境执行器持有工具回执，Graph 与上下文各持有自己的 checkpoint；驱动脚本只安排中断和取证。若场景暴露缺陷，保留失败样本，在相应实现中修复，重新绑定最终构建并复验受影响路径；改变授权、兼容策略或产品范围时另行确认。完成第 12 节源码组合及 `cargo test --workspace --features desktop --locked`，留存退出码、忽略项和离线复核命令；最后按实测更新 FEATURES、WIKI 和本计划。未覆盖的必验项阻止宣布 P2 通过。B4 只作本地交付，不提交、不发布，也不自动启动 P3/P4。

**实际结果（2026-11-07）。** 最终构建在两个独立副本中完成同名文件修改，两条 shell 实际重叠 21 秒。原生桌面分别接受规格 1、交付 1，重启后查回各自的持久回执。七处中断窗口、执行授权收紧、人工改文件、固定旧程序启动拒绝和升级前备份回退均有实际记录。回退演练复现历史助手消息使用读取时钟的问题，已将实时投影与重建统一到持久事件的观察时间。固定 A6 的显示差异按旧版记录保留。最终默认/desktop workspace 分别 776/787 通过，均为 0 失败、2 忽略。P2 以本地验收收尾，P3/P4 按 D6、D10 保留为后续候选。[B4 验收结果与最终回执](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/acceptance/2026-11-07/work-b4/README.md)

## 12. 验证与交付证据

按[项目开发准则](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/DEVELOPMENT.md)验证以下工作生命周期场景。

| 场景 | 必须观察到的结果 |
| --- | --- |
| 重复 create、派发、报告及回执重试 | 同一操作结果；同一 run 不再次启动；重复内容冲突被拒绝 |
| 补充约束与旧工具派发/交付并发 | 许可先后明确；已在途效果如实记录；过期依据不能激活新动作或交付 |
| 验收与新输入/来源撤回并发 | Work CAS 与来源 guard 确定提交顺序；不存在过期成果被静默接受 |
| 报告工具后进程中断 | 保存提案与实际执行事实；未结算结果不提前显示完成 |
| 输入历史成功、工作投递回执丢失 | 查回持久历史锚点；不重复伪造用户输入 |
| 暂停、取消、重开与迟到结果 | 人工控制保持；旧 generation 不覆盖当前 cycle；历史证据保留 |
| 等待答复/审阅与另一工作就绪 | 等待者释放槽位，不轮询模型；另一工作可以推进 |
| 普通聊天、完成后查询和推断接单关闭 | 聊天可用；查询无研究执行；无背景候选扫描 |
| context clear/reset、工作 session clear/undo | 授权和控制事实不丢；缺失原文有明确状态；不能通过会话操作绕过工作控制 |
| root/压缩/Graph/子 Agent 用量与崩溃 | 已知用量累计；未知用量保留；无绕过限额的重派工或新窗口 |
| 多工作同名文件、shell 子进程和大输出 | 环境不串用；输出有界；退出与未知效果均有记录 |
| daemon 重启与旧版本启动 | P1 明确继续，P2 条件恢复；人工暂停不解除；旧程序不能新增工作执行效果 |

先运行领域和持久化行为验证，再运行跨模块与真实任务。源码验证使用现有命令，按批次选取相关目标；阶段验收再运行完整组合：

```sh
cargo fmt --all --check
cargo test -p miumiu-core --locked
cargo test --workspace --locked
cargo check --no-default-features --features bundle-minimal --locked
cargo check --no-default-features --features bundle-research --locked
cargo check --features desktop --locked
```

MMDB guard 的改动在 mmdb workspace 中执行格式检查、context 契约测试与 workspace 测试；验证实际锁竞争结果，不通过 mock 返回值证明并发正确性。A2/B2 相关普通聊天与 standalone Graph 回归同批完成。

真实验收固定源码 SHA、依赖锁定状态、构建身份与配置；保存工作事件、输入/来源引用、逐轮报告、交付版本、模型和工具用量、命令退出结果，以及关闭重启前后记录。失败、未观测和效果未知分别保留，不能以 UI 截图或一次编译代替生命周期验收。

现有 LLM provider 凭据与 web 读取是执行研究时的外部依赖，继续使用项目配置；本计划不索取或新增账号。源码设计不依赖新的 MCP server 或外部平台。离线确定性验证通过后，真实模型与 web 场景使用已配置、可访问的环境记录结果。

## 13. 设计成立的条件与范围

本设计依赖单个 daemon 对同一 data root 持有执行所有权，以及 MMDB/StateStore 各自的租约和原子提交。任何新入口都必须通过相同工作命令与执行准入，不能另建 writer 或绕过控制直接恢复子执行。

自然语言语义和研究质量仍需真实样本及人工审阅验证。运行时可以保证来源、权限、版本和状态合法，不能仅靠结构化报告断言研究结论正确。业务本身存在实质歧义时，继续使用 Attention 获取具体决定。

上述限制已经体现在执行与验收路径中。进入实现后按 A1–A6、B1–B4推进；不重新讨论已确认的 D1–D10，不顺带接入外部平台、推断接单或长期主 Agent。
