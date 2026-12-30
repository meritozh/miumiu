# Agent notes

MiuMiu 是用 Rust 编写的模块化个人智能体。各项能力在编译期装配，可按接口契约替换实现。内置模型与外部 ACP 智能体由同一个会话内核驱动（见 [智能体基础架构](docs/research/2026-12-agent-foundation-architecture.md)）。

## Repo

### Commands

本仓库自包含 MMDB (`crates/mmdb`) 源码，无需额外检出外部仓库。Rust 版本由 `rust-toolchain.toml` 指定；桌面端仅支持 macOS。

| 用途 | 命令 |
| --- | --- |
| 准备离线测试所需依赖 | `cargo fetch --locked` |
| 提交前检查（以修改 `miumiu-core` 为例） | `cargo test --locked --offline -p miumiu-core` |
| 全量 Rust 测试（含桌面原生模块） | `cargo test --locked --offline --workspace` |
| 运行一个测试（示例） | `cargo test --locked --offline -p miumiu --lib composition::application::tests::profiles::runtime_profile_minimal_only_offers_workspace_tools -- --exact` |
| 构建核心子进程 | `cargo build --locked --offline --bin miumiu` |
| 校验 / 构建 / 测试 NSH 桌面端（Rust + TSX） | `mise exec -- nsh check` / `mise exec -- nsh build` / `mise exec -- nsh test` |
| 启动 NSH 桌面端 | `mise exec -- nsh run`（自定义 Cargo 目标目录时设置 `MIUMIU_BIN`，见 [README](README.md)） |

### Layout

- `crates/miumiu-core/` 定义会话、条目、权限和模型等领域类型及纯决策逻辑，不依赖异步运行时、数据库或 HTTP 客户端。
- `src/kernel/` 驱动会话树、审批、取消和恢复。Committer 将持久化变更串行提交到 `crates/mmdb/` 的单个 v10 数据库（格式见 `crates/mmdb/src/store/mod.rs`）。
- `crates/miumiu-core/src/alignment.rs` 定义分级与 `AlignmentProvider`。内核在 `src/kernel/mod.rs` 冻结卡片，在 `src/kernel/tree/memory.rs` 发布增量。`src/memory/` 提供默认 FactCard、蒸馏与过期维护。
- `src/ontology/` 在内核启动后通过 Streamable HTTP 发现可选的本体 MCP 工具。需配置 `ontology` 并授予 `knowledge/ontology`，见 `src/composition/application.rs`。
- `src/composition/` 在编译期静态装配内核、模型、工具和外部 ACP 智能体，管理后台任务与有序停机。
- `src/main.rs` 仅接受私有参数 `--rpc-fd <fd>`。`src/rpc/` 在继承的匿名 Unix socket 上处理命令和订阅。`crates/miumiu-client/src/rpc/` 定义 postcard 帧、类型化客户端和子进程启动逻辑。
- 根目录的 `nsh.json` 与 `nsh.lock` 定义 NSH 0.11.0 应用。TSX 前端入口为 `desktop/App.tsx`，主题为 `desktop/theme.json`，类型检查配置为 `desktop/tsconfig.json`。
- `crates/miumiu-native/` 提供原生模块 `"miumiu/native"`。`LocalDaemonHost` 串行管理子进程的启动、重启和退出。桌面端是唯一宿主，生命周期见[桌面端与核心](docs/architectures/daemon-and-clients.md)。

### Gotchas

- 内置模型只走 Magpie。仅 `src/rpc/host.rs` 创建生产 `Upstream`。单元测试注入 `Upstream::fixed`，核心子进程测试为子进程单独设置 `MAGPIE_ADDR=http://127.0.0.1:1` 或使用回环模拟网关，避免连接开发机的真实服务。启动不等待模型发现，需要模型的测试先刷新并检查结果。
- 核心默认构建包含所有能力实现。通过 `agents.defaultProfile` 选择 `agents.profiles` 中的授权。省略 `agents` 时使用 `standard`（修订 4，见 `crates/miumiu-core/src/profiles.rs`）。运行 `tools/verify-architecture.sh profiles` 检查模块依赖、运行时授权与委派衰减。
- NSH 在根目录和 `desktop/` 下生成已忽略的 `.nsh/`。应用包只启动包内 `Contents/Helpers/miumiu`。包外优先使用 `MIUMIU_BIN`，仅调试构建可回退到仓库的 `target/{debug,release}/miumiu`。测试真实进程时用独立的 `MIUMIU_DESKTOP_DATA_ROOT`。
- shell 里 `PATH` 上的 `nsh` 可能是 mise 的 `latest`，不一定是 `mise.toml` 固定的版本；在仓库内用 `mise exec -- nsh …`（或已激活 mise 的 shell）才保证版本一致。NSH 0.10 起的调试构建（`nsh test`、`nsh run`，0.11.0 照旧）在 effect 或组件函数体里写 signal 时打印 `a signal was written in …` 警告：跟随来源的草稿用 `linkedSignal`，事件的反应写在监听器里。
- 桌面端文案在根目录 `locales/`（NSH 要求与 `nsh.json` 同级）：新加或改动界面文字时，`en.yml` 与 `zh.yml` 同时改，TSX 用 `nsh/i18n` 的 `t`，不写字面量。`nsh check` 检查 `t` 的键与 `%{name}` 参数，但某种语言缺键只报警告，`cargo test -p miumiu-native --test desktop_locales` 才会失败；`nsh test` 默认按 `en-US` 打开应用（`open(..., { locale })` 改系统语言）。

## Principles

### Project status

- **Status:** `startup`
- **Breaking changes:** Allowed whenever they make the long-term design better. Do not optimize for compatibility or the smallest diff.
- **Persist data:** May reset. No migration.

| Status | Breaking changes | Persist data |
| --- | --- | --- |
| `startup` | Allowed whenever they make the long-term design better. Do not optimize for compatibility or the smallest diff. | May reset. No migration. |
| `release-solo` | Same as `startup`. | Must migrate. Do not reset. |
| `release` | Allowed for long-term better design, but also prefer the smallest compatible change when it does not trap the design. | Must migrate. Do not reset. |

### Commits

Commit locally as the work goes, one verified step at a time. Do not leave a task as one large uncommitted change, and do not end it with one commit that mixes everything.

- At the start of a task, note `git rev-parse HEAD`. The whole task can then be read as `git log --oneline <start>..HEAD` and reviewed as `git diff <start>..HEAD`.
- A step is one logical change that leaves the tree building and its tests passing. A refactor, a rename, or a formatting pass is its own commit, separate from a behavior change. A test that pins a bug may land with its fix.
- Before each commit, run the check for the surface you touched. Do not commit a red step. When a hook fails, fix the cause; never skip it with `--no-verify`.
- Stage only the files of this step: `git add <paths>`, then `git diff --cached --stat`. Never use `git add -A`, `git add .`, or `git commit -a` while the tree holds work you did not do.
- Subject: imperative, under 72 characters, says what changed. Body: why, and how it was verified when that is not obvious. A bug fix names the root cause.
- Never commit secrets, scratch files, debug lines, or build output.
- Commit on the current branch. Amending your own unpushed commit from this task is fine. Do not create or switch branches, rebase, or rewrite pushed history unless asked.
- Commits stay local. Push, tag, publish, or open a pull request only when asked.

### Cleanup

Intermediate artifacts are not part of the work. Create them where they cannot be committed, and remove them before the task ends.

- Scratch goes outside the repo, under `$TMPDIR` (else `/tmp`): throwaway scripts, harnesses, probes, captured logs, screenshots, reports, and temporary worktrees. When a tool must write inside the repo, use `.scratch/`, which is gitignored.
- Tag each temporary debug line with `[DEBUG-` and a short hex id, such as `[DEBUG-a4f2]`, so one search finds them all. A diagnostic worth keeping goes behind the project's debug flag instead.
- Before each commit and before the task ends, check:

  ```bash
  git status --short -uall                             # only intended files are changed or new
  rg -n '\[DEBUG-[0-9a-f]+\]' . --glob '!AGENTS.md'   # no temporary debug lines remain
  git worktree list                                    # remove the ones you added: git worktree remove --force <path>
  ```

- Remove only what you created in this task. Never delete or move files you did not create: untracked files that were there before you started, caches the project relies on (`node_modules`, `target`, `.venv`), or user data.
- A generated file the repo tracks is not scratch. Regenerate it with the project's command and commit it with the change that caused it.
- When cleanup cannot finish (a file is locked, a process is still running), say what is left and where.

### Architecture

Design and change code by these rules. Each is a judgment a reader makes on this code, not a metric. A rule under `### Project rules` outranks them when they disagree.

- **No spaghetti.** Control flow reads top to bottom: guard clauses, then the happy path; one level of abstraction per function; each outcome handled in one named place; a state machine, named as one, when steps share state. No nesting past three levels, no flag set in one branch and read in another, no exception used as a jump, no function whose honest name needs "and".
- **Clear one-way layering.** Few layers, each with one job a reader can name. Every dependency points one way, toward the layer that changes least: the core never imports UI, a framework, or a concrete storage or network client, and it owns the interfaces its details implement. No import cycle, no skipped layer without a stated reason, no `utils` or `common` that is a place rather than a job.
- **The structure names the domain.** The top of the tree says what the system does, in its own nouns. The framework is a detail kept in one place; the core does not inherit from framework base classes.
- **Deep modules.** A module puts a lot of behavior behind a small interface, and adjacent layers offer different abstractions. Before adding a module, ask whether deleting it would spread complexity back into its callers; if not, do not add it. No layer whose methods only forward to the one below, no value passed through several layers for the last one to read.
- **Shared code does not know its callers.** A shared module never imports from a caller, and never branches on a caller's name, type, or config key. Features compose shared modules; the core does not implement a feature.
- **Information hiding.** A module's design decisions, its format, its algorithm, its storage, stay inside it. No two modules parse the same format or agree by hand on a constant or an order of steps. No internal type, raw row, or framework object in a public signature.
- **Pull complexity downward.** The module handles the hard case so its callers need not. A configuration parameter exists only when the caller knows something the module cannot. No edge case that every caller handles alike.
- **One reason to change.** A module answers to one kind of change: a rule, a format, a schema, a screen. When one kind of change keeps touching the same set of modules, move the boundary instead of patching each side again.
- **Knowledge lives once; abstractions wait.** A business rule, a format, or a constant has one home. A shared abstraction appears only when two concrete uses already need it and change together; copies that evolve apart stay separate. No interface with one implementation and no second in sight, no base class with one subclass, no option nobody sets.
- **One owner per piece of state.** Each piece of state has one module that owns and changes it; others read it through that module or through a copy it fills. No fact held in two places that must agree, no cache nobody owns, no mutable field shared between distant functions.
- **Validate once, at the boundary.** Input is checked and turned into a typed value where it enters; inside, the type carries the invariant and nothing re-checks it. No validation repeated across layers, no struct whose fields can disagree, no string or map where a type belongs.
- **Effects at the edges.** Decisions are made in code that does no I/O; I/O happens at the boundary, once the decision is made. A business rule is never interleaved with HTTP calls or database writes, and a calculation never needs a database to be tested.
- **Construction apart from use.** Collaborators are wired in one place, the composition root. A module receives what it depends on; it does not build it, look it up in a registry, or read config to choose it.
- **Composition over inheritance.** Behavior is assembled from parts, not inherited down a hierarchy. No hierarchy more than two deep, no subclass that disables inherited behavior, no base class whose template methods half its subclasses override.
- **Explicit over implicit.** A reader can trace where behavior comes from at the call site. Nothing runs because of a file name, an annotation scan, an import-time side effect, a global hook, or a naming convention.
- **Errors stop where someone can act.** Define error cases out of existence where the interface allows. The failures that remain are explicit in the signature, detected early, and handled where recovery is possible or passed up with context; never swallowed, never logged and carried on. A step that can fail leaves state consistent: transactions, idempotent retries, write-to-temp-then-rename for files.
- **Testable through the interface.** The core's tests run with no network, database, or UI, and drive a module's public entry; they never mock its own internals. A seam exists only where something varies, and a test double counts as the second adapter.
- **One name per concept.** One word never names two things, and a name says what, not how.

How far a change may break existing interfaces and data follows Project status.

### Project rules

- 架构设计、功能开发、缺陷修复、重构和代码评审须阅读并遵循[项目开发准则](CONTRIBUTING.md)。功能计划引用该文档，记录本功能的具体取舍。
- 提交前按改动范围选择检查。报告测试通过时，给出实际执行的检查和观察到的结果。
