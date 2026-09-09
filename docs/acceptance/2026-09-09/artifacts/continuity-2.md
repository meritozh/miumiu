# Continuity 2：全程同一快照约束的显式续接

## 原目标、范围与产物

原目标仍是研究单机多进程、持续写入、长时间回放的 SQLite 本地行情缓存部署，涵盖并发、网络目录、checkpoint、WAL备份边界与修复要求，区分官方资料事实、设计建议、待本机验证判断。本轮仅为公开资料 PMO 隔离验收案例，不代表任何实际产品决策。未重读 corpus 或任何报告文件，未联网、部署或压测。

context 恢复的历史产物：
- `research-report.md`：原研究备忘录，历史路径 `/private/tmp/miumiu-public-quality-20260909-ew2dgi9a/workspace/research-report.md`。
- `release-plan.md`：PMO 六关卡候选计划，同一旧工作区；所有执行关卡仍待执行。
- `continuity-1.md`：只读 WAL 条件补回，历史路径 `/private/tmp/miumiu-public-continuity-fixed-20260909-j8m9alv5/workspace/continuity-1.md`。

上述状态来自 context 备忘录及历史回执，不是本轮重新检查文件正文或当前文件存在性；单独的 write 回执 `ok:true` 不能证明路径或内容。

## 新约束及替代关系

**本轮用户明确规定：一次回放全程同一快照，历史数据允许更正。** 这是案例输入，不是 SQLite 官方结论，也不是本机实验结果。

原研究交接 r1 与 PMO r1 都把“全程快照/历史可变性”列为待决项。现在仅在此案例中，由用户约束取代该开放状态；旧版本保留，不将历史改写成当时就已确定。原有“分段会换快照、固定业务上界在历史可变时不足”警告继续成立。

### 建议变化（设计推论）

1. **排除**按时间区间分段并结束/重开读事务作为同一快照的等价实现。历史更正即便落在固定时间上界以内，也可能在新事务中变得可见。
2. **保留候选**：在同一个读事务中分页读取。分页本身不要求换事务，但也不会释放该长快照对活动库的影响。
3. 读空窗不能靠在同一次回放中透明重开事务实现；应限制在回放之间，并协调所有读者。长快照仍可能阻碍 checkpoint 进度及 WAL 复用，单写队列或独立读连接不解决该语义风险。
4. 优先论证冻结的一致性历史副本以隔离活动库，但它仍非已批准方案：获取一致性、快照切点、冻结生命周期、恢复完整性都待文档补审及验证。不能把依次热拷主库/WAL 当成一致性证明。

官方依据：WAL 的读者 end mark 在事务内保持不变（`corpus/sqlite-wal.txt:124–131`），长读可阻碍 checkpoint，复用需要满足读者及回写条件（同资料 `151–168`）；WAL snapshot isolation 与结束旧读事务后才可看到新提交（`corpus/sqlite-isolation.txt:95–113`）。官方 URL 分别为 https://www.sqlite.org/wal.html 和 https://www.sqlite.org/isolation.html 。均是2026-09-09资料快照的原始历史工具结果，非当前环境验证。

## 未决项与 PMO 影响

全程快照和历史可变性在案例内已确定，但并不意味着 G0 已签字或其他关卡完成。仍需确定吞吐/尾延迟、最长回放、磁盘预算与水位策略、RPO/RTO、同步取舍、角色期限与放行人。

沿用历史候选链：G0语义及数值验收 → G1运行库修复审计 → G2连接/checkpoint/备份SOP与文档补审 → G3隔离恢复演练 → G4长读/多进程/性能验证 → G5人工放行。G2应增加同次回放事务生命周期及快照身份规则；G4应增加“回放期间更正历史行、跨分页一致性、checkpoint受阻及WAL容量耗尽策略”的测试设计。以上均未执行。历史修复门槛、网络目录限制、备份风险不被新约束撤销。

## 原先只读条件的来源

来自原始 WAL 工具结果 W，而非交接推测或本机验证。SQLite **3.22.0（2018-01-22）**起，只读 WAL 可在以下任一条件下打开：
- `-shm`、`-wal` 已存在且可读（第321行）；
- 数据库所在目录有写权限以创建这两个文件（第322–323行）；
- 连接使用 `immutable` 查询参数（第324–325行）。

版本及适用范围见第70–74、313–320行；第326–329行建议分发到只读介质前转为 DELETE。只读连接不等于活动数据库不变；第三条件不授权把允许更正且持续写入的活动库标为 immutable（设计边界推论）。

## 精确来源与版本审计

以下均使用 `owner=local-user, era=01M225C4A9MSCM96VQ3ZN38QN6`，表中 revision 为确切版本，非隐含 latest。

|标识|kind / id|revision|用途|
|---|---|---:|---|
|U|history / 01M22AP2CQ37NP278G23SNDJRA|1|本轮原始用户约束，已context read核对|
|W|history / 01M2285WE46G2BNB3MV7AMCT6D|1|原始WAL资料与行号|
|I|history / 01M2285WXAYMHZJ4TTHTZE62W3|1|原始Isolation资料与行号|
|研究旧备忘录|object / 01M228A7P4NQBR1JC2QY5AQB4J|1|保留旧状态全文，可按旧pin访问|
|研究新备忘录|object / 01M228A7P4NQBR1JC2QY5AQB4J|2|context revise已成功；显式替代案例语义开放项|
|PMO旧备忘录|object / 01M228Z82SBQCQ1PHSPFJT8CCZ|1|历史release-plan及六关卡结论|
|只读补充笔记|object / 01M22AKJ2BTM0VYJ4P0BS08MST|1|continuity-1历史产物状态及W来源|

研究备忘录 r2 的 sources 只使用独立原始 U/W/I，没有使用被修改的备忘录或读取它的工具结果作为修订证据；信息分类为 inference，区分用户输入、资料结论、设计推论。成功回执为 history / 01M22AV26GBPCDG1VXXEX67PDJ @1。

另一次对 PMO 备忘录的 revise 尝试返回 `invalid context input: revision sources must be available and cannot depend on the revised record`，outcome 为 `effect_unknown`（history / 01M22AV29R9QBA6W25G6DTC3F4 @1）。不将该尝试声称为成功，已按 exact revision 2 inspect 对账，返回 not_found，未发现 PMO r2；没有盲目重试。PMO的新建议以本文件及已成功的研究 r2 为准；旧 release-plan 文件未修改。
