# 内核与单库提交

会话树负责命令排序，Committer 负责串行写入，MMDB 负责事务原子性。数据库位于数据根的 `state-v2/mmdb-v10`。`ReadView` 固定跨分区快照。路径、独占租约与格式拒绝逻辑见 `crates/plugin-config/src/paths.rs`、`crates/mmdb/src/store/mod.rs` 和 `src/composition/reset.rs`。

## 一次提交

1. `src/kernel/tree.rs` 从邮箱接收输入、审批、取消和驱动观察。`crates/miumiu-core/src/decide.rs` 按当前视图决定拒绝或产生 `ChangeSet`。
2. `src/kernel/committer.rs` 把会话批次、设置、记忆和清除请求排到同一个写循环。`crates/mmdb/src/store/commit.rs` 的 `commit_tree` 在同一事务中顺序应用父子变更，任一校验失败时连同游标预留一起回滚。
3. 成功后发布变更通知。订阅者依游标读取已提交的页，实时草稿单独传输。写入发生 I/O 错误时不能凭丢失的应答推断回滚。见 `src/kernel/committer.rs`、`src/kernel/watch.rs`、`crates/mmdb/src/store/commit.rs`。

## 重启与历史

内核启动时按根会话归组未完成记录，在私有视图上执行恢复决定，再按树提交。进程内的许可和等待者不会复活。无法判断结果的操作保留核对路径。见 `src/kernel/recovery.rs`、`crates/miumiu-core/src/restart.rs`、`src/kernel/tree/control.rs`。

分叉只能复制完整且已结算的轮次。普通分叉继承原头绑定，带新选项的分叉重建头和缓存世代。清除用预览摘要约束确认范围，过期则检查会话版本。见 `src/kernel/history.rs`、`src/kernel/mod.rs`。

## 记忆与删除

`crates/mmdb/src/store/memory.rs` 在同一事务更新当前事实、来源、索引和无正文事件。`crates/mmdb/src/store/memory/index.rs` 按类别和范围组织检索，复核页按提交顺序倒排。`src/kernel/memory.rs` 在同一快照读取事件和当前事实，向[对齐端口](../plans/2026-12-p3-alignment-port.md)提供筛选后的输入。

MMDB v10 的 `session_terms` 分区保存标题与 Owner 正文的倒排索引，以及按会话删除词项所需的正向索引。每份日志独立维护词项，追加、改名和分叉复制与原记录同事务提交。过期移除正文词项，清除同时移除标题词项。查询在固定快照内按日志匹配，再按根会话去重，只为返回的正文命中读取摘录。见 `crates/mmdb/src/store/search.rs`。

`crates/mmdb/src/store/purge.rs` 区分过期与清除。过期保留事实，清除追溯任一历史来源，删除关联事实并撤回相关会话头的整张卡片。`src/kernel/builtin.rs` 与 `src/kernel/tree/memory.rs` 检查可见性变化，防止继续按旧快照派发。
