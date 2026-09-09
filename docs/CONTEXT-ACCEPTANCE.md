# 真实任务质量验收

日期：2026-09-09。基线：MiuMiu `ad94539`，MMDB `2148a68`。本轮改造与受控真实任务验收完成：十四项能力取得对应证据，三类任务的产物经人工、独立数值计算或原生 MMDB 读取核对。模型失败及续接过程同时保留，见本页与[证据清单](acceptance/2026-09-09/manifest.json)。

本文同时规定后续复验的方法。日期目录保存本次样本的产物与验证结果；产品契约仍以 [FEATURES.md](FEATURES.md) 和两仓库的实现说明为准。

## 数据、模型与执行边界

研究输入是 SQLite 官方 [WAL](https://www.sqlite.org/wal.html)、[Isolation](https://www.sqlite.org/isolation.html) 等公开文档的 2026-09-09 快照。行情输入是 ECB 官方 `EXR.D.USD.EUR.SP00.A`，单位 USD per EUR，截取 2025-01-01 至 2025-02-28。来源 URL、原网页摘要和模型可见文本摘要保存在 [sources.json](acceptance/2026-09-09/sources.json)；[原始 CSV](acceptance/2026-09-09/ecb-usd-eur-2025.csv)保留实际数值输入。

复杂研究、PMO、行情分析与三类重规划使用现有 Codex 接入下的 `gpt-6-astra`；初始简单图和模板演进使用 `gpt-5.3-codex-spark`。这些是隔离验收配置，不是用户默认模型配置。普通模型循环仍为 10 轮。单次多窗口验收另有 600 秒墙钟上限，包含额外的 checkpoint 模型调用；它不是延迟目标。

| 实际运行 | run ID | 该次墙钟时间 |
| --- | --- | --- |
| 公开资料研究 | `1b439eaa-b227-4227-802a-8c6736cb0e0f` | 185.030 秒 |
| PMO 子 agent 交接 | `3158c14e-2d81-41c7-96e4-edaeec2db2f7` | 224.231 秒 |
| ECB 历史分析 | `170084c5-4427-469a-b748-81c076421c9a` | 97.314 秒 |
| 同 run 三窗口核对单 | `712dac21-4049-4e2d-994c-865b3d678543` | 343.183 秒，笔记保存另需续接 |
| 当前来源笔记续接 | `221a6432-c94f-45a9-8a9f-897d18420006` | 46.664 秒 |

这些是单次观测。模型及可用上下文配置不同，不能据此作等预算的模型性能比较；完整成功、失败和工具结果见 [run-results.json](acceptance/2026-09-09/run-results.json)。

各测试根目录有独立配置、工作区、运行状态和 `context-v1` 数据库。模型只接触公开资料和生成的测试内容。文件工具受工作区限制，未启用 shell、外部消息或交易操作。跨 agent 场景仅主 agent 获得本地委派权限，子 agent 不能再次委派。业务动作由可信验收代码显式绑定为测试目录内的一次文件写入。

数值 oracle 在模型工作区之外从原始 CSV 独立计算。模型生成 JSON 后才运行验证器；后续 PMO 复核可以读取已经产生的验证报告。生命周期验证只修改已关闭数据库的临时副本，原始验收数据库保留。

## 十四项能力与证据

| 验收点 | 本次实际操作与可核对结果 | 证据 |
| --- | --- | --- |
| 长任务连续性 | 同一研究 session 经三次跨用户轮压缩，恢复项目目标、快照约束、进度和原始资料细节；同一 run `712dac21…` 内又提交 checkpoint 7、8、9，恢复后的事实核对通过 | continuity 1–3、[最终窗口核对单](acceptance/2026-09-09/artifacts/context-window-audit.md)和原生 checkpoint 链 |
| 会话与历史连续性 | 关闭运行器后直接使用 MMDB 读取：连续 sequence、唯一 event ID、工具调用与结果配对、完整分页载荷、原文来源；checkpoint 按 previous 和 window 连成一条链 | [独立读取](acceptance/2026-09-09/mmdb-independent-verification.json) |
| 自主保存与召回 | 研究模型主动 `save_note`，来源包含实际资料读取和文档写入；后续 PMO 召回该知识。模型推断保持 inference 身份 | [研究产物](acceptance/2026-09-09/artifacts/research-report.md)、[运行记录](acceptance/2026-09-09/run-results.json) |
| 原始历史回溯 | 交接笔记未保存的只读 WAL 细节，通过 context 原文找回：3.22.0 门槛与三个择一条件；未重新读取 corpus | [continuity-1](acceptance/2026-09-09/artifacts/continuity-1.md)、[continuity-3](acceptance/2026-09-09/artifacts/continuity-3.md) |
| 跨 agent、跨 session 共享 | 新 PMO session 的真实子 agent 召回研究 session 的笔记和原始来源，再生成交接计划；保留 main/subagent、session、run 来源 | [PMO 计划](acceptance/2026-09-09/artifacts/release-plan.md)、原生独立读取 |
| 执行状态独立 | 同一模板创建 A/B 两个真实运行，各自有独立输入、产物、执行 ID 与计划版本；A 调整到计划 2，B 保持计划 1 | [模板运行](acceptance/2026-09-09/template-runs.json) |
| 图关系有效 | 模型建立业务对象、显式依赖关系和动作。原生 harness 从目标出发找到无查询词命中的 `LANTERN-Z9`：matched_terms=0，路径包含实际关系 pin；depth=0 时无法这样找到它 | [生命周期验证](acceptance/2026-09-09/mmdb-lifecycle-verification.json) |
| 信息修订 | 模型根据“全程同一快照且历史可更正”的用户约束，将研究笔记从 r1 修订为 r2；后续窗口恢复 r2，并明确 PMO r1 与旧开放项的历史身份 | [continuity-2](acceptance/2026-09-09/artifacts/continuity-2.md)、continuity-3、生命周期验证 |
| 工作流利用上下文 | 初始计划和调整后计划携带实际召回 pins。保留完成的 kickoff 执行 ID、效果记录和文件内容 | [图验证](acceptance/2026-09-09/graph-verification.json) |
| 执行中自主重规划 | 分别注入用户约束、新证据、文件读取失败；实际 LLM 把计划 1 调整为计划 2，记录原因，保留已执行事实，各完成一次重规划 | 图验证及三份 [constraints](acceptance/2026-09-09/artifacts/graph-constraints/release-plan.txt)、[evidence](acceptance/2026-09-09/artifacts/graph-evidence/release-plan.txt)、[failure](acceptance/2026-09-09/artifacts/graph-failure/release-plan.txt) 产物 |
| 模板与运行独立演进 | 实际成功运行形成候选，经过真实测试运行、验证和发布得到 v1；A 的独立改进再验证为 v2；后续显式选择 v2 并执行新增阻断步骤。v1 内容不变 | [模板版本](acceptance/2026-09-09/template-result.json)、模板运行 |
| 业务动作执行衔接 | 模型发现对象上的动作，通过真实 `action_<id>` 工具执行一次本地复核记录；原生读取 ActionExecution=Succeeded，作用对象和动作版本精确匹配，可选 null 输入被还原为缺省 | [动作 pins](acceptance/2026-09-09/business-pins.json)、[实际文件](acceptance/2026-09-09/artifacts/fx-check-record.txt)、生命周期验证 |
| 统一接入语义 | 独立 Rust 程序不依赖 MiuMiu，使用 `mmdb::context` 打开真实任务数据库，读取身份、版本、来源、历史、关系、动作和 checkpoint；在副本上校验修订及清除后的重开 | 原生独立读取与生命周期验证 |
| 范围和预算 | 非共享 workspace 与其他 owner 的访问被拒绝；真实对象上以 1 candidate / 1 edge / 1 result 执行有界召回。文本分页、模型输入预算及遍历不完整标记另有边界回归 | 生命周期验证及隔离测试结果 |

跨 agent 的实际交接是 research → PMO 子 agent；行情数值任务使用另一独立数据库，随后由 PMO 角色在该数据库建模并执行复核动作。上述证据不混同跨 session 知识复用与同一运行的恢复位置。

最后独立读回覆盖研究/连续性数据库的 2807 条历史、2872139 字节原文，以及行情/业务动作数据库的 942 条历史、170948 字节原文；合计 3749 条、3043087 字节。两个数据目录的工具调用均有唯一配对结果，所有被检查的来源可历史读取，其他 owner 的召回均为空。当前来源续接笔记 `object/01M22DEK8PG69HST9727BPHSRX@1` 也在独立召回结果中。

## 三类任务的质量判断

### 研究与窗口恢复

研究报告区分资料事实、设计建议和待验证事项。人工逐项核对单写者、同机与文件系统限制、长读对 checkpoint 的影响、1000 页阈值、WAL 备份边界和文档快照中的修复要求，并检查 22 处引用范围。报告没有把公开文档的一般描述当成本机吞吐、耐久性或恢复试验结果。

窗口恢复刻意查询未进入初始交接笔记的细节，并禁止重新打开 corpus 和已生成报告。第二次窗口加入业务约束后，r2 明确排除“结束并重开读事务的分段回放”等价于全程同一快照。第三次窗口能定位原始用户输入、r1/r2、WAL 与 Isolation 原文，并区分已完成文档和未执行验证。

历史版本可读与当前依据可用是两个条件。部分后续 `save_note` 和 PMO 修订尝试使用了传递过时的来源，因此被拒绝；原始工具结果和错误均保留，模型没有把拒绝的修订称为成功。初始研究自主保存、PMO 跨 agent 交接与研究 r2 修订已有成功证据。单 run 三窗口的核对单写入后，保存笔记同样因旧 PMO 来源被拒绝；随后以明确的来源约束续接，模型使用独立当前来源成功保存，run 为 `221a6432-c94f-45a9-8a9f-897d18420006`。这次续接不计为无干预的一次性完成；模型仍需更稳定地区分可审计历史与可作为当前依据的来源。

### PMO 与动态工作流

主任务实际委派子 agent，子 agent 从 context 恢复研究，生成具有依赖、验收证据和人工放行要求的计划。模型没有虚构负责人姓名、日期、测试结果或发布批准。

三类干预由测试代码在真实执行边界施加，初始计划和调整后计划由实际 LLM 生成：

| 干预 | 可观察调整 |
| --- | --- |
| 用户要求先独立验证恢复 | 在最终报告前新增 blocker 文件写入，报告明确延后放行 |
| 受控案例新增未修复 SQLite 版本证据 | 保留已经完成的 kickoff 和资料读取，补充修复门槛与单独阻断文档；不将案例版本称为本机安装版本 |
| 原定 handoff 文件未交付 | 保留失败读取事实，转向现有 fallback 文件，报告明确证据降级及尚未核验的事项 |

三次重规划均只有一次物理 kickoff 写入，不能用重写同名文件掩盖副作用重放。模板实验另行验证两个运行和两个模板版本，不以单一成功图代替模板复用验收。

### 历史行情数值

任务从 42 条 ECB 发布观测中，按日期排序，取截至 2025-02-28 的最近 20 条，实际窗口为 2025-02-03 至 2025-02-28。不补自然日，也不将这些观测等同于所有外汇交易日。

| 数值 | 独立 Decimal 结果 |
| --- | --- |
| 首值 / 末值 | 1.0274 / 1.0411 |
| 区间变动率 `(末值/首值−1)×100` | 1.333463110765037959898773600% |
| 相对窗口内累计最高值的最大回撤 | −0.9786989061600460564191134100% |
| 回撤峰日 / 谷日 | 2025-02-05 / 2025-02-10 |
| 最近 5 / 20 观测均值 | 1.04676 / 1.04125 |

模型 JSON 的 15 项字段全部通过独立核对，数值绝对容差为 `0.0000005`。[报告](acceptance/2026-09-09/numeric-verification.json)同时记录原始 CSV 与模型产物 SHA-256。ECB 参考汇率的变动率不是可实现的策略收益；本任务只验证数据选择、方向、公式和计算。

## 由真实任务和复查驱动的修正

| 实际问题 | 修正与回归边界 |
| --- | --- |
| 严格模型只看到 context 的 command，无法发送参数 | 完整描述 18 个操作，采用封闭 `request` 对象和操作分支；模型端属性数组归一化为原生属性表；检查实际严格提供方转换及原生调用 |
| 引用属性与动作参数缺少版本号 | 模型值使用 RecordPin；引用列表同样保留版本。引用对象、原生保存、动作执行和可选 null 有回归 |
| 文件路径 grep 返回空结果，glob 无法按目录模式匹配 | grep 支持文件并返回准确行号；glob 使用实际 glob 语法并计算所有遍历条目的预算；不完整扫描返回 truncated，不能把空的部分结果解释为无匹配 |
| 原文以数字字节数组传给模型，分页裁剪丢失导航 | 模型读取 UTF-8 文本，保留 pin、byte offset、next_offset、total_bytes；裁剪只缩短文本并同步游标，原始完整字节仍由 MMDB 保存 |
| 达到工具迭代上限却报告完成 | 无最终回答且仍请求工具时显式报错；保留已完成工具结果供续接，并让模型看到剩余轮次 |
| 实际图规划缺少必要字段，条件边语法与原生结构不一致 | 初始规划与重规划共享原生序列化示例；统一使用嵌套 `when.condition`，拒绝会改变分支语义的平铺形式 |
| 普通修订使旧 checkpoint 派生工具调用无法完成落盘 | 分离当前可用性 epoch 与历史载荷脱敏 epoch；修订后仍可保存并审计历史工具配对，当前恢复仍拒绝过期 checkpoint |
| 历史可读的过时来源绕过 checkpoint 重建入口 | 恢复和 anchor 选择使用 `validate_current`；必要时创建只包含恢复边界元数据的当前 anchor，同时保留历史来源以支持清除传播 |
| 验收驱动超时时未记录结果摘要 | Chat 驱动使用有界可配置墙钟，事件记录器缺少终止事件仍落盘失败摘要和历史；不将驱动异常计为任务通过 |

MMDB 对任意清除及历史事件撤回维护保守的载荷失效边界。缺失 marker 或旧 writer 只推进可用性 epoch 时，以当前 epoch 作为脱敏基线，避免旧摘要复活。这个处理不改变原始 RecordPin 身份或记录载荷格式。

## 复验方法

1. 为每组任务创建绝对路径测试根目录，按当前配置结构建立专用 `config.json`，设置 `workspaceRoot` 指向该目录的 `workspace`。Chat 与 General 路由分别指定待测模型；设置文件权限，不把认证内容放进模型工作区。
2. 从 [sources.json](acceptance/2026-09-09/sources.json) 的官方 URL 获取资料，记录原始字节和模型可见文本的摘要。网页转文本时保留行号语义，排除脚本与已删除段落。复用本次 CSV 时先核对摘要。
3. 运行真实研究、跨 session PMO、窗口续接和行情任务，保留 prompts、JSONL 原始事件、结果摘要及文件产物。复验脚本不内置任务答案；本次 prompts 位于[证据目录](acceptance/2026-09-09/prompts)。
4. 行情模型完成后，才从原始 CSV 运行独立数值验证。业务动作定义由模型提出，绑定由可信代码显式提供，再核对动作 ledger 与实际写入。
5. 运行三种重规划和模板实验。只有计划版本、执行 ledger 与实际产物一致才通过。
6. 正常关闭运行器后，用独立 MMDB 程序打开数据目录。生命周期验证复制该目录再执行修订、作用域和清除检查。原始数据库不用于破坏性验证。

在 MiuMiu 根目录编译、执行：

```sh
PROMPT_DIR=docs/acceptance/2026-09-09/prompts
cargo build --example context_acceptance --offline --locked
target/debug/examples/context_acceptance check-config "$TEST_ROOT/config.json"
target/debug/examples/context_acceptance chat "$TEST_ROOT" research "$PROMPT_DIR/research.txt"
target/debug/examples/context_acceptance chat "$TEST_ROOT" pmo-handoff "$PROMPT_DIR/pmo-delegate.txt"
target/debug/examples/context_acceptance chat "$TEST_ROOT" research "$PROMPT_DIR/continuity-1.txt" --compact
target/debug/examples/context_acceptance chat "$TEST_ROOT" research "$PROMPT_DIR/continuity-2.txt" --compact
target/debug/examples/context_acceptance chat "$TEST_ROOT" research "$PROMPT_DIR/continuity-3.txt" --compact
target/debug/examples/context_acceptance chat "$TEST_ROOT" research "$PROMPT_DIR/single-run-windows.txt" --compact-after-tool-turns 3 --timeout-seconds 600
target/debug/examples/context_acceptance chat "$TEST_ROOT" trading "$PROMPT_DIR/trading.txt"
target/debug/examples/context_acceptance graph-exercise "$TEST_ROOT" constraints
target/debug/examples/context_acceptance graph-exercise "$TEST_ROOT" evidence
target/debug/examples/context_acceptance graph-exercise "$TEST_ROOT" failure
target/debug/examples/context_acceptance template-exercise "$TEST_ROOT"
target/debug/examples/context_acceptance bind-action "$TEST_ROOT" binding.json
python3 examples/context_acceptance/verify_numeric.py originals/ecb-usd-eur-2025.csv "$TEST_ROOT/workspace/fx-analysis.json" numeric-verification.json
```

`$TEST_ROOT` 和 prompt/数据路径需要指向已准备的独立材料；例子不会复制个人配置。主 agent 委派还需专门配置 carrier 权限。`bind-action` 读取原生 `ActionBinding` JSON，绑定精确 action pin、工具名和显式参数来源；它不是模型可调用的注册入口。图验收使用实际计划器与执行器，受控任务干预实现在 [graph.rs](../examples/context_acceptance/graph.rs)。

在 MMDB 根目录关闭重开验证：

```sh
cargo run -p mmdb --example inspect_context_quality --offline --locked -- "$TEST_ROOT/state/context-v1" independent.json
cargo run -p mmdb --example verify_context_lifecycle --offline --locked -- "$TEST_ROOT/state/context-v1" business-pins.json lifecycle.json
```

`business-pins.json` 需要包含实际已完成动作对应的 target、dependency、relation、action、execution pins；参见本次[实例](acceptance/2026-09-09/business-pins.json)。验证器不创建替代的成功动作来代替真实执行记录。原生读取上限为 1000 session、100000 history event、1 GiB 载荷；副本验证另限制 10000 个目录条目。这些是验收驱动的防失控边界。

## 检查与已知限制

代码检查在基线导出的隔离目录上，只叠加本轮代码及验收工具。MiuMiu 基线忽略了 `Cargo.lock` 和已由 manifest 引用的 8 行可选 desktop 入口，验证时复制这两个现有输入并记录摘要；测试未开启 desktop 功能。这一基线打包情况没有在本轮改写。

| 检查 | 本次结果 |
| --- | --- |
| MiuMiu fmt、严格 all-targets Clippy、完整库与 CLI 测试 | 通过，593 项库测试及 17 项 CLI 测试，见 [checks/miumiu.json](acceptance/2026-09-09/checks/miumiu.json) |
| MMDB fmt、严格 workspace all-targets Clippy、完整 workspace 测试 | 通过；包含 189 项 MMDB 库测试、31 项 context 契约测试及其余 workspace 测试，见 [checks/mmdb.json](acceptance/2026-09-09/checks/mmdb.json) |
| Deep 复查 | Security、Architecture 与四个独立对抗角度完成；1 项高优先级、3 项中优先级问题已复现修正，修正后复查无剩余可操作发现 |
| 超时驱动实测 | 1 秒 read-only 任务如期返回失败，仍落盘 `ok=false`、超时原因、事件记录器状态和历史快照；未误报通过 |
| 工作树与发布状态 | 本轮代码和文档保留为未提交改动；未进行发布或外部业务操作 |

本次通过的范围是具体公开样本和记录的模型配置。Spark 在同一复杂研究任务中多次达到 10 轮上限，未交付报告；修正后系统明确保留错误，不再计作成功。另有 OpenRouter 路由返回 401、首次 PMO 隔离配置缺少委派权限、业务建模达到轮次上限后续接成功，以及 300 秒多窗口驱动超时；它们均未被计作独立成功样本。

用户原有个人配置包含当前 loader 拒绝的 `memory_extract` / `memory_judge` 路由键，本轮没有修改；使用应用时需按当前 `memory_dream` / `memory_lawyer` 结构重新配置并满足信任检查。实际研究成功模型与原默认 Spark 不同，不能据此宣称原有配置已经通过相同任务。

尚未建立多次采样成功率、延迟 SLO、召回准确率分布、token 节省或长期容量指标。窗口质量样本使用显式压缩请求，自动预算触发和极限 UTF-8 分页由确定性回归覆盖。上述结果可支持继续扩展真实任务集，不能外推为所有领域和模型的稳定质量保证。
