# 上下文与记忆

要跨会话保留一条约定，可直接写入记忆。要核实自动提议，先看来源，再确认当前版本。CLI 参数见 `src/transport/cli.rs`，桌面操作见 `desktop/src/components/MemoriesView.tsx`。

```sh
miumiu memory add --class feedback "评审时先列出可复现的问题"
miumiu memory review --json
miumiu memory show <ID>
miumiu memory confirm <ID> --expected-revision <版本>
```

确认时加 `--text "修订后的内容"` 可编辑后确认。遇到 409 应重新读取并核对。API 客户端用 `GET /v2/memory?review=true` 分页查询，向 `POST /v2/memory/{id}/confirm` 提交操作 ID、预期修订号及可选文本。见 `src/daemon/v2/memory.rs`、`src/daemon/v2/mod.rs`。

## 谁说的，在哪里生效

| 等级 | 产生方式 |
| --- | --- |
| OwnerStated | 你直接新增或改写 |
| OwnerConfirmed | 你确认了某一版提议 |
| Observed | 蒸馏仅引用你的输入 |
| Inferred | 蒸馏引用了工具结果，或模型调用了 `remember` |

分类为 Personal（个人）、Feedback（纠正与做法）、Project（项目约定）、Knowledge（知识）。作用域可以是全局或指定项目，Project 必须给 `--project <项目ID>`。分级与范围规则见 `crates/miumiu-core/src/alignment.rs`，写入校验见 `crates/mmdb/src/store/memory.rs`。

## 模型何时能看到

只有获授 `knowledge/memory` 且路由可信的内置会话可披露记忆。开场卡片只包含范围内、有效且由你写入或确认的非 Knowledge 事实。普通修改在下一轮你的输入触发时追加有界的 `Context(MemoryDelta)`，保持开场前缀稳定。见 `src/composition/application/session.rs`、`src/kernel/memory.rs`、`src/kernel/tree/memory.rs`。

- `recall` 按词检索可见事实，可限定类别。含工具证据的未确认提议不会被模型召回。
- `zoom` 按事实 ID 查看引用的原文，先脱敏再分页。来源过期时无法取回原文。
- `remember` 以当前轮你的输入为来源，只能新增 Inferred 提议。模型没有确认、遗忘或清除入口。

工具定义与读写边界见 `src/kernel/memory/model.rs`、`crates/mmdb/src/store/memory.rs`。后台蒸馏与历史窗口压缩分别由 `src/memory/upkeep.rs` 和 `src/kernel/compaction.rs` 处理。

## 遗忘、过期和清除有什么区别

- `memory forget <ID>` 让事实退出列表和召回，并阻止自动提议再次写入忽略大小写、折叠空白后相同的文本。改写成别的说法仍可能出现。`memory clear` 批量清理未确认提议，允许以后再提议。见 `crates/mmdb/src/store/memory.rs`。
- 会话自然过期保留事实，召回标出来源过期。主动清除会话时，只要事实曾引用该会话就整条删除，同时撤下引用它的整张卡片。其他会话里已经复制的历史条目仍可能包含原文。见 `crates/mmdb/src/store/purge.rs`、`src/kernel/memory/model.rs` 和 `src/kernel/history.rs`。
