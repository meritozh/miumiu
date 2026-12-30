# 上下文与记忆

要跨会话保留一条约定，可直接写入记忆。要核实自动提议，先看来源，再确认当前版本。在桌面端的记忆面板中，可编辑提议后再确认。遇到版本冲突时，重新读取并核对当前内容。操作会携带操作 ID、预期修订号及可选文本。见 `desktop/src/components/MemoriesView.tsx`、`src/rpc/memory.rs`。

## 无痕对话

当前配置授予 `knowledge/memory` 时，输入框旁会显示记忆按钮。尚未创建会话时，可以在「使用记忆」和「无痕」之间切换。已有普通会话切换到「无痕」会创建[新分支](chat-and-sessions.md#从历史分叉)。输入框和侧栏会标记无痕会话。

**无痕对话仍会保存聊天记录。** 对话中的消息仍会发给所选模型或智能体。无痕会话不参与记忆蒸馏，也不会按 `memory.decayAfterDays` 自动过期。需要删除记录时，请主动清除会话。

读取和学习共用 `knowledge/memory` 授权。`SessionMemory::Profile` 沿用当前配置，`Off` 只移除这项授权。会话头冻结该结果，重启后仍然生效。无痕会话没有开场记忆卡片、记忆增量或记忆工具提示，模型也无法调用 `recall`、`zoom`、`remember`。后续分支和委派的子会话继承限制，不能重新开启记忆。见 `crates/miumiu-core/src/profiles.rs`、`src/composition/application/session.rs`、`src/kernel/mod.rs` 和 `src/kernel/tree/children.rs`。

外部 ACP 智能体始终收不到个人记忆卡片。普通 ACP 根会话拥有记忆授权时，已完成轮次中的用户输入仍可由可信的蒸馏模型提炼为记忆。无痕模式会排除整个会话。是否默认排除所有外部根会话、是否支持「只读记忆但不学习」，留待[研究报告中的 Q8](../research/2026-12-alma-prior-art.md) 决定。见 `src/memory/upkeep.rs`、`src/memory/window.rs` 和 `src/memory/distill.rs`。

## 谁说的，在哪里生效

| 等级 | 产生方式 |
| --- | --- |
| OwnerStated | 你直接新增或改写 |
| OwnerConfirmed | 你确认了某一版提议 |
| Observed | 蒸馏仅引用你的输入 |
| Inferred | 合并提议、引用工具结果的蒸馏提议，或模型通过 `remember` 新增的提议 |

后台蒸馏要求模型用你的主要语言撰写记忆提议，并按当前时区换算来源消息时间，将“明天”等相对时间写作明确日期（见 `src/memory/distill.rs`）。

分类为 Personal（个人）、Feedback（纠正与做法）、Project（项目约定）、Knowledge（知识）。作用域可以是全局或指定项目，Project 必须选择项目。分级与范围规则见 `crates/miumiu-core/src/alignment.rs`，写入校验见 `crates/mmdb/src/store/memory.rs`。

## 自动提议如何去重

在同一分类和作用域内，系统将文本转为小写、去掉首尾空白并把连续空白折叠为一个空格，再与有效记忆比对完整语句。比对范围包括你写入或确认的事实、待审核提议，以及本轮已经写入的变更。重复提议会被跳过，原有证据、等级和修订号保持不变。措辞不同但意思相近的语句仍可能分别出现。合并提议比对时排除它要替换的成员。见 `crates/mmdb/src/store/memory/index.rs` 和 `crates/mmdb/src/store/memory.rs`。

## 如何审核与撤销合并

后台蒸馏可以建议改写一条你写入或确认的事实，也可以建议合并同一分类和作用域的多条记忆。系统始终将建议作为新的 Inferred 提议放入待审核列表，保留原有事实。点击「来源」查看「将替换」下的成员当前文本。成员自提议以来有变化时，会显示「提议后已变更」。

确认时，系统在同一事务中核对提议的修订号和每个成员的有效状态、修订号。只要有一项不符，整次确认就会失败，桌面端会刷新列表。确认成功后，新记忆成为 OwnerConfirmed，原成员以 `Superseded` 归档，退出列表与召回。

在已合并的记忆上点击「撤销合并」（Undo merge），系统会核对当前修订号，以 `Unmerged` 归档合并结果，并恢复仍由它替换的成员。撤销后，系统会阻止针对同一组成员及其恢复后版本的自动合并提议，即使调整顺序或改写措辞也一样。成员再被编辑后，新的版本组合可以重新提议。见 `crates/mmdb/src/store/memory/merge.rs`。

## 模型何时能看到

只有获授 `knowledge/memory` 且路由可信的内置会话可披露记忆。开场卡片只包含范围内、有效且由你写入或确认的非 Knowledge 事实。普通修改在下一轮你的输入触发时追加有界的 `Context(MemoryDelta)`，保持开场前缀稳定。见 `src/composition/application/session.rs`、`src/kernel/memory.rs`、`src/kernel/tree/memory.rs`。

- `recall` 按词检索可见事实，可限定类别。含工具证据的未确认提议不会被模型召回。
- `zoom` 按事实 ID 查看引用的原文，先脱敏再分页。来源过期时无法取回原文。
- `remember` 以当前轮你的输入为来源，只能新增 Inferred 提议。模型没有确认、遗忘或清除入口。

工具定义与读写边界见 `src/kernel/memory/model.rs`、`crates/mmdb/src/store/memory.rs`。后台蒸馏与历史窗口压缩分别由 `src/memory/upkeep.rs` 和 `src/kernel/compaction.rs` 处理。

## 遗忘、过期和清除有什么区别

`Superseded` 和 `Unmerged` 属于软归档，保留记录。主动清除会话（`purge`）会物理删除清除范围内的记忆。如果清除了仍生效的合并结果，系统只恢复仍由它替换且未被清除的成员。先前已单独遗忘的合并结果不会触发恢复。

- 遗忘 让事实退出列表和召回，并阻止自动提议再次写入忽略大小写、折叠空白后相同的文本。改写成别的说法仍可能出现。批量清理未确认提议，允许以后再提议。见 `crates/mmdb/src/store/memory.rs`。
- 会话自然过期保留事实，召回标出来源过期。主动清除会话时，只要事实曾引用该会话就整条删除，同时撤下引用它的整张卡片。其他会话里已经复制的历史条目仍可能包含原文。见 `crates/mmdb/src/store/purge.rs`、`src/kernel/memory/model.rs` 和 `src/kernel/history.rs`。
