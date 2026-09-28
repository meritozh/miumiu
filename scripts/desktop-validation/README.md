# Native Desktop — Isolated End-to-End Acceptance Harness

Independent, local, repeatable E2E acceptance for the MiuMiu **native GPUI
desktop** refactor. Drives the **production daemon** over the real
`DaemonClient` HTTP surface (no UI mocks, no faked screenshots, no bypass of
the production path), with the paid LLM upstream replaced by an in-process,
scripted OpenAI-compatible SSE fixture.

> Status: **protocol layer complete (8 scenarios)**. The harness also provides
> `start_persistent.py` for launching the native GPUI desktop against the same
> isolated fixture-backed daemon.

---

## Validation harness layout

```
scripts/desktop-validation/
├── run.py              # entrypoint: boot harness → run scenario(s) → teardown
├── run_all.sh          # thin bash wrapper
├── harness.py          # isolated daemon lifecycle (temp data root + /v1/setup)
├── daemon_client.py    # faithful re-implementation of DaemonClient wire protocol
├── llm_fixture.py      # scripted OpenAI chat-completions SSE fixture (stdlib)
├── scenarios.py        # the 8 acceptance scenarios
└── README.md           # this file
```

Absolute directory: `/Users/bytedance/Workspace/miumiu/scripts/desktop-validation/`

## Runnable commands

```bash
# One-time: point at the built daemon binary (default looks under target/debug|release)
export MIUMIU_BIN=/Users/bytedance/Workspace/miumiu/target/debug/miumiu

# List scenarios
python3 scripts/desktop-validation/run.py --list

# Run all protocol scenarios
./scripts/desktop-validation/run_all.sh

# Run a single scenario
./scripts/desktop-validation/run_all.sh s01_send_cancel
```

Exit code `0` = all selected scenarios passed; `1` = at least one failed
(per-scenario traceback printed). The harness always tears down its temp data
root and the daemon subprocess on exit.

## What gets booted (production path, not a mock)

1. A fresh temp `MIUMIU_DAEMON_DATA_ROOT` under the system temp dir.
2. `config.json` seeded with only `daemon.port` → daemon boots into **setup
   mode** on a free ephemeral port (never touches your real `~/.miumiu` or
   the default 3141 port).
3. The harness then calls the real `POST /v1/setup` endpoint (the same one
   the desktop setup window uses) with:
   - `provider: openrouter`, a canary non-secret key,
   - `baseUrl: http://127.0.0.1:<fixture>/v1`,
   - a catalog-valid model id.
4. The daemon writes its own config, transitions the SAME socket to the real
   `Runtime`, and serves the full control plane.
5. The driver then talks plain HTTP with the real headers:
   `x-miumiu-api-version: 1`, `x-miumiu-memory-capability: <capability file>`,
   and `x-miumiu-request-id` on `/chat` + `/chat/{sid}/cancel`.

No external network, no paid API key, no secret on disk.

## Scenarios covered (protocol layer)

| Scenario | What it asserts |
|---|---|
| `s01_send_cancel` | Chinese + multi-line input is sent; SSE `text_delta` streams; `/chat/{sid}/cancel` returns 202 mid-stream; the stream terminates. |
| `s02_sessions` | Two sessions get independent turns; `/v1/sessions/{id}` transcripts do not leak across sessions; `/v1/bootstrap` lists both. |
| `s03_model_config` | `/v1/bootstrap` exposes providers/models/chat-route; `POST /v1/models/chat-route` updates the live chat route. |
| `s04_states` | Fresh session is empty; upstream 500 → `error` event; upstream half-close → no `done`; mid-turn session snapshot shows the in-progress turn (loading). |
| `s05_long_scroll` | A long multi-paragraph Chinese/code reply streams >2k chars and is persisted in the session transcript (feeds the transcript scroll surface). |
| `s06_details_data` | `/v1/bootstrap` carries `providers`, `tasks`, `subAgents` — the four data sources the details panel renders. |
| `s07_context_memory` | `/memory/search` envelope has a well-formed `results[]` (each with `text`,`scope`); `/context/read` returns `{ok:true,value}`; `/context/source-text` paging fields are internally consistent. Driven via DaemonClient, not direct MMDB. |
| `s08_tools_catalog` | `/v1/catalog` returns a non-empty structured model list; a tool-call turn emits `tool_start` with a real `tool_call_id`, and `GET /v1/tools/calls/{id}` echoes the tool name. |

Every scenario asserts on **result payloads**, not just HTTP 200. In
particular, s03 proves the model-route switch by inspecting the **recorded
upstream request** to the LLM fixture — the next turn must actually carry the
new model name.

## Native GUI runbook

`src/transport/desktop/mod.rs::run()` honors `MIUMIU_DAEMON_DATA_ROOT`. To open
the native window against an isolated daemon, run:

```bash
python3 scripts/desktop-validation/start_persistent.py
```

Then launch a locally generated application wrapper or invoke the desktop binary
with the printed isolated root. Do not point GUI acceptance at the user's real `~/.miumiu` data.

## Boundaries — what is NOT exercised yet (needs the built window)

These are **GPUI-window** assertions. They run later, pointed at the same
isolated harness, via the macOS GUI automation skill
(`computer-use-automation-mac`):

| Concern | Wire it to | Expected contract (from `src/transport/desktop/actions.rs`) |
|---|---|---|
| Toggle details sidebar | `cmd-b` / `ctrl-b` → `ToggleDetails` | Panel shows Sub-agents / Tasks / Providers / Activity sections. |
| Open inspect overlay | transcript-focused, press `d` → `InspectSelection` | Modal detail overlay renders `DetailOverlay.body`, has working close button. |
| Close overlay / panels | `escape` → `Escape` | Overlay closes; transcript focus returns. |
| Cancel turn from window | `cmd-.` / `ctrl-.` → `AbortTurn` | Maps to `DesktopCommand::Abort` → `handle_abort_command` → real cancel. |
| New session | `cmd-n` → `NewSession` | Calls `POST /chat/new`. |
| Session sidebar | `cmd-shift-s` → `ToggleSidebar`; pick via arrow keys + enter. |
| Focus composer | `cmd-l` → `FocusComposer`. |
| Transcript scroll | transcript context `up`/`down` → `TranscriptUp/Down`. |
| Model/command palette | `cmd-p` → `OpenCommands`. |

When the window exists, the GUI driver should point the launched
`miumiu-desktop` at the SAME isolated data root (export
`MIUMIU_DAEMON_DATA_ROOT=<harness.root>`) so it attaches to the already-running
fixture-backed daemon instead of starting its own.

## Missing protocol / interface gaps to flag to the data/UI/build authors

1. **No `ScrollDetail` keybinding wired.** `DesktopCommand::ScrollDetail(i32)`
   exists in `engine.rs` but `actions.rs` binds no key to it. The details
   panel currently relies on GPUI's native scroll; keyboard detail scrolling
   (e.g. j/k or arrows while the panel is focused) has no production wiring
   yet — needs an action + keybinding before we can acceptance-test it.
2. **Details `activity` is client-side.** `/v1/bootstrap` has no activity
   feed; the desktop accumulates it from streamed events. The panel's
   "Activity" section can only be exercised end-to-end once the window
   subscribes to `/v1/events` and pipes lines into `ChatSnapshot.activity`.
3. **`/v1/setup` model coupling.** The harness uses
   `anthropic/claude-3.5-haiku` purely because it is a catalog-valid id;
   swap `SETUP_MODEL` in `harness.py` if the bundled catalog changes.
4. **Multi-turn tool calls** are not scripted here. `llm_fixture.Behavior.TOOL`
   exists but no scenario drives a tool loop yet; add when tool UI lands.
5. The daemon here does **not** start MMDB-backed memory operator — per the
   data author, the engine's `DaemonClient` does not hold MMDB; this harness
   does not exercise `/memory/*` endpoints.

## Harness safety (audited)

* **No online discovery / no other providers.** The daemon subprocess is
  spawned with a *scrubbed* environment — only `PATH`/`HOME`/`LANG`/`TMPDIR`
  plus `MIUMIU_DAEMON_DATA_ROOT`/`RUST_LOG`. All `*_API_KEY` / `*_TOKEN` vars
  (and an explicit blocklist covering OPENROUTER/ANTHROPIC/OPENAI/GEMINI/
  DEEPSEEK/GROQ/xAI/MISTRAL) are dropped, so a dev shell's real keys cannot
  leak in. The only configured provider is `openrouter`, pointed at
  `http://127.0.0.1:<fixture>/v1`. The catalog uses the bundled seed; we never
  call `/v1/catalog/refresh`.
* **Isolated root, not system tmp.** Each run creates
  `scripts/desktop-validation/.runs/<timestamp-pid>/` (git-ignored). The root
  is *preserved* after the run — daemon stdout, capability file, transcripts,
  and `result.json` — so failures can be inspected. Set `MIUMIU_E2E_CLEAN=1`
  to wipe it.
* **Teardown is scoped.** `Harness.teardown()` signals only the exact
  `subprocess.Popen` pid this harness started; it never scans pids, never
  `pkill`s, never touches a root it did not create. The LLM fixture is an
  in-process thread, so there is no second pid to reap.

## Self-check (no GUI, no daemon boot)

```bash
python3 -m py_compile scripts/desktop-validation/*.py
```

The daemon boot itself requires a compiled `miumiu` binary; until the build
author signals the desktop build is ready, `run.py` is verified by static
compile only.
