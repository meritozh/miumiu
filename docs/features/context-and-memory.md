# 持久上下文与证据记忆

MiuMiu 通过内嵌的 MMDB 同时提供面向会话连续性的**持久上下文**与面向可审计知识管理的**证据记忆**。所有记录带有显式版本号与来源引用（`RecordPin`）。

## 持久上下文与会话连续性

- **全量原文留痕**：所有 Bundle 都会持久化用户原文、助手消息、工具调用与工具结果；工具调用与结果先落盘，再向模型提供受限视图。
- **跨会话知识召回**：启用 `knowledge/memory` 后，模型可使用 `context` 工具保存带来源与推断身份的观察、决定、约束与产物引用，并在跨会话中召回同一用户范围内的知识。
- **召回预算与无损展开**：MMDB 在统一的权限感知词项索引中检索候选，再沿显式语义关系展开对象。普通聊天召回前缀（含指令与 JSON 信封）上限 `8 KiB`；较大记录返回短摘录与精确引用，模型和客户端可按字节分页读取完整原文。
- **工作上下文（Working Context）**：每次 `Run` 保留最多 8 个工作上下文修订，记录输入、授权目标、来源、检查点、近期事件引用及非对称话题窗口的 token 差值遥测。普通聊天可通过 `GET /v1/sessions/{session}/runs/{run}/working-context` 查看；开启 `shadowPlannerEnabled` 时仅对比候选规划与实际请求而不替换模型输入。
- **交互入口**：
  - CLI：`miumiu context history <session>`、`miumiu context topics <session>`、`miumiu context source <session> <sequence> --offset 0 --limit 8192`。
  - 终端会话命令（`miumiu chat`）：`/topics`、`/topic <id|auto>`、`/reply <item_id>`、`/quit`。查看历史与原文用上面的 `miumiu context` 子命令。

## 证据记忆模型

证据记忆采用四层权威模型，所有可变记录均带显式版本号，修改操作必须提供 `--expected-revision` 并拒绝并发冲突：

1. **Exact Evidence**：对观察事实的权威记录（用户原话、修正、工具观察、动作结果、导入来源、不可变产物快照与段落等）。记录头与审计事件不含可擦除正文，正文存放于独立 payload 记录。
2. **Claims & Entities**：由 Evidence ID 支撑的可修订解释。Claim 涵盖 `user_profile`、`user_preference`、`user_note`、`external_fact`、`workspace_fact`、`artifact_content`、`system_fact`、`assistant_commitment` 等领域。
3. **Semantic Relations**：采用封闭词表（`Supports`、`Contradicts`、`Supersedes`、`About`、`RefersTo`、`DerivedFrom`、`CanonicalizesTo`）的有来源类型化断言。
4. **Derived Records**：召回排序、召回案例、Dream 提案与 Lawyer 审查结论，不能改写原始 Evidence。

所有面向用户的记录引用均带类型前缀：

```text
evidence:<ulid>            claim:<ulid>               entity:<ulid>
relation:<ulid>            proposal:<ulid>            review:<ulid>
artifact-collection:<ulid> artifact-snapshot:<ulid>   artifact-passage:<ulid>
```

## Dream / Lawyer 提案与产物知识

- **提案裁决**：Dream 后台 worker 基于 Evidence 生成记忆变更提案；Lawyer 审查固定版本的提案；只有运维人员显式 `accept` 或 `reject` 才会生效，记录或审查版本变更会阻止过期裁决。持久化 outbox 记录各阶段检查点并支持死信重试。工具参数与结果仅在声明了有界、版本化的 `MemoryExposureContract` 时才会暴露给记忆 worker。
- **产物知识（Artifact Knowledge）**：导入资料沿独立溯源链组织：
  `ArtifactCollection -> immutable ArtifactSnapshot -> ArtifactPassage -> Evidence`
  - 宿主机读取显式指定的本地文件，MMDB 本身不打开文件路径或 URL。
  - `ArtifactSnapshot` 将精确字节写入独立可擦除 blob，元数据检查、撤回与清除不物化或重算 blob。
  - `ArtifactPassage` 按严格递增唯一 `ordinal` 的 snake_case JSON 数组批量导入，支持半开区间 `byte_range`、`page_range`、`time_range_ms`。
  - 产物召回限定在所属 Collection 范围内；导出快照或原文时流式校验长度与 BLAKE3 摘要，并拒绝覆盖已有文件。

## 撤回（Retract）、清除（Purge）与重置（Reset）

| 操作 | 语义 |
| --- | --- |
| **Retract** | 在预期版本上停用记录及其活跃依赖闭包，不再参与召回，但保留正文与结构审计历史。 |
| **Purge** | 两阶段（`preview` + `confirm` 令牌）清除单条记录及其依赖闭包的 payload 并撤销源码 pin，保留无正文的结构审计记录（底层 LSM 写入 tombstone）。 |
| **Reset** | 离线命令 `miumiu memory reset`（要求 daemon 已停止）：经预览与完整摘要确认后，将旧 `state-v2/content-v2` 移入同级隔离目录并新建新 era，保留 `state-v2/runtime-context-v1` 运行时身份并失效旧内容投影。 |

## 运维 CLI

常规记忆命令通过 daemon 的 `POST /memory/operator`（及原始字节流上传/下载路由）执行，必要时自动连接 daemon：

```text
miumiu memory search <query> [--limit <n>] [--json]
miumiu memory remember --operation-id <ulid> --domain <profile|preference|note> <evidence-text> [--proposition <text>]
miumiu memory inspect <typed-id> [--revision <n>]
miumiu memory correct --operation-id <ulid> claim:<ulid> --expected-revision <n> <correction-text> --proposition <text>
miumiu memory retract <typed-id> --expected-revision <n>
miumiu memory purge preview <typed-id>
miumiu memory purge confirm <preview-token>
miumiu memory proposals list [--queue <all|pending-review|awaiting-adjudication>]
miumiu memory proposals accept|reject --operation-id <ulid> proposal:<ulid> --proposal-revision <n> --review review:<ulid> --review-revision <n>
miumiu memory feedback --operation-id <ulid> --case-id <ulid> --case-revision <n> --kind <kind> [--candidate <typed-id> --candidate-revision <n>]
miumiu memory jobs list|dead|retry|discard ...
miumiu memory artifacts collection-create|snapshot-import|passages-import|search|snapshot-export ...
miumiu memory source-export evidence:<ulid> --output <new-path>
miumiu memory reset
```
