# 会话与项目

在桌面端新建对话，在输入框发送消息。要继续已有会话，从侧边栏选择它。忙碌时可将下一条输入排队。见 `desktop/src/store.ts`、`src/rpc/sessions.rs`。

## 选择工作区

创建会话时，显式指定的工作区优先，其次是项目的工作区，最后使用应用默认值。项目 ID 还决定哪些项目记忆可见。项目的增删改见 `src/rpc/projects.rs`，工作区与提示组装见 `src/composition/application/session.rs`，记忆范围见 `crates/miumiu-core/src/alignment.rs`。

## 从历史分叉

在对话中找到已结束的轮次，选择分叉操作。新会话保留截至该轮末尾的历史，原会话仍可独立使用。核心按条目序号确定分叉位置。见 `desktop/src/components/MessageList.tsx`、`desktop/src/store.ts`、`src/kernel/history.rs` 和 `src/kernel/mod.rs`。

在普通会话中选择「无痕」，会从最近完成的轮次创建[无痕分支](context-and-memory.md#无痕对话)。还没有完成的轮次时，新分支从空历史开始。原会话的记忆设置保持不变。分支保留复制的历史供你查看，模型看不到复制来的记忆增量、记忆工具调用及其结果。普通消息中已写出的内容仍会随历史保留。见 `crates/miumiu-core/src/render.rs`。

无痕会话的分支始终保持无痕，切换模型、推理强度、权限模式或智能体也不能恢复记忆。要再次使用记忆，请回到原来的普通会话或新建独立会话。

## 撤回、停止与清除

可以撤回排队输入，也可以请求停止正在执行的轮次。已经发生的外部写入可能仍需在[收件箱](clients-and-daemon.md)核对。清除会话前须先预览再确认，操作会影响有来源关系的记忆，独立分叉保留已复制的历史。详见 `src/rpc/sessions.rs`、`src/kernel/tree/control.rs` 和 `crates/mmdb/src/store/purge.rs`。
