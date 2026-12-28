<p align="center">
  <img src="assets/icon.png" alt="MiuMiu" width="96" />
</p>

# MiuMiu

MiuMiu 是用 Rust 编写的本地个人智能体。打开 macOS 桌面端时，应用会启动一个专属核心子进程，负责会话、上下文、记忆和模型路由。退出应用时，核心也随之退出。会话、记忆等持久状态保存在内嵌存储 MMDB（`crates/mmdb`）中，默认数据目录为 `~/.miumiu`。

项目处于 `startup` 阶段：接口与持久数据格式都可能变动，升级时数据可能需要重置。

## 构建与运行

Rust 版本由 `rust-toolchain.toml` 指定；桌面端仅支持 macOS。nsh CLI 的版本由 `mise.toml` 固定，必须与 `Cargo.toml` 中 `nsh-*` crate 的版本一致。

```bash
cargo fetch --locked                         # 准备离线构建所需依赖
cargo test --locked --offline --workspace    # Rust 工作区
tools/verify-architecture.sh core profiles   # 依赖边界和运行时授权
mise install                                 # 安装固定版本的 nsh CLI
mise exec -- nsh check
mise exec -- nsh test
cargo build --locked --offline --bin miumiu  # 构建核心
mise exec -- nsh run                         # 启动桌面端
```

如果自定义了 Cargo 目标目录，可用以下命令指定核心路径（需要 jq）。

```bash
target_dir="$(cargo metadata --locked --offline --format-version 1 --no-deps | jq -r .target_directory)"
MIUMIU_BIN="$target_dir/debug/miumiu" mise exec -- nsh run
```

## 连接内置模型

内置模型统一通过 Magpie 网关访问。在引导页或设置中填入网关地址和可选密钥，点「刷新」，从返回的模型中选择默认模型。地址可包含反向代理路径，省略协议时使用 HTTP。地址留空时依次读取 `MAGPIE_ADDR`、`~/.config/magpie/gateway.json` 的 `addr`，最后尝试 `http://127.0.0.1:3425`。高优先级来源存在但无效时，应用会报错并停止查找。可以跳过引导，稍后在设置中连接。

也可编辑 `~/.miumiu/config.json`。以下示例中的地址和模型 ID 需要换成本机网关实际提供的值。需要鉴权时在 `magpie` 下添加 `apiKey`，配置文件会以明文保存它。

```json
{
  "magpie": { "baseUrl": "192.168.1.5:3425" },
  "llm": {
    "routing": {
      "chat": { "model": "codex/gpt-6.3-astra", "reasoningEffort": "high" },
      "general": { "model": "codex/gpt-6.3-astra" }
    },
    "memoryInference": { "trustedOwners": [] }
  }
}
```

旧版内置模型配置需要重新设置。处理旧配置时，在引导页保存或跳过都会重建 `llm`。请按需重新填写记忆路由和信任名单。外部智能体的 `harnesses` 配置保持不变。详情见[内置模型与外部智能体](docs/features/harnesses-and-models.md)。

## 桌面端与外部智能体

桌面端支持简体中文与英文，默认跟随系统语言，可在设置页切换。文案在 `locales/`。输入框旁可以设置会话的运行模式（含只读的「计划」）与偏好的 harness。

需要你同意时，对话里会显示审批卡片，侧边栏的「待处理」汇总所有会话中等待答复的请求。如果重启打断了轮次且结果未知，可以在对话里核对并记录最终结果。

默认只启用 `builtin`。要接入 Codex、Claude Code、Antigravity、Grok 或自定义 ACP agent，在 `config.json` 的 `harnesses` 里加一个条目并重启应用（见[桌面端与核心服务](docs/features/clients-and-daemon.md)）。MiuMiu 根据会话模式放行或拒绝 agent 发来的权限请求，也可以交给你决定。

## 文档

- [功能说明](docs/features/README.md)
- [系统架构与模块契约](docs/architectures/README.md)
- [开发准则](CONTRIBUTING.md) 与 [代理工作约定](AGENTS.md)
- [当前计划：精简与演进（2026-12）](docs/plans/2026-12-roadmap.md)
