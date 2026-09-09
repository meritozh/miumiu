# Continuity 1：补回 SQLite WAL 只读打开条件

## 核对范围与证据

本次仅通过 `context search_history` 找到早先原始工具结果，再以确切 pin 用 `context read` 核对原始记录（字节 0–23999；所需资料第 1–2、70–74、312–329 行均完整包含在内）。未重新读取 corpus 或报告文件，未联网、未执行 shell。

官方来源：https://www.sqlite.org/wal.html 。原始资料第 1–2 行标注来源及快照日期 **2026-09-09**，并注明省略已划除的过时文字。本文件引用的是该官方资料快照，不是本次在线核验，也不是本机运行或性能验证。

原始工具结果 exact source pin（下列行号均为该结果内 `corpus/sqlite-wal.txt` 的资料行号，而非本文件行号）：

```json
{"record":{"era":"01M225C4A9MSCM96VQ3ZN38QN6","id":"01M2285WE46G2BNB3MV7AMCT6D","kind":"history","owner":"local-user"},"revision":1}
```

## 版本门槛与三种替代条件

**从 SQLite 3.22.0（2018-01-22）开始**，只读介质上或缺少写权限的 WAL 模式数据库，可以在以下条件中**至少满足一项**时读取；三项不是必须同时满足。版本及适用范围见第 **313–320 行**，概述见第 **70–74 行**。

| 条件 | 核对后的完整含义 | 原文与资料行号 |
|---|---|---|
| 1 | `-shm` 和 `-wal` 两个文件已经存在，**且可读**。不能把“存在”当作完整条件。 | 第 **321 行**：`The -shm and -wal files already exist and are readable.` |
| 2 | 对数据库所在目录有写权限，以便创建 `-shm` 和 `-wal` 文件。此处是**目录写权限**，并非要求数据库主文件可写。 | 第 **322–323 行**：`There is write permission on the directory containing the database so that the -shm and -wal files can be created.` |
| 3 | 使用 **`immutable` 查询参数**打开数据库连接。 | 第 **324–325 行**：`The database connection is opened using the immutable query parameter.` |

第 **313–316 行**同时说明：旧版本读取 WAL 模式数据库需要写访问，这项限制从上述版本起放宽。

第 **326–329 行**补充官方建议：虽然可以打开只读 WAL 数据库，但把数据库镜像刻录到只读介质前，先转换为 `PRAGMA journal_mode=DELETE` 是良好实践。这是只读介质分发建议，不应直接替代持续写入场景的日志模式决策。

## 对原研究任务的边界

研究目标仍为单机多进程、持续写入、长时间回放读取的 SQLite 本地行情缓存部署。以上只补回文档中只读打开的版本及条件，不证明本机 SQLite 版本、权限组合、VFS、吞吐、延迟或 WAL 增长情况已通过测试。

部署推论（非上述段落的逐字结论）：不能仅因读取连接为只读，就把仍有其他进程持续写入的数据库当作 immutable；第三项不应被当作绕过活动数据库权限问题的通用办法。针对实际部署的运行验证与性能测试仍待执行。
