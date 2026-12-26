# 客户端与本地服务

MiuMiu 以单个本地 daemon 作为每个数据根目录的唯一所有权进程，原生 macOS 桌面端与 CLI 均作为受认证客户端连接该 daemon。

## 本地 Daemon 与配置

- **服务管理**：
  - `miumiu service start|status|stop`、`miumiu config`、`miumiu reset` 为引导或离线命令，在 daemon 外执行。
  - 升级后存储格式不再匹配时，daemon 拒绝启动，`miumiu service start` 与需要 daemon 的命令都会给出原因并提示运行 `miumiu reset`。`miumiu reset`（要求 daemon 已停止）把整个 `state-v2/`（会话、运行、Work 与 context 记录）移到 `retired/` 下，下次启动从空状态开始；配置、skills 与工作区保留，旧状态不删除，由你自行清理。文件工具同样拒绝读写 `retired/`。
  - 其余聊天、上下文、记忆、工作、Harness、工作流、MCP、Skills、模型清单与日志操作均经由运行中的 daemon 执行。
- **首次引导与热重载**：
  - 未配置模型凭据或 agent profile 时，daemon 先提供 `/v1/setup/status`、`/v1/setup` 与 `/v1/setup/skip`（写入空 `llm.routing: {}` 以便先进入工作区）。校验通过后在同一已绑定监听套接字上直接切换至生产服务。
  - 通过 `POST /v1/settings` 更新供应商凭据、端点、外观、界面语言或模型路由时，配置校验落盘并即时热重载 live `LlmRegistry`，无需重启 daemon；修改全局 `workspaceRoot` 需重启 daemon（`miumiu service stop` 后 `miumiu service start`）。
- **核心配置（`~/.miumiu/config.json`）**：

```json
{
  "llm": {
    "providers": {
      "openai": { "apiKey": "sk-..." }
    },
    "routing": {
      "chat": { "provider": "openai", "model": "..." },
      "general": { "provider": "openai", "model": "..." }
    }
  },
  "agents": {
    "defaultProfile": "standard",
    "profiles": {
      "standard": {
        "id": "standard",
        "revision": 2,
        "features": [
          { "feature": "workspace/read" },
          { "feature": "workspace/write" },
          { "feature": "process/shell" },
          { "feature": "network/web" },
          { "feature": "knowledge/memory" },
          { "feature": "extension/skills" },
          { "feature": "extension/mcp" },
          { "feature": "orchestration/delegate" },
          { "feature": "orchestration/work-graph" },
          { "feature": "orchestration/work" }
        ]
      }
    },
    "runBudget": {
      "maxModelIterations": 200,
      "maxTotalTokens": 500000,
      "maxDurationSecs": 7200
    }
  },
  "workspaceRoot": null,
  "desktop": { "appearance": "system", "language": "system" },
  "work": { "maxActiveWork": 1 },
  "memory": {
    "distill": { "enabled": true, "idleMinutes": 10, "turns": 32 },
    "decayAfterDays": 90
  },
  "harnessAdvisor": false,
  "codexAppServer": { "command": null },
  "claudeCode": { "enabled": true },
  "maxRuntimeMode": "full-access",
  "shellEnv": [],
  "acpAgents": {},
  "shadowPlannerEnabled": false,
  "mcp": { "servers": {} },
  "skills": { "roots": [] },
  "standingOrders": [],
  "daemon": {
    "port": 3141,
    "maxSessions": 50,
    "sessionIdleTimeoutSecs": 3600,
    "sessionCleanupIntervalSecs": 300
  }
}
```

- `llm.routing` 必须有 `chat` 与 `general`；`topic_router`（话题路由）与 `memory`（记忆提炼）可选，缺省时走 `general`。这两类后台请求带会话内容，只发给可信的 provider：路由链（含回退）上的每个 provider 都是 `chat` 路由的 provider，或列在 `llm.memoryInference.trustedProviders` 里。
- `maxRuntimeMode`（默认 `full-access`，可取 `approval-required`、`auto-accept-edits`、`auto`）是任何 harness 尝试的运行模式上限：要求更宽模式的轮次与 Work 回合被拒绝，没有要求的降到它；每次派发都按当前的值重新检查。
- `shellEnv`（默认空）列出 shell 另外从 daemon 继承的环境变量名，例如 `["GITHUB_TOKEN"]`；每项必须是变量名（字母、数字与 `_`，不以数字开头），加载配置时校验，修改后需重启 daemon。除此之外 shell 只继承 `HOME`、`USER`、`LOGNAME`、`SHELL`、`PATH`、`LANG`、`LC_*`、`TERM`、`TMPDIR` 与 `SSH_AUTH_SOCK`。shell 以登录 shell（`/bin/sh -lc`）运行，你的 profile 文件里导出的变量不受这份名单限制。
- `codexAppServer`（默认没有）打开 Codex harness：有这一项（哪怕是 `{}`）Codex 才参加路由，`command` 是 `codex` 可执行文件的绝对路径或名字（缺省为 `codex`，查找顺序同 `acpAgents` 的 `command`，启动时找一次），修改后需重启 daemon。Codex 以 `codex app-server --stdio` 运行，用你平常的 `~/.codex`（`CODEX_HOME` 照样透传），要求 0.179.0 或更新；它用自己的命令沙箱，不在 MiuMiu 的 `sandbox-exec` 下运行，读得到这个数据目录（见 [harness 与模型](harnesses-and-models.md)）。
- `claudeCode.enabled`（默认 `true`）为 `false` 时关掉 Claude Code harness；为 `true` 时它在找得到 SDK、Node.js 与 `ANTHROPIC_API_KEY` 时可用，与以前一样。
- `disabledHarnesses` 已不再读取：写了 harness 名字的列表在加载配置时报错并指明替代写法（Codex 不写 `codexAppServer` 就是关着，Claude Code 用 `claudeCode.enabled: false`，ACP agent 去掉它的条目）；空列表照常加载，启动时记一条警告，可以删掉。
- `acpAgents`（默认空）按 harness id 列出以 ACP 驱动的外部 agent，每个条目注册一个同名的 harness，修改后需重启 daemon。例如 Antigravity：

  ```json
  "acpAgents": {
    "agy": {
      "command": "agy",
      "args": ["acp", "--disable-telemetry"],
      "modes": { "plan": "plan", "approval-required": "default", "auto-accept-edits": "default", "auto": "auto", "full-access": "auto" }
    }
  }
  ```

  - id 与自定义 profile 的 id 同样只用小写字母、数字与 `-`，不能是 `builtin`、`codex`、`claude-code`，也不能是已保存的自定义 profile 的 id（daemon 启动时报错）。去掉条目就是关掉它。
  - `command` 是绝对路径，或在 daemon 的 `PATH`、`~/.local/bin`、`/opt/homebrew/bin`、`/usr/local/bin` 里找的名字，启动时找一次；找不到时 harness 仍然列出，候选写明原因。`args` 是参数。
  - agent 进程只继承 `HOME`、`PATH`（再加上命令所在的目录）、`LANG`、`TMPDIR`、`USER`、`LOGNAME`、`SHELL`，以及 `env` 列出的变量名。
  - `model`（可选）是 agent 的模型选项要设的值，agent 不提供这个值时尝试不运行。
  - `modes` 必填，把 MiuMiu 的模式（`plan` 与四档运行模式）对应到 agent 的会话模式 id，至少写一项。尝试在它的模式对应的会话模式下运行；条目没写的运行模式按 `approval-required` 运行（记为回退；那一项也没写时不能用），没写 `plan` 时计划模式的轮次不能用它。agent 不提供某个会话模式时，计划以外的尝试改用 `approval-required` 那一项、按它判定请求，那一项也没有就不运行。
  - agent 请求的每个权限由 MiuMiu 回答：按尝试的模式直接放行或拒绝一次，或者等你在审批卡片、`miumiu approvals` 里决定；你选「本会话内同意」后，这个会话里同样的请求直接放行。回答只用「允许一次」与「拒绝一次」，不替 agent 存下长期规则。agent 的工具调用、上下文大小与这些回答记在尝试的事件里（`miumiu harness events <run>`）。agent 自己决定哪些操作要请求权限：它不请求就做的（例如 agy 在 `default` 下的一些编辑），不会到 MiuMiu、也不会到你这里，MiuMiu 只在事后记下它报告的工具调用；这是你已接受的风险（见[执行 Harness](harnesses-and-models.md)）。
  - 重启时，计划模式下的 ACP 尝试结束为中断，其余的等你核对（MiuMiu 看不到 agent 改了什么）。
  - ACP agent 不跑 Work 回合：它的候选对每个 Work 回合都不可用（`an ACP agent runs no Work round`）。规格固定它的研究回合在路由被挡，只是偏好它的由别的 harness 跑（见[执行 Harness](harnesses-and-models.md)）。
- `memory` 管记忆的后台维护（见[上下文与记忆](context-and-memory.md)），加载配置时校验，不接受未知键，修改后需重启 daemon：
  - `distill.enabled`（默认 `true`）：是否从聊天会话提炼记忆；
  - `distill.idleMinutes`（默认 `10`，`1..=10080`）：会话闲置这么多分钟后提炼；
  - `distill.turns`（默认 `32`，`1..=1000`）：上次提炼之后关闭的聊天轮次满这么多个就提炼，不等闲置；
  - `decayAfterDays`（默认 `90`，`0..=3650`，`0` 表示不过期）：会话闲置这么多天后过期，历史原文删除。
- `agents.profiles` 里每个 profile 的 `features` 每项是 `{ "feature": …, "config": … }`（`config` 可省），一个特性至多一条。以前的写法每项另带实例 id `id`：`id` 与 `feature` 相同的条目照常读取、丢掉 `id`（改了名的特性，新旧两个名字算相同，所以只把 `feature` 改成新名、留着旧 `id` 的条目也照常读取）；不同的条目让加载失败，报错指出实例 id 已删除、每个特性一条。改了名的 `orchestration/workflow` 读作 `orchestration/work-graph`，daemon 启动时按条记一行警告，提醒把文件里的旧名改掉；同一 profile 里新旧两个名字都写了，就是同一特性写了两条，加载失败。`miumiu reset` 不改 `config.json`。
- **默认会话**：`/v1/bootstrap` 的 `defaultSessionId` 是 daemon 的默认聊天会话，`miumiu chat` 不带 `--session` 时用它，桌面端启动时先打开它。它过期或被清除之后，下一次取默认会话（`/v1/bootstrap`、daemon 启动）时 daemon 新建一个 `chat-<ulid>` 会话代替它；结束的会话不会再被当作默认会话，重启后也一样。
- **会话列表与过期**：会话列表（`/v1/bootstrap` 的 `sessions`、`/v1/events` 的 `sessions_changed` 事件）的每一项带 `expired_at_ts`（毫秒，未过期时没有这个字段）。新建、分叉、改名、截断重提、轮次结束、清除与过期都会推送 `sessions_changed`，带当时的会话列表。过期的会话照常列出，标题、预览、轮次数与状态是过期前固定下来的（之后改名仍然生效）；`GET /v1/sessions/{id}` 返回空的 `conversations` 与 `tools`，带 `expiredAtTs`；向它发消息、清空、截断重提、直接调用工具与 `POST /v1/sessions/{id}/fork` 返回 409。已清除的会话不再列出，返回 404。会话没有删除接口（`DELETE /v1/sessions/{id}` 已删除）：要去掉一个会话就清除它（`/v1/sessions/{id}/purge`）。
- `workspaceRoot` 为 `null` 时，文件与命令工具使用数据目录中的 `workspace/`（默认 `~/.miumiu/workspace`），不再使用 daemon 进程的当前目录。
- `mcp.servers` 按名称声明 MCP 服务器，字段决定传输方式：带 `command` 的条目以 stdio 子进程启动（可选 `args`、`env`、`cwd`），带 `url` 的条目经 Streamable HTTP 连接（可选 `headers`，每个请求都会带上）。一个条目不能同时带两类字段，也不接受其它键；可以像 `.mcp.json` 那样带 `"type": "stdio"` 或 `"type": "http"`，但要与字段一致。`url` 须是 `http://` 或 `https://` 绝对地址，加载配置时校验。stdio 子进程不继承 daemon 的环境变量，只拿到 `env` 中声明的变量（需要 `PATH` 时也写在这里）。

  ```json
  "mcp": {
    "servers": {
      "notes": {
        "command": "/opt/homebrew/bin/npx",
        "args": ["-y", "@modelcontextprotocol/server-filesystem", "/Users/me/notes"],
        "env": { "PATH": "/opt/homebrew/bin:/usr/bin:/bin" }
      },
      "remote": {
        "url": "https://mcp.example.com/mcp",
        "headers": { "Authorization": "Bearer <token>" }
      }
    }
  }
  ```

- 无论工作区设在哪里，文件工具都拒绝读写整个数据目录，只有其中的 `workspace/` 例外（`config.json` 中的 API key、存储与 daemon 能力令牌、日志、daemon 会执行的 agents、skills、hooks 与 catalog 定义，也包括谁都没列出的文件，例如保存设置时改名前暂存的配置、旧版本留下的配置备份、桌面端的日志与数据），以及 `~/.codex`、`~/.ssh`、`~/.aws`、`~/.gnupg`、`~/.config/gcloud`、`~/.gemini`、`~/.claude` 与文件 `~/.claude.json`、`~/.netrc`。
- shell、编码 Work 的 shell 与 skill 脚本在 macOS 的 `sandbox-exec` 下运行，它们与它们拉起的子进程同样读写不了这些路径，经符号链接、硬链接也一样，也不能改名或删除包含它们的目录（例如 `~`、`~/.config`，里面的其它内容照常读写）；只有 `~/.ssh` 可读不可写，SSH 的 Git 要用它（私钥因此可读）。编码 Work 的 shell 可以读写它自己在数据目录里的 worktree，skill 脚本可以读、不能写它自己的技能包目录。MiuMiu 自己在编码 Work 的仓库与 worktree 上跑的 Git 也受同样的约束：仓库配置能让 Git 执行命令（例如 worktree 里嵌套仓库的 clean filter），这些命令同样碰不到上面的路径。skill 脚本不继承任何环境变量，这个 Git 只继承 `PATH` 与 `HOME`。daemon 启动时试跑一次 `sandbox-exec`；它不能用时不提供 `shell` 工具，skill 脚本以 `process confinement unavailable` 拒绝执行，编码 Work（不论是否授予 shell）以同样的理由建不起来，不退回不受约束的执行。`gh`、`docker`、`kubectl` 等工具自己的令牌目录不在列表里，shell 照常能用它们。

## 直接调用工具

`POST /v1/tools/execute` 在指定会话里直接执行一个工具，不经过模型（请求体 `operationId`、`sessionId`、`tool`、`input`）。每次操作在该会话里自成一轮，run 就是 `operationId`：调用开轮次，结果关轮次。同一 `operationId` 的重试按 MMDB 历史决定：

- 历史里没有这次操作的调用（包括 daemon 在登记请求后、写入调用前退出）：工具从未执行，重试照常执行。
- 操作已结束：原样返回它记录的结果，不再执行，清空会话后也一样。
- 调用已写入但结果没有写入（daemon 在执行中退出，客户端在执行中断开、请求被丢下，或结果写入失败）：效果未知。daemon 没退出时，这一轮随即自己以 Interrupted 关闭；这次关闭也失败、或 daemon 退出了，由这次重试或重启恢复关闭它。之后每次重试都返回 200 和 `"outcome": "effectUnknown"`、`"success": false`、`"output": null` 的结果，错误提示先核对已有效果再决定是否重做。
- 同一 `operationId` 换了请求内容，或它与该会话里另一个 run 同名（包括不归 Work 的图的一次节点执行：它的轮次也是工具的种类，但在图的 run 之下）：返回 409，那个 run 的轮次不受影响。
- 会话里另一轮还开着（正在回复、等你核对，或它的结果还在等重试写进对话）：会话一次只进行一轮，返回 409，错误写明开着的那一轮的 run。调用没有写入，工具没有执行；那一轮结束之后，用同一个 `operationId` 重发照常执行。
- 直接调用的一轮开着时，会话里的新消息在队列里等它；它在调用之外关闭（自己以 Interrupted 关闭，或被重试关闭）时，等着的消息随即开始。

工具调用的历史按会话查看（`miumiu context history <session>`）；按工具调用 id 的查询接口 `/v1/tools/calls/{id}` 和 `miumiu log tools` 已删除。

## 原生 macOS 桌面端（NSH）

MiuMiu Desktop 仅面向 macOS，基于标准 **NSH (`0.10.0`)** 项目布局（根目录 `nsh.json` + `nsh.lock`，前端入口 `desktop/App.tsx`，主题 `desktop/theme.json`，原生桥接 `crates/miumiu-native`）。

- **启动与构建**：
  - NSH CLI：`nsh run` / `nsh dev` / `nsh check` / `nsh build` / `nsh test`（运行 `miumiu-native` Rust 单测与 `desktop/App.test.tsx`）。
  - Cargo / CLI 入口：`cargo run --locked --features desktop --bin miumiu-desktop` 或 `miumiu desktop`。
- **窗口与主题**：隐藏式 macOS 标题栏与可拖拽顶部区域，支持 `System`（跟随系统）、`Light`、`Dark` 三种外观。
- **界面语言**：界面有简体中文与英文两种，文案在根目录 `locales/`（`en.yml`、`zh.yml`，rust-i18n 格式，NSH 打包时带上），TSX 用 `nsh/i18n` 的 `t` 读取。默认跟随系统：取系统首选语言里第一个界面有的语言（`zh-Hans-CN` 等中文取 `zh`），都没有时用英文。设置页的「语言」可选 `跟随系统` / `中文` / `English`，选中立即切换并保存为 `desktop.language`（`system`、`zh` 或 `en`，其它值在加载配置与 `POST /v1/settings` 时被拒绝）；启动时 daemon 的控制状态带上这个值，桌面端在显示工作区之前应用它（`Starting MiuMiu...` 这一行仍按系统语言显示）。数字与时间（耗时、记忆的修订时间）经 `Intl` 按当前语言格式化。daemon 与原生桥接返回的错误原文不翻译。
- **侧边栏（Projects & Chats）**：可折叠侧边栏展示 `Projects`（支持 `+ New Project`、折叠分组、项目级 `workspaceRoot` 与共享 `instructions`）和未分组 `Chats`（`New Chat`），底部常驻「记忆」与 `Settings` 入口，输入框下方显示当前激活项目提示。会话列表随 `sessions_changed` 实时更新；当前会话从列表里消失并且已不存在时（例如在 CLI 里被清除），切到 daemon 的默认会话。
- **过期的会话**：侧边栏里带「已过期」标记；打开后不显示消息，只显示「这个会话已过期，原文已删除；从它提炼的记忆仍然保留。」，输入框、附件与发送按钮禁用，并注明「这个会话已过期，不能继续发消息。」。会话在打开时过期也一样（会话列表事件或快照的 `expiredAtTs` 告诉桌面端）。
- **清除会话**：顶栏的垃圾桶按钮（「清除会话」）先取清除预览，对话框列出将失效的记忆（显示原文）、不受影响的分叉，以及还不能清除的原因（这时确认按钮禁用）。确认时带上预览的摘要；daemon 以 409 拒绝时重新取预览，并提示会话在预览之后有了变化，请重新核对。清除之后会话从列表消失，桌面端打开 daemon 当前的默认会话（清除的若正是默认会话，就是 daemon 新建的那个）。
- **记忆**：侧边栏底部的「记忆」在主区打开记忆视图（与设置页同一种切换），打开时从 `/v1/memories` 读取全部未遗忘的记忆（按 `next` 翻页），分「个人」「知识」两组列出文本、出处（「提炼」或「手写」）与修订时间。可以手写一条（选类别后输入）、就地编辑（保存为你的新修订）、遗忘，以及按需查看来源：来源会话与摘录，或「原文已过期」「已清除」。「清除全部提炼的记忆」先确认，说明手写的会保留。编辑与遗忘带期望修订号，记忆在此期间被改过时（409）重新读取并提示再试。daemon 没有启用 `knowledge/memory` 时视图显示原因。记忆变化没有推送事件，重新打开视图时刷新。
- **消息流与操作**：
  - 用户气泡右对齐，支持图片与本地文件附件，提供 `Reply`、`Edit`（`TruncateFrom` 并重提）与 `Copy`。
  - 助手回复左对齐，提供可折叠的 `Worked for Xs >` 思考/工具摘要、流式 Markdown 渲染、可点击的文件产物标签（调用系统打开）、圆角图片预览卡、`Copy`、`Fork` 与 `Reply to topic`。
  - 每轮展示简洁 `Topic` 标签（点击按话题过滤视图），工作通知卡支持点击 `Reply to topic`。
- **审批**：轮次等你回答时，对话末尾出现审批卡片：写明要做什么（运行命令、修改文件、授予权限，或图的「确认这一步」）、请求的描述与等到几点（之后按拒绝处理），按钮「同意 / 本会话内同意 / 拒绝 / 取消本轮」，图的审批步骤只有「同意 / 拒绝」。卡片按 `/v1/approvals` 的 `id` 回答，在别处（CLI、另一个窗口）回答过或已过期的请求，回答时提示它已不再等待并消失。会话的卡片是根会话为它的那些（子会话的审批也在这里）；启动时读一次 `/v1/approvals`，之后按会话流与聊天流上的 `approval_requested`、`approval_resolved` 增减，收到 `approvals_changed` 或 `resync_required` 时重读。侧边栏底部的「待处理」显示所有会话里等你回答的请求数（没有时不显示），点它打开有请求的对话；有请求的会话在列表里标出个数。Work 回合的审批在 Work 自己的会话里，那个会话不在侧边栏里，只计入总数，用 `miumiu approvals` 与 `miumiu approve` 回答。
- **对账**：会话里有待对账的尝试时（daemon 在它可能正在修改东西时停下，说不清结果；它占着会话，之后发的消息都被拒，卡片照旧显示它；这一轮委派的子 Agent 存疑时也在这里，排在这一轮之前，对过之后卡片再为这一轮出现一次），对话末尾出现对账卡片「这一轮最后怎样了？」（子 Agent 的写「委派的子 Agent 最后怎样了？」，说明这只是对子 Agent 的核对；卡片不写子 Agent 的任务，这一轮工具摘要里的 `delegate` 一行写着它，截到前 64 个字符）：先写下你核对了什么，再选「已完成 / 已失败 / 已取消」，按尝试的键发 `POST /v1/harness/attempts/reconcile`，记为主人的对账；没写说明时按钮不可用。一张卡片只对一个尝试：轮到下一个尝试时（对过子 Agent，轮到这一轮），卡片换成新的一张，说明框是空的，为前一个写的说明不会记到后一个头上。这一轮没有留下回答时 daemon 拒绝「已完成」，卡片照旧留着并写明原因；已不再待对账（在别处对过账）时提示并消失。卡片随会话的 harness 视图出现与消失（打开会话时读一次，之后按 `harness_changed`）。
- **等写进对话的回答**：上一轮的回答还没写进对话、又有消息等在它后面时（会话视图的 `awaiting_projection`），对账卡片旁边出现一张卡片「上一轮的回答还没写进对话」：失败了几次、最多几次、下次重试的时间（本地时间），最近的错误（daemon 已去掉路径与密钥），正在放弃时改说「正在结束上一轮，不带它的回答」；按钮「现在重试」与「不等了」按尝试的键发 `POST /v1/harness/attempts/retry-projection` 与 `abandon-projection`，卡片说明「不等了会结束那一轮，不带它的回答；等着的消息随后开始」。回答已经写进去或那一轮已结束（404）、回答已经在对话里（409）时提示原因；之后读一次会话视图，卡片随它消失。卡片与文字都不点名 harness。
- **排队的消息**：你发出的消息在会话的队列里等着开始时，进行中那一轮的标签不再是「正在处理… Ns」，而是 daemon 给的 `waits_for` 说的在等什么（等前面的消息先开始、等你说明上一轮最后怎样了、等上一轮的回答写进对话、等上一轮跑完、等会话里另一轮还开着的结束、等一个空的轮次）。桌面端发消息时自己定消息 id（`messageId`），视图的 `queued[]` 按它认出这条消息。这时按停止按钮撤回它：daemon 回答「已撤回」时，文字与附件放回输入框，不弹「cancelled before queued input started」的错误提示（连按两次停止也一样：第二次 daemon 回答「idle」，不抹掉第一次的撤回）；`Edit` 重提的消息也一样：截断已经去掉了被编辑的那一轮，文字与它的附件放回输入框，不回到编辑框（重提在 daemon 收下之前失败时也如此；截断本身失败、那一轮还在时，编辑框带着文字重新打开）。不是这个窗口在发的排队消息（桌面端重启之前发的，或 `miumiu chat` 发的）显示为一行「你发出的一条消息在等着开始」，写着它在等什么，带「撤回」按钮：按消息 id 发 `POST /v1/sessions/{id}/receipts/{message}/withdraw`，撤回成功时把 daemon 交回的你输入的文字放回输入框；附件不放回，消息带过附件时提示「撤回的消息的附件没有放回，请重新添加。」（只有附件的消息只出这个提示，输入框不变；一行与文件占位行 `[Attached file: …]` 一模一样的输入也当作附件），已经开始或已撤回时提示它已不在等。这些放回都不丢东西：输入框里已有你在这期间写的草稿时，文字接在草稿后面（空一行），附件并进草稿的附件。
- **悬浮输入框（Composer）**：支持可关闭的 **Reply-to-topic** 引用胶囊（向 `/chat` 发送 `topicId` / `replyToItemId`）、文件附件选择（`+`）、实时 **Model + `ReasoningEffort`** 选择器（面向支持推理的模型展示 `Low | Medium | High | Max`）以及发送/停止按钮。模型选择器左边是会话的两项 harness 设置，写进 `POST /v1/sessions/{id}/harness`，对会话里没指定的轮次生效：
  - **模式**：「默认」（交给各 harness 自己的默认：内置 `full-access`、外部 agent `auto-accept-edits`，清除会话的设置，不等于「完全访问」）与四档运行模式「需要审批 / 自动接受编辑 / 自动 / 完全访问」，每档注明它在什么之前询问；另有「计划」开关，开着时轮次只读。各档的提示说的是 MiuMiu 怎样回答，选择器最下面另有一句不点名 harness 的脚注：在任何模式下，外部 agent 都自己决定哪些操作要问，可能不问就改文件、跑命令，计划模式也一样；MiuMiu 只回答它问的，按选的模式，其余的不会到你这里（例如 agy 在 `default` 下的一些编辑，见[执行 Harness](harnesses-and-models.md)）。
  - **Harness**：「自动选择」（清除偏好，由路由每轮选择）与 `/v1/harness/candidates` 按会话当前设置列出的每个 harness：可用、改按哪一档运行或只读，不可用的写明原因、不能选。
  - 路由按会话的设置选中的 harness 跑不了要的模式时，输入框下方说明原因（例如「builtin 跑不了「自动」，这里的轮次按「需要审批」运行。」、只读的审阅驱动「只读，这里的轮次在计划模式下运行」）；会话偏好的 harness 跑不了、路由改选了别的时，说明原因与改选的 harness 按哪一档运行（例如「codex 无法运行（…），这里的轮次改由 builtin 按「完全访问」运行。」：内置 harness 的默认是完全访问，比外部 agent 的默认少问；停用了的写「已停用或不存在」）；会话指定了设置而没有 harness 能跑时（例如模式高于 `maxRuntimeMode`），写明原因。打开选择器不改任何设置；每次改动之后、打开 harness 选择器时重读候选。会话的设置在别处（`miumiu session mode`、`miumiu harness prefer`）改了，按会话流的 `harness_changed` 跟着变。
- **右侧 Inspector 抽屉**：默认收起，可从右上角切换展开，包含：
  - **Topics**：通过 SSE `topic_updated` 实时更新，显示状态（`Active` / `Needs reply` / `Suspended` / `Resolved`）、待决关注与关联 `Work`，支持过滤、定向回复、挂起/恢复及单话题工作区覆盖。
  - **Artifacts**：当前会话产物列表。
  - **Workspace Files**：可搜索的工作区文件浏览器（按当前焦点或选中 `Topic` 的工作区解析）。
  - **Activity**：近期工具调用与运行活动摘要。
- **引导与设置页**：首次启动可立即配置供应商或选择 **Skip for now** 直接进入工作区（未配置时显示内联设置提示）；设置页支持外观、界面语言、默认 `workspaceRoot`、默认模型路由与脱敏显示的供应商凭据/端点实时更新。

## CLI 命令总览

| 命令组 | 用途 |
| --- | --- |
| `miumiu chat` / 交互会话 | 通过 daemon 进行交互或纯文本对话，支持 `--topic`、`--reply-to` 与终端斜杠命令；轮次等你审批时就地提示 `[y]es / [s]ession / [n]o / [c]ancel`（图的审批步骤不在聊天里问，用 `miumiu approvals` 与 `miumiu approve`），提示出现之前打的字不算回答、一律丢掉（包括提前打好的下一条消息），在别处回答了或过期了就不再问，`[c]ancel` 停下这一轮、回到输入；输入不是终端或用 `--message` 时只提示用 `miumiu approve <id>` 回答；消息在会话的队列里等着、还没开始时（上一轮还在跑、等你核对，或它的回答还没写进对话；会话里别的轮次还开着，例如直接调用的工具；或轮次名额都在用），提交两秒之后起每十秒读一次会话视图，说法变了就在 stderr 打一行 `[waiting: …]`，照 daemon 给的 `waits_for` 写明在等什么（等回答写进对话时带失败次数、下次重试的时间与最近的错误，以及不等了的命令 `miumiu harness abandon-projection <run> <attempt> --fence <n>`，键是那一轮的尝试），轮次一开始就不再打；这时按 Ctrl-C 撤回这条消息 |
| `miumiu desktop` | 启动 macOS 原生桌面端（需编译 `--features desktop`） |
| `miumiu service` | 启动、查询状态或停止本地 daemon |
| `miumiu config` | 查看或初始化本地配置 |
| `miumiu reset` | 把全部会话、运行与 context 状态移到 `retired/`，从空状态开始（存储格式升级后使用） |
| `miumiu approvals` / `approve` | 列出等你回答的审批（运行中的轮次与 Work 回合的，以及停在审批步骤上的图运行，`--json` 输出原样）；`approve <id>` 同意，`--for-session` 本会话内同意，`--decline` 拒绝（这一步不执行、这一轮接着做，除非外部 agent 就此结束这一轮，agy 就是这样），`--cancel` 拒绝并停下提问的那一轮（图的审批只取同意或拒绝） |
| `miumiu session` | `purge <id>`：预览并确认清除一个聊天会话（见[持久上下文与记忆](context-and-memory.md)）；`mode <id> <mode> [--plan]`：设置会话里没指定模式的轮次跑的运行模式（`approval-required`、`auto-accept-edits`、`auto`、`full-access`，`default` 交给各 harness 的默认值），`--plan` 只读，不改偏好的 profile |
| `miumiu context` | 查询会话原文历史、Topic 列表及按字节分页读取源码 |
| `miumiu memory` | `list`、`show`、`add`、`edit`、`forget`、`clear` 管理记忆（见[持久上下文与记忆](context-and-memory.md)） |
| `miumiu work` | 创建、查询、控制持续工作及导出交付/产物 |
| `miumiu harness` | 检视候选 Harness、提交只读审阅、查询回执/事件/产物、核对重启状态与管理本地 Profile；`submit` 打印消息的 id（`message_id=`，`--message-id` 重发时沿用），`receipt <session> <message_id>` 按它查回执，`withdraw <session> <message_id>` 撤回还在排队的消息，打印你输入的文字（不含附件，带过附件时 `hadAttachments` 为真；已经开始或已撤回时以非零退出，不取消跑着的轮次）；`retry-projection` 与 `abandon-projection <run> <attempt> --fence <n>` 是等写进对话的回答的「现在重试」与「不等了」（没有这个尝试的回答在等时、`abandon-projection` 遇到回答已经在对话里时以非零退出） |
| `miumiu workflow` | 检查图运行状态，取消、挂起、恢复、审批与效果核对 |
| `miumiu mcp` / `skills` | 检查 MCP 服务器连接状态与已加载的 Skills |
| `miumiu catalog` / `log` | 维护模型清单与查看最近的聊天轮次（`miumiu log turns`） |
