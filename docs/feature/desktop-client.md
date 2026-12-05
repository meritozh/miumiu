# Native macOS desktop client

Status: shipped

MiuMiu Desktop targets **macOS** using **NSH (`0.8.1`)**: a TSX user interface under [desktop/](../../desktop/) paired with a Rust native bridge in [miumiu-native](../../crates/miumiu-native/) and [the desktop host entry](../../src/transport/desktop/mod.rs). All conversation history, Projects, runs, model routing, and settings live in the authenticated local daemon (`HTTP + SSE`).

Build and launch on macOS with `cargo run --locked --features desktop --bin miumiu-desktop`, or start it via `miumiu desktop` in a desktop-enabled build. Headless UI and daemon-contract tests run on macOS via `cargo test --locked --offline --features desktop --test desktop_mvp`.

## Interface and capabilities

- **Window & dual theme:** Hidden macOS titlebar with draggable top region and traffic-light inset (`titleBar()`), supporting `System` (follows macOS), `Light`, and `Dark` appearances configured in `nsh.json`, `theme.json`, and `Settings`.
- **Projects & Chats sidebar:** Collapsible sidebar listing `Projects` (`+ New Project`, collapsible folders, per-project `workspaceRoot` and shared `instructions`) and ungrouped `Chats` (`New Chat`), with a pinned bottom `Settings` button and an active-project caption beneath the composer.
- **Conversation & message actions:** Right-aligned user bubbles (supporting image/file attachments) with `Edit` (`TruncateFrom` + resubmit) and `Copy`; left-aligned assistant turns with a collapsible `Worked for Xs >` thinking/tool summary, streaming Markdown (`TextView`), clickable file artifact chips (`openPath`), rounded image preview cards, `Copy`, and `Fork`.
- **Composer & routing:** Floating composer with file attachment picker (`+`), live **Model + `ReasoningEffort`** (`Low | Medium | High | Max`, shown for reasoning-capable models) selector persisted via `/v1/models/chat-route`, and Send/Stop control (no voice/microphone input).
- **Right Inspector drawer:** Collapsed by default and toggled from the top-right bar button to inspect session artifacts, searchable workspace files (`/v1/workspace/files`), and recent tool/run activity.
- **Onboarding & Settings:** First-run provider setup when credentials are not yet configured, plus Settings view for appearance, default workspace root, and masked provider credentials/endpoints (`/v1/settings`).
