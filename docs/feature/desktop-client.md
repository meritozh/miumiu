# Native macOS desktop client

Status: shipped

MiuMiu Desktop targets **macOS** using the standard **NSH (`0.8.1`)** project layout anchored at root [nsh.json](../../nsh.json) and [nsh.lock](../../nsh.lock): a TSX interface under [desktop/](../../desktop/) (`entry: "desktop/App.tsx"`, `theme: "desktop/theme.json"`, with [desktop/tsconfig.json](../../desktop/tsconfig.json) extending generated NSH declarations) paired with the [miumiu-native](../../crates/miumiu-native/) Rust module (`"miumiu/native"`). `crates/miumiu-native` owns the default `LocalDaemonHost`, which discovers or spawns the authenticated local `miumiu` daemon (`HTTP + SSE`) and handles `/v1/setup/status`, `/v1/setup`, and `/v1/bootstrap` without requiring an external host implementation, while retaining the `DaemonHost` trait as a test seam. All conversation history, Projects, runs, model routing, and settings live in the daemon.

Develop, check, bundle, test, and launch via the `nsh` CLI from the repository root (`nsh run`, `nsh dev`, `nsh check`, `nsh build`, and `nsh test` executing `miumiu-native` Rust unit tests plus [App.test.tsx](../../desktop/App.test.tsx)), or launch through the Cargo desktop host entry via `cargo run --locked --features desktop --bin miumiu-desktop` or `miumiu desktop`. Headless daemon-contract UI tests also run on macOS via `cargo test --locked --offline --features desktop --test desktop_mvp`.

## Interface and capabilities

- **Window & dual theme:** Hidden macOS titlebar with draggable top region and traffic-light inset (`titleBar()`), supporting `System` (follows macOS), `Light`, and `Dark` appearances configured in [nsh.json](../../nsh.json), [desktop/theme.json](../../desktop/theme.json), and `Settings`.
- **Projects & Chats sidebar:** Collapsible sidebar listing `Projects` (`+ New Project`, collapsible folders, per-project `workspaceRoot` and shared `instructions`) and ungrouped `Chats` (`New Chat`), with a pinned bottom `Settings` button and an active-project caption beneath the composer.
- **Conversation & message actions:** Right-aligned user bubbles (supporting image/file attachments) with `Edit` (`TruncateFrom` + resubmit) and `Copy`; left-aligned assistant turns with a collapsible `Worked for Xs >` thinking/tool summary, streaming Markdown (`TextView`), clickable file artifact chips (`openPath`), rounded image preview cards, `Copy`, and `Fork`.
- **Composer & routing:** Floating composer with file attachment picker (`+`), live **Model + `ReasoningEffort`** (`Low | Medium | High | Max`, shown for reasoning-capable models) selector updated live via `/v1/models/chat-route`, and Send/Stop control (no voice/microphone input).
- **Right Inspector drawer:** Collapsed by default and toggled from the top-right bar button to inspect session artifacts, searchable workspace files (`/v1/workspace/files`), and recent tool/run activity.
- **Onboarding & Settings:** First-run provider setup when credentials are not yet configured, plus Settings view for appearance, default workspace root, and masked provider credentials/endpoints (`/v1/settings`).
