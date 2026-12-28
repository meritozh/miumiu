# 工具与扩展

`agents.defaultProfile` 选择授权集合。省略 agents 时采用 standard 第 4 版。宿主还会按工作区、模式与运行环境筛选工具。见 `crates/miumiu-core/src/profiles.rs`、`src/tools/host.rs` 与 `src/composition/tools.rs`。

- **技能**由宿主从配置的目录加载。只有能限制进程权限时才注册脚本工具。用 `miumiu skills --help` 查看管理命令。见 `src/composition/host.rs`、`src/composition/tools.rs`、`src/transport/cli.rs`。
- **通用 MCP** 支持子进程和 Streamable HTTP。导入工具按非幂等写操作处理，结果不参与记忆蒸馏。见 `src/mcp/client.rs`、`src/mcp/bridge.rs`。
- **委派**通过 `delegate` 创建子会话，可指定任务、执行配置和更窄的权限。子会话受父级预算与授权约束。见 `src/kernel/tree/children.rs`、`crates/miumiu-core/src/decide.rs`。
- **个人记忆**的三个工具及复核流程见[记忆指南](context-and-memory.md)和 `src/kernel/memory/model.rs`。

## 可选的领域知识服务

使用独立的 `ontology serve` 时，在配置中增加以下节，令牌文件使用绝对路径、权限 0600。仅回环地址允许 HTTP，远程使用 HTTPS。见 `crates/plugin-config/src/config.rs` 和 `src/ontology/transport.rs`。

```json
{"ontology":{"url":"http://127.0.0.1:8080/mcp","tokenFile":"/absolute/path/to/token","drafts":false}}
```

需有 `knowledge/ontology` 授权。服务在内核启动后后台发现，新工具只进入随后打开的会话。缺席时仍可聊天。规划模式隐藏这些工具。搜索限定已发布内容，跨页读取资产需核对版本。创建草稿还需启用 drafts、服务提供相应工具并取得明确授权。见 `src/ontology/mod.rs`、`src/ontology/tools.rs`、`src/composition/application/tests/ontology.rs`。
