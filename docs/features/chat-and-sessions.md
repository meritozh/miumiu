# 会话与项目

在桌面端新建对话，在输入框发送消息。要继续已有会话，从侧边栏选择它。忙碌时可将下一条输入排队。见 `desktop/src/store.ts`、`src/rpc/sessions.rs`。

## 搜索会话

在侧边栏输入关键词即可搜索本机会话，最多显示 20 条结果。打开结果会保留搜索词，清空后恢复原来的分组。标题完整命中所有词的会话排在前面，正文命中时显示摘录。若提示可能还有其他结果，可补充更具体的词缩小范围。

搜索范围包括标题和你（Owner）直接输入的文字、问题答复与拒绝理由。每条记录最多索引前 16 KiB，助手回复、工具输出和附件不参与搜索。无痕会话也可在本机搜到。会话过期后只能搜标题，清除会话会删除它的全部索引项，独立分叉保留自己的索引。

搜索不区分大小写。连续汉字按单字和相邻双字（CJK）切分。多个词须在同一会话内全部命中（AND），末尾的非汉字单词可按前缀匹配，例如输入 `部署 dep` 可以找到含有“部署 deploy”的会话。见 `crates/mmdb/src/lexical.rs` 和 `crates/mmdb/src/store/search.rs`。

## 选择工作区

创建会话时，显式指定的工作区优先，其次是项目的工作区，最后使用应用默认值。项目 ID 还决定哪些项目记忆可见。项目的增删改见 `src/rpc/projects.rs`，工作区与提示组装见 `src/composition/application/session.rs`，记忆范围见 `crates/miumiu-core/src/alignment.rs`。

## 从历史分叉

在对话中找到已结束的轮次，选择分叉操作。新会话保留截至该轮末尾的历史，原会话仍可独立使用。核心按条目序号确定分叉位置。见 `desktop/src/components/MessageList.tsx`、`desktop/src/store.ts`、`src/kernel/history.rs` 和 `src/kernel/mod.rs`。

在普通会话中选择「无痕」，会从最近完成的轮次创建[无痕分支](context-and-memory.md#无痕对话)。还没有完成的轮次时，新分支从空历史开始。原会话的记忆设置保持不变。分支保留复制的历史供你查看，模型看不到复制来的记忆增量、记忆工具调用及其结果。普通消息中已写出的内容仍会随历史保留。见 `crates/miumiu-core/src/render.rs`。

无痕会话的分支始终保持无痕，切换模型、推理强度、权限模式或智能体也不能恢复记忆。要再次使用记忆，请回到原来的普通会话或新建独立会话。

## 撤回、停止与清除

可以撤回排队输入，也可以请求停止正在执行的轮次。已经发生的外部写入可能仍需在[收件箱](clients-and-daemon.md)核对。清除会话前须先预览再确认，操作会影响有来源关系的记忆，独立分叉保留已复制的历史。详见 `src/rpc/sessions.rs`、`src/kernel/tree/control.rs` 和 `crates/mmdb/src/store/purge.rs`。
