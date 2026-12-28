# P3 个人对齐端口与 Persona 研究交接

P3 交付可替换的事实展示端口和可复核的提议路径。审美、个性和风格如何持续对齐，留给独立研究。范围依据[蓝图第 8.2 节 Owner 批注](../research/2026-12-agent-foundation-architecture.md)，职责划分遵循[开发准则](../../CONTRIBUTING.md)。默认实现见 `src/memory/fact_card.rs`。

## 研究成果接在哪里

| 研究目标 | 实现与装配 | 可改变的内容 |
| --- | --- | --- |
| 在开场和会话中展示已获认可的事实 | 实现 `crates/miumiu-core/src/alignment.rs` 中的 `AlignmentProvider: Send + Sync`。在 `src/composition/application.rs` 将传给私有 `start_with_alignment` 的 `Arc<FactCard>` 换成新实现，经 `bindings` 进入 `Drivers.alignment`。 | 同步的 `card(&[CardFact], &CardScope)` 和 `delta(&[CardChange])` 均返回 `Vec<String>`。同一实现负责两种表述，保持身份与撤回语义一致。 |
| 从会话证据生成候选 | 在 `src/memory/distill.rs` 的 crate 内部实现 `MemoryDistiller::propose`，输入 `DistillInput`，返回候选变更或错误。`src/memory/upkeep.rs` 目前在 `MemoryUpkeep::new` 把路由器赋给 distiller，替换时需调整该构造点与 `src/composition/application.rs`。 | 提议内容和候选生成方式。保留宿主的窗口选择、验证、重试与提交。 |

这两个接入点都在编译期装配。展示端口不接收数据库、模型客户端或写入句柄。它返回自由文本，宿主能限制输入集合与输出尺寸，无法证明文字忠实，也无法隔离任意进程内 Rust 代码。新实现必须审查数据依赖，不得在渲染时访问旁路数据、推断权限或发起模型调用。第二实现示例见 `src/composition/application/tests/wire.rs`。

## 宿主保留的决定

1. **披露与范围。** `src/composition/application/session.rs` 仅对可信且获记忆授权的内置会话打开披露。`src/kernel/tree/children.rs` 关闭子会话披露。`src/kernel/memory.rs` 按类别和 ID 排序，仅传入可见、未遗忘的 Owner 等级 Personal、Feedback、Project 事实。Knowledge 即使确认也不上卡。`src/kernel/mod.rs` 在换绑定分叉时重算头与记忆可见起点，复制历史不自动扩大授权。
2. **稳定前缀与增量。** `OwnerCard::freeze` 保存基准游标及全部输入 ID，保守覆盖合并、略写和超限丢弃的行。`src/kernel/memory.rs` 按事实合并事件并读取同一快照中的最新值，只交给渲染器 `Upsert` 或仅含 ID 的 `Withdrawn`。`src/kernel/tree/memory.rs` 在下个 Owner 轮首轮生成前按可见性校验提交增量，已提交游标也覆盖因超限略去的变化。普通修改不重写缓存头。
3. **预算。** `crates/miumiu-core/src/alignment.rs` 统一加数据标记、折叠空白、按整行取舍，并为增量留出溢出提示。按 `crates/miumiu-core/src/budget.rs` 的 `message_bytes`，卡片、增量、recall、zoom 分别以 1,024、300、512、1,024 为预算输入，正文上限依次为 1,728、280、704、1,728 字节。这是保守换算，不能作为供应商实测用量。
4. **出处与升级。** `src/memory/distill.rs` 拒绝助手来源，仅 Knowledge 可引用允许蒸馏的工具。`crates/mmdb/src/store/memory.rs` 校验来源区间、修订和水位，调用 `crates/miumiu-core/src/alignment.rs` 的 `assign_tier`。纯 Owner 输入的蒸馏为 Observed，含工具证据或模型 remember 为 Inferred。只有 Owner 新增或改写产生 OwnerStated，按版本确认产生 OwnerConfirmed。确认可同时编辑并保留来源，普通改写清空当前引用但仍保留历史关联。
5. **读写能力。** `src/kernel/memory/model.rs` 的 `ModelMemory` 只暴露 recall、zoom、remember。读路径依项目、类别与证据过滤，未确认的工具证据不可召回。zoom 先脱敏再分页，remember 绑定运行中的当前 Owner 输入。确认、遗忘与清除走 `src/daemon/v2/memory.rs` 和 `src/daemon/v2/sessions.rs`。复核列表来自 `crates/mmdb/src/store/memory/index.rs`，按提交倒序分页。
6. **遗忘与清除。** `crates/mmdb/src/store/memory.rs` 将无正文事件与事实投影同批写入。Owner 单条遗忘为归一化文本设置带密钥的摘要栅栏，自动新增和改写都受限。批量清理提议不设永久栅栏。`crates/mmdb/src/store/purge.rs` 在任一历史来源被清除时硬删事实，整卡撤回以免组合行残留。代价是无关行也可能退出该卡。自然过期保留事实。独立会话已复制的历史不承诺追溯抹除。

## 领域知识保持独立

`src/ontology/mod.rs` 在启动后按授权发现外部 Streamable HTTP MCP 服务，代价是早开的会话可能没有这些工具。`src/ontology/tools.rs` 固定白名单、定义与版本检查，结果不可蒸馏，未发布草稿受明确授权约束。凭据留在 `src/ontology/transport.rs`，`src/agents/acp/session.rs` 不转发本体服务器。个人对齐不依赖该服务，跨服务没有共同事务。

## 下一轮研究的验收依据

先明确哪些信号可由 Owner 逐条核实、如何表达临时例外与相互矛盾的偏好、撤回后如何处理派生内容。若需要新的证据或持久状态，先补充来源、可见性、删除与预算契约。Reflect、每日摘要及任何风格算法均待研究决定。

- 换入第二个 provider，验证非法事实不可见、超长行受限、两种模型协议在修改与重开后保持冻结前缀。见 `src/composition/application/tests/wire.rs`、`crates/miumiu-core/src/alignment/tests.rs`。
- 用恶意工具输出、旧修订、来源过期与清除覆盖拒绝和撤回路径。见 `src/kernel/tests/memory/upkeep.rs`、`src/kernel/tests/memory.rs`。
- 保留 `src/kernel/memory/model.rs` 的正反编译用例和 `src/composition/application/tests/ontology.rs` 的握手阻塞场景，防止扩大模型权限或引入启动依赖。
