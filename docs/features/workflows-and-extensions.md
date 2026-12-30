# 工具与扩展

`agents.defaultProfile` 选择授权集合。省略 agents 时采用 standard 第 4 版。宿主还会按工作区、模式与运行环境筛选工具。见 `crates/miumiu-core/src/profiles.rs`、`src/tools/host.rs` 与 `src/composition/tools.rs`。

- **技能**由宿主从配置的目录加载。只有能限制进程权限时才注册脚本工具。见 `src/composition/host.rs`、`src/composition/tools.rs`。
- **通用 MCP** 支持子进程和 Streamable HTTP。导入工具按非幂等写操作处理，结果不参与记忆蒸馏。见 `src/mcp/client.rs`、`src/mcp/bridge.rs`。
- **委派**通过 `delegate` 创建子会话，可指定任务、执行配置和更窄的权限。子会话受父级预算与授权约束。见 `src/kernel/tree/children.rs`、`crates/miumiu-core/src/decide.rs`。
- **个人记忆**的三个工具及复核流程见[记忆指南](context-and-memory.md)和 `src/kernel/memory/model.rs`。

## 在检查器查看会话能力

打开会话后，在检查器的「运行活动」下方查看「会话能力」。这里显示智能体、会话创建时的授权配置及修订号、权限上限和当前模式。读取记忆与从对话中学习分别显示，无痕会话两项都关闭。视图只读，打开检查器、切换会话、回合结束或成功切换模式时刷新，也可手动刷新。

内置智能体可展开详情，查看冻结授权、核心工具、技能说明和目录收录情况、脚本、被拒绝的技能、MCP 服务及本体工具。服务已连接并不保证会话能调用其中的每个工具。

| 状态 | 含义 |
| --- | --- |
| `Ungranted` | 会话没有获得对应功能的授权。 |
| `HiddenByMode` | 会话的规划模式上限隐藏了该工具。 |
| `RefusedByMode` | 工具已在会话中冻结，当前模式拒绝调用。 |
| `Unavailable` | 当前宿主无法提供该工具。 |
| `NextSession` | 宿主新增了工具，当前会话没有冻结该定义。 |
| `Changed` | 当前工具定义与会话冻结的定义不同。 |

当授权配置的标识或修订号变化，或工具处于 `NextSession`、`Changed` 时，检查器提示创建分支或新建对话。刷新只更新显示，无法改写已冻结的会话。

外部 ACP 智能体自行运行工具、技能和 MCP 服务。MiuMiu 不定义也不转发这些能力，因此检查器仅展示外部配置状态、冻结授权、模式和记忆状态，省略内置工具清单。

## 可选的领域知识服务

使用独立的 `ontology serve` 时，在配置中增加以下节，令牌文件使用绝对路径、权限 0600。仅回环地址允许 HTTP，远程使用 HTTPS。见 `crates/plugin-config/src/config.rs` 和 `src/ontology/transport.rs`。

```json
{"ontology":{"url":"http://127.0.0.1:8080/mcp","tokenFile":"/absolute/path/to/token","drafts":false}}
```

需有 `knowledge/ontology` 授权。服务在内核启动后后台发现，新工具只进入随后打开的会话。缺席时仍可聊天。规划模式隐藏这些工具。搜索限定已发布内容，跨页读取资产需核对版本。创建草稿还需启用 drafts、服务提供相应工具并取得明确授权。见 `src/ontology/mod.rs`、`src/ontology/tools.rs`、`src/composition/application/tests/ontology.rs`。

## 通过通用 MCP 接入浏览器

MiuMiu 不内置无沙箱插件，也不在核心里直接驱动浏览器。需要浏览器操作时，通过通用 MCP（stdio 或 Streamable HTTP）接入外部浏览器服务（如 Playwright MCP）。通用 MCP 导入的工具一律按非幂等写操作处理，结果不参与记忆蒸馏（见 `src/mcp/bridge.rs`）。

接入或将来扩展浏览器能力时，必须遵守以下三条原则：

1. **隔离配置**：智能体只在独立的浏览器配置目录或隔离标签组中操作，默认不接触 Owner 的常用标签页、登录态与 Cookie。
2. **动作分型**：读取页面、表单输入、表单提交、文件下载与执行任意脚本分开建模，各自对应不同的影响边界与审批要求。
3. **提交不重发且内容不可信**：触发外部提交后若丢失应答，应进入人工核对，绝不在另一标签页或重试中重复提交；页面返回内容一律视为不可信证据，不自动进入长期记忆。
