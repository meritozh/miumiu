<p align="center">
  <img src="assets/icon.png" alt="MiuMiu" width="96" />
</p>

# MiuMiu

MiuMiu 是用 Rust 编写的本地个人智能体。本地 `miumiu` daemon 统一托管会话、持久上下文与记忆、持续工作（Work）和模型路由；macOS 原生桌面端（NSH TSX）与 CLI 作为客户端连接同一个 daemon。所有持久状态保存在内嵌存储 MMDB（`crates/mmdb`）中，默认位于 `~/.miumiu`。

项目处于 `startup` 阶段：接口与持久数据格式都可能变动，升级时数据可能需要重置。

## 构建与运行

Rust 版本由 `rust-toolchain.toml` 指定；桌面端仅支持 macOS。nsh CLI 的版本由 `mise.toml` 固定，必须与 `Cargo.toml` 中 `nsh-*` crate 的版本一致。

```bash
cargo fetch --locked                         # 准备离线构建所需依赖
cargo test --locked --offline --workspace    # 核心测试
./tools/verify-architecture.sh desktop minimal research   # CI 运行的完整检查

cargo run --locked --bin miumiu -- chat      # 终端对话
cargo run --locked --bin miumiu -- service start   # 后台启动 daemon

mise install                                 # 安装固定版本的 nsh CLI
nsh check && nsh test                        # 检查并测试桌面端
cargo build --locked --bin miumiu            # nsh run 拉起 daemon 时需要这个二进制
nsh run                                      # 启动桌面端（会自动发现或拉起本地 daemon）
```

模型 provider 在桌面端的引导页或设置页配置，也可以直接编辑 `~/.miumiu/config.json`（`miumiu config` 打印它的路径和内容）。桌面端界面有简体中文与英文，默认跟随系统语言，可在设置页切换；文案在 `locales/`。轮次要你同意时，桌面端在对话里显示审批卡片，侧边栏的「待处理」数出所有会话里等你回答的请求；输入框旁可以设置会话的运行模式（含只读的「计划」）与偏好的 harness；重启打断、结果说不清的轮次在对话里等你核对并记下它最后怎样了。默认只启用 `builtin`。要接入 Codex、Claude Code、Antigravity、Grok 或自定义 ACP agent，在 `config.json` 的 `harnesses` 里加一个条目并重启 daemon（见[客户端与 daemon](docs/features/clients-and-daemon.md)）。MiuMiu 根据会话模式放行或拒绝 agent 发来的权限请求，也可以交给你决定。`miumiu --help` 列出全部 CLI 子命令。

## 文档

- [功能说明](docs/features/README.md)
- [系统架构与模块契约](docs/architectures/README.md)
- [开发准则](CONTRIBUTING.md) 与 [代理工作约定](AGENTS.md)
- [当前计划：精简与演进（2026-12）](docs/plans/2026-12-roadmap.md)
