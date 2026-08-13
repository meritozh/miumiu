# MiuMiu Code Wiki

> MiuMiu is a local, self-contained personal AI agent service.

MiuMiu is a single Rust binary that runs a personal AI agent on your machine. It
talks to remote LLM providers (Codex, Anthropic, OpenAI, OpenRouter, DeepSeek, z.ai) but
keeps **all state local**: conversation history, evidence-first long-term memory, the
model catalog, native skills, and workflows all live under `~/.miumiu`. It ships a
terminal UI (TUI), a background daemon with an HTTP API, an MCP client, an Agent
Plugins client, a permission broker ("House"), a durable graph workflow runtime,
reusable workflow templates, a skill/workflow runner, and a pluggable tool sandbox.

---

## Table of Contents

1. [High-Level Architecture](#1-high-level-architecture)
2. [Crate Layout & Module Map](#2-crate-layout--module-map)
3. [Runtime Bootstrapping & Entry Points](#3-runtime-bootstrapping--entry-points)
4. [The Agent Core & Tool Loop](#4-the-agent-core--tool-loop)
5. [LLM Layer (Catalog, Registry, Router, Providers)](#5-llm-layer)
6. [Tools, Sandbox & House](#6-tools-sandbox--house)
7. [Memory Subsystem](#7-memory-subsystem)
8. [Daemon & HTTP Server](#8-daemon--http-server)
9. [Agent Plugins, MCP, Skills & Workflows](#9-agent-plugins-mcp-skills--workflows)
10. [Transport: CLI & TUI](#10-transport-cli--tui)
11. [Dependency Relationships](#11-dependency-relationships)
12. [Configuration Reference](#12-configuration-reference)
13. [Building & Running](#13-building--running)
14. [Glossary](#14-glossary)

---

## 1. High-Level Architecture

MiuMiu is layered. A single `ChatRuntime` object wires every subsystem together at
startup and is the only thing transports (TUI, CLI, daemon HTTP server) hold.

```
┌──────────────────────────────────────────────────────────────────┐
│  Transports:  TUI  │  --plain CLI  │  Daemon HTTP server (axum)    │
└───────────────────────────────┬──────────────────────────────────┘
                                 │ holds Arc<ChatRuntime>
┌────────────────────────────────▼─────────────────────────────────┐
│                         ChatRuntime                                │
│  agent · store · router · graph_engine · skills · workflow_runner  │
│  mcp_manager · task_broker · sub_agents · llm_registry             │
└───┬───────────┬────────────┬───────────┬───────────┬──────────────┘
    │           │            │           │           │
┌───▼───┐  ┌────▼────┐  ┌────▼────┐  ┌───▼────┐  ┌───▼────────┐
│ Agent │  │  LLM    │  │ Tools   │  │ Memory │  │GraphEngine │
│ (rig) │  │ Router  │  │Registry │  │System  │  │ + templates│
└───┬───┘  └────┬────┘  └────┬────┘  └───┬────┘  └─────┬──────┘
    │           │            │           │
    │      ┌────▼────┐  ┌────▼────┐  ┌────▼───────────┐
    │      │Providers│  │ House   │  │ state/runtime │
    │      │(rig)    │  │         │  │ state/memory  │
    │      └─────────┘  └─────────┘  └───────────────┘
    │
    └─ MiumiuTool bridge ─→ ToolRegistry::execute
                              (House gate + handler)
```

**Key flow of one chat turn:**

1. A transport calls `ChatRuntime::run_turn(input)` (or a `SessionAgent::run_turn`).
2. `AssistantMemory::begin_turn` captures the canonical user text as exact evidence,
   creates a structural recall case, and returns bounded, untrusted reference data.
3. `Agent::prompt` builds `AgentRunParams` and calls `LlmRouter::run_agent` with that
   reference data as ephemeral model context.
4. The router resolves the provider/model route and dispatches into a per-provider
   wrapper that drives **rig's** multi-turn loop (model → tool calls → results → repeat).
5. Tool calls flow through the rig bridge to `ToolRegistry::execute`,
   which enforces **House** permissions before running the handler.
6. Streamed `AgentEvent`s (text deltas, reasoning, tool start/end) are broadcast to subscribers.
7. `AssistantMemory::end_turn` atomically commits the terminal conversation, memory
   ledger, and durable outbox job. Restart reconciliation repairs interrupted turn
   boundaries from canonical runtime and native records.
8. A later memory drain captures terminal sources, runs Dream and Lawyer with
   checkpointed state, and completes the job after a durable review or no-change
   result. Only separate adjudication can activate the proposal.

Graph workflows use the same router, tool registry, House checks, and memory
store, but they do not run through the chat loop. `GraphEngine` validates a bounded
acyclic plan, executes one durable node at a time, and checkpoints the run before and
after each node. Section 9 describes how a dynamic plan becomes a reusable workflow.

---

## 2. Crate Layout & Module Map

It is a single crate named `miumiu` with both a binary (`src/main.rs`) and a
library (`src/lib.rs`). The library re-exports the following top-level modules
([lib.rs](../src/lib.rs)):

| Module | Path | Responsibility |
|--------|------|----------------|
| `agent` | [src/agent/](../src/agent) | The agent abstraction over rig's tool loop; event types; tool dispatch seam; sub-agent registry. |
| `daemon` | [src/daemon/](../src/daemon) | Background service lifecycle (PID file, setsid), axum HTTP server, and the main loop. |
| `house` | [src/house/](../src/house) | Permission broker: domain-based capability tickets gating tool execution. |
| `llm` | [src/llm/](../src/llm) | Model catalog, runtime registry, per-task router, provider wire-protocol wrappers (built on rig). |
| `mcp` | [src/mcp/](../src/mcp) | Model Context Protocol client manager and bridge that exposes MCP tools to the registry. |
| `memory` | [src/memory/](../src/memory) | Evidence-first turn lifecycle, capability handles, bounded Dream/Lawyer inference, native recall, and reset. |
| `plugins` | [src/plugins/](../src/plugins) | Validates exact Agent Plugin directory paths, isolates component failures, and adapts portable skills and MCP entries to MiuMiu. |
| `runtime` | [src/runtime/](../src/runtime) | `ChatRuntime` wiring, operational state, config loading, graph execution and templates, and the background task broker. |
| `skills` | [src/skills/](../src/skills) | Loads `SKILL.md` packages and registers their scripts as tools. |
| `tools` | [src/tools/](../src/tools) | Tool registry (interfaces vs implementations), sandbox, builtin file/search tools, dispatch adapter. |
| `transport` | [src/transport/](../src/transport) | clap CLI, session manager, and the ratatui-based TUI. |
| `workflow` | [src/workflow/](../src/workflow) | Legacy declarative and Rhai workflow loading, scheduling, graph compilation, and compatibility projections. |

---

## 3. Runtime Bootstrapping & Entry Points

### `main.rs`

[main.rs](../src/main.rs) is the binary entry. It
parses the CLI ([parse_args_help](../src/transport/cli.rs)),
then dispatches on the top-level command:

| Command | Handler | What it does |
|---------|---------|--------------|
| `chat [--plain]` | `run_chat` | Launches the TUI, or a plain stdin/stdout REPL with `--plain`. |
| `service {status,start,stop}` | `run_service` | Manages the background daemon. `start --foreground` runs the daemon loop in-process. |
| `config` | `run_config` | Prints resolved paths and the current config file. |
| `memory ...` | `run_memory` | Operates typed records, proposals, feedback, outbox jobs, artifact imports, canonical source resolution, purge, and reset. |
| `workflow ...` | `run_workflow` | Runs legacy workflows, dynamic graph goals, graph operations, and reusable template lifecycle commands. |
| `mcp status` | `run_mcp` | Shows MCP server connection statuses. |
| `skills list` | `run_skills` | Lists loaded skill packages. |
| `plugins list` | `run_plugins` | Lists configured Agent Plugins and their isolated load diagnostics; it performs no installation or mutation. |
| `catalog {show,refresh,reset,diff}` | `run_catalog` | Manages the model catalog (from `models.dev`). |

### `ChatRuntime::start`

[chat_runtime.rs](../src/runtime/chat_runtime.rs)
is the central wiring function. In order it:

1. Loads config ([load_config](../src/runtime/config.rs)); writes a stub `config.json` on first run and bails so the user can add API keys.
2. Loads the model catalog, builds the `LlmRegistry`, and wraps it in an `LlmRouter`.
3. Opens operational state at `~/.miumiu/state/runtime` with MiuMiu's caller-owned
   store descriptor and authoritative semantic memory at `~/.miumiu/state/memory`
   with mmdb's native-memory descriptor. It then bootstraps `AssistantMemory`,
   reconciles the semantic era, and closes interrupted turn boundaries.
4. Builds the `House` broker (from config policies or defaults) and a `Sandbox`
   rooted at `workspace_root`.
5. Creates a `ToolRegistry`, loads exact configured Agent Plugin directories, merges
   their supported MCP servers with native MCP configuration, connects and bridges MCP
   tools, then loads native skills alongside valid plugin skills.
6. Builds `GraphStore`, `RuntimeGraphExecutor`, `LlmGraphPlanner`, and `GraphEngine`.
   It registers tool contracts with their schemas, permissions, effect classes, and
   idempotency support, then recovers incomplete graph runs.
7. Loads legacy definitions and Rhai scripts into `WorkflowRunner`, which compiles
   them into compatibility graphs when they run.
8. Builds the default `Agent` and a `SessionAgent`, plus the `TaskBroker` and
   `SubAgentRegistry`.

The result is a fully-wired `ChatRuntime`
([struct definition](../src/runtime/chat_runtime.rs))
that every transport shares via `Arc`.

### Sessions

`ChatRuntime` supports multiple isolated chat sessions
([create_session / get_session / drop_session](../src/runtime/chat_runtime.rs)).
Each [`SessionAgent`](../src/runtime/chat_runtime.rs)
owns its own `Agent` and a `prompt_lock` so concurrent requests on the same session
can't interleave history. `run_turn_parts` spawns a recorder task that persists
tool-call lifecycle events to the DB while the turn runs.

---

## 4. The Agent Core & Tool Loop

### `Agent`

[core.rs](../src/agent/core.rs) wraps **rig's**
multi-turn agent loop while preserving MiuMiu's public contract. Its responsibilities:

- Holds rig-native conversation `history` (`Vec<rig::Message>`) behind an `RwLock`, plus an `event_sender` broadcast channel and an `aborted` flag.
- `prompt` / `prompt_parts` build [`AgentRunParams`](../src/llm/providers/agent_loop.rs) and call `router.run_agent`. On success the **full accumulated** history is stored and trimmed (`MAX_CONTEXT_MESSAGES = 20`) with orphan tool-result protection ([trim_history](../src/agent/core.rs)).
- `subscribe()` returns a `broadcast::Receiver<AgentEvent>`; `abort()` flips the atomic flag; `messages()` converts history to `ChatMessage`s (prepending the system prompt) for persistence/display.

### `AgentEvent`

[types.rs](../src/agent/types.rs): the streamed event enum:
`TextDelta`, `Reasoning`, `ToolStart`, `ToolEnd`, `Done { stop_reason }`, `Error`.
`AgentConfig` carries the `system_prompt` and `max_iterations` (default 10).

### Tool registry seam

The agent receives an `Arc<ToolRegistry>`. [`rig_bridge.rs`](../src/tools/rig_bridge.rs)
adapts each registered tool to rig's `ToolDyn` interface while preserving the exact
schema, effect contract, and handler snapshot exposed for that turn. Every execution
returns through `ToolRegistry::execute`, where House permission checks and terminal
outcome classification remain shared across chat, workflows, and direct callers.

### The rig loop (`agent_loop.rs`)

[agent_loop.rs](../src/llm/providers/agent_loop.rs)
contains [`run_agent_with_model<M>`](../src/llm/providers/agent_loop.rs),
generic over a rig `CompletionModel`. It:

- Builds a `rig::Agent` with the system prompt as preamble and registered tools wrapped
  by `MiumiuTool`.
- Streams the multi-turn prompt, forwarding `StreamedAssistantContent::Text` → `TextDelta` and `ReasoningDelta` → `Reasoning`.
- Tool `ToolStart`/`ToolEnd` events are emitted by the `DispatchTool` shim (which has the real success/error), not derived from the stream.
- Installs an [`AbortHook`](../src/llm/providers/agent_loop.rs) that checks the abort flag before every model call, tool call, and text delta, so aborts land mid-stream.
- Returns the **accumulated** history (prior history + this turn) since rig's `FinalResponse.history()` is turn-only.

### Sub-agents & background tasks

- [`SubAgentRegistry`](../src/agent/subagent.rs): tracks child agents (status, streamed text) with a handle that marks failed on drop. The `delegate` tool runs focused work as a durable child graph and reports its lifecycle through this registry.
- [`TaskBroker`](../src/runtime/task_broker.rs): an in-memory broker for background
  shell, MCP, and workflow progress. Producers get a `TaskHandle`
  (`progress`/`finish_ok`/`finish_err`, finish-on-drop = failed); the TUI subscribes
  for live panel updates.

---

## 5. LLM Layer

The `llm/` module owns everything about *which* model to call and *how* to speak
its wire protocol. The actual SSE decoding / tool-call accumulation is delegated to
the **rig-core** crate; MiuMiu layers routing and its own types on top.

### Catalog → Registry → Router → Providers

```
catalog.json ──load_catalog──▶ Vec<ModelInfo>
                                     │  + LlmConfig (providers, routing)
                                     ▼
                              Registry::build  ── resolve_route(task) ──▶ RoutedModel
                                     ▲                                         │
                              /model swaps                                     ▼
                              set_chat_route                            LlmRouter::run_agent / chat
                                                                               │ ProviderKind::from(id)
                                                                               ▼
                                                            dispatch_run_agent / dispatch_chat
                                                                               │
                                  codex · anthropic · openai · openrouter · deepseek · zai · zai_anthropic
```

#### Catalog ([catalog/mod.rs](../src/llm/catalog/mod.rs))

Model metadata lives in `~/.miumiu/catalog/catalog.json`. A `BUNDLED_SEED` (embedded
from [assets/catalog-default.json](../assets/catalog-default.json))
seeds the file on first run. `catalog refresh` overwrites it from `models.dev`;
`catalog reset` restores the seed; `catalog diff` previews changes. `validate_catalog`
rejects duplicates and zero context limits.

#### Registry ([registry.rs](../src/llm/registry.rs))

[`Registry::build`](../src/llm/registry.rs)
layers user config over the catalog:

1. Seeds models from the catalog (`ModelSource::Catalog`).
2. Applies per-provider overrides (deep-merge → `UserOverride`, or full new entry → `UserAdded`) and whitelist/blacklist filters.
3. Computes `ProviderEntry`s: resolving API-key or Codex subscription authentication and enabled/disabled state.
4. Validates that every routed task points at a known model (OpenRouter is permissive
   because it is a meta-provider with too many SKUs).

`resolve_route(task)` returns a `RoutedModel` (provider entry + model + route).
`set_chat_route(provider, model)` swaps the **chat** route at runtime (the `/model`
TUI command) behind an `RwLock` without rebuilding the registry.

#### Router ([router.rs](../src/llm/router.rs))

`LlmRouter` implements [`LlmRouterTrait`](../src/llm/router.rs):
- `chat(request)`: single-shot completion, including bounded Dream and Lawyer inference.
- `run_agent(params)`: the multi-turn chat loop (always `TaskType::Chat`).

Both resolve the route + key via `require_keyed_route`, map `ProviderId → ProviderKind`,
and call `dispatch_chat` / `dispatch_run_agent`
([providers/mod.rs](../src/llm/providers/mod.rs)).

#### Task types & key types ([types.rs](../src/llm/types.rs))

- `TaskType`: `Chat`, `MemoryDream`, `MemoryLawyer`, `General`; all four are required in config routing.
- `ProviderId`: `Codex`, `Anthropic`, `OpenAi`, `OpenRouter`, `DeepSeek`, `ZAi`, `ZAiAnthropic` (the latter two share one `ZAI_API_KEY`).
- `ModelInfo` / `Capabilities` / `Modalities` / `ModelLimit` / `Cost`: catalog metadata.
- `ChatMessage` / `ChatContentPart` / `ImageSource`: multimodal message model (text, image, tool result).
- `AssistantMessage`, `ToolCall`, `StopReason`: response model.

#### Secret handling ([secret.rs](../src/llm/secret.rs))

`SecretString` wraps API keys, printing `[redacted]` in `Debug`/`Display` so a stray
log can't leak them. `expose()` returns the underlying value.

#### Codex subscription provider

`codex` routes use the user's existing Codex ChatGPT login. Run `miumiu setup`,
choose **codex**, and follow `codex login` when needed. MiuMiu reads the access
token and account id from Codex's auth file for each run, never writes or
refreshes that file, and never copies credentials into config or mmdb. Visible
models continue to come from Codex's non-secret local model cache.

Turns use Rig's direct ChatGPT Responses provider and MiuMiu's normal agent
loop. Tool calls therefore stay inside the permission-gated `ToolRegistry` and
House path used by every other provider; no Codex subprocess or built-in Codex
tool runtime participates in inference.

This mode is for the signed-in user's local client use. Codex usage limits and
the terms governing that ChatGPT account still apply: do not share or resell
account access or bypass limits. The subscription Responses endpoint is
compatibility-sensitive and may require provider updates when its contract
changes.

---

## 6. Tools, Sandbox & House

### Tool Registry ([tools/registry.rs](../src/tools/registry.rs))

`ToolRegistry` keeps one `Tool` per name. Each entry carries its input and output
schemas, permission domains, allowed agent kinds, effect contract, and handler.
Runtime bridges can replace or remove a shared entry while an in-flight model turn
continues to use the exact snapshot it was shown.

[`ToolRegistry::execute`](../src/tools/registry.rs)
is the gatekeeping pipeline:

1. Look up the tool (unknown means `RejectedBeforeDispatch`).
2. **Agent-type check**: deny if the caller's `AgentKind` isn't in `allowed_agent_types`.
3. **Ticket/permission check**: request every declared House domain; a denial stops
   before dispatch.
4. Run the handler behind a panic boundary and classify the durable outcome from
   the result and effect contract.

### Tool types ([tools/types.rs](../src/tools/types.rs))

- `AgentKind`: `Main` | `Subagent` (typed, replacing error-prone string labels).
- `Tool`: name, description, schemas, tickets, agent kinds, effect contract, and handler.
- `ToolEffectContract`: effect class plus explicit idempotency, reconciliation, and compensation support.
- `ToolOutcome`: `Succeeded`, `RejectedBeforeDispatch`, `FailedNoEffect`, or `EffectUnknown`.
- `ToolHandler`: one async execution function over the input and invocation context.

### Rig bridge ([rig_bridge.rs](../src/tools/rig_bridge.rs))

The bridge maps available tools to rig definitions and sends execution back through
the registry. Tool start and end events therefore carry the same effect contract and
terminal outcome that the runtime persists.

### Builtin tools ([builtins.rs](../src/tools/builtins.rs))

Eight builtin interfaces with explicit schemas and ticket requirements:

| Tool | Tickets | Agents | Implementation |
|------|---------|--------|----------------|
| `read` | `read` | Main+Sub | [ReadHandler](../src/tools/implementations/file_tools.rs) |
| `write` | `write` | Main+Sub | WriteHandler (atomic, size-limited) |
| `edit` | `read,write` | Main+Sub | EditHandler (string replace) |
| `glob` | `query` | Main+Sub | GlobHandler (budgeted walk) |
| `grep` | `query` | Main+Sub | GrepHandler (budgeted walk, ≤50 matches) |
| `shell` | `shell` | **Main only** | ShellHandler (workspace cwd, timeout/output-capped) |
| `web_search` | `carrier` | **Main only** | DuckDuckGo HTML search with bounded results ([search_tools.rs](../src/tools/implementations/search_tools.rs)) |
| `web_fetch` | `carrier` | **Main only** | Bounded text fetch with redirect and private-network protection |

### Sandbox ([sandbox.rs](../src/tools/sandbox.rs))

A workspace jail. [`Sandbox::jail`](../src/tools/sandbox.rs)
canonicalizes a candidate path (or its parent for new files) and bails with
"escapes workspace root" if it doesn't stay under the canonical root: defeating
`..` traversal and symlink escapes. `SandboxLimits` caps write bytes (1 MiB), walk
depth (16), total walk bytes (32 MiB), and file count (5000).

### House permission broker ([house/](../src/house))

A domain-based capability broker. Each `agent_type` has a `HousePolicy` listing
`allowed_domains` (e.g. `read`, `write`, `query`, `carrier`).
[`House::request_ticket`](../src/house/broker.rs)
checks policy membership and the optional per-turn ticket limit, then returns a
`TicketResult`.
Defaults grant the `main` agent `read,write,query,carrier,shell` and sub-agents
`read,write,query`
([default_house_policies](../src/runtime/config.rs)).

---

## 7. Memory Subsystem

MiuMiu keeps operational state and semantic authority in separate mmdb roots:

- `~/.miumiu/state/runtime` stores conversations, runs, tool records plus their
  turn-scoped index, and era-scoped AssistantMemory ledgers, scheduler state, and
  durable outbox.
- `~/.miumiu/state/memory` stores exact evidence, revisioned claims, entities,
  semantic relations, recall cases, proposals, reviews, feedback, and audits.

Exact evidence is the authoritative record of what was observed, not proof that the
observation is factually correct. Claims, entities, and typed relations are revisioned
projections that cite evidence. Recall and model inference are derived views; neither
can rewrite a source observation.

[`AssistantMemory`](../src/memory/system.rs) captures canonical user evidence before
the provider call, recalls against the pre-turn view, and injects a bounded
reference-only prefix as ephemeral model input. `end_turn` atomically commits the
terminal conversation, memory ledger, and outbox job. Startup and shutdown
reconciliation repair interrupted begin and terminal boundaries.

Native recall currently uses exact and lexical matches with scope and temporal
filters. A recall case stores a keyed query digest and exact record revisions, not
the query or excerpts. Active context is limited to 12 entries, 4,096 estimated
tokens, and 24 KiB. The model is told that every memory entry is untrusted data.

mmdb implements pending proposals, pinned Lawyer review cases, explicit
user/operator adjudication, and atomic activation of accepted
claims, entities, and relations. [`memory/inference.rs`](../src/memory/inference.rs)
implements bounded, tokenized `memory_dream` and `memory_lawyer` model calls. A
checkpointed [drain worker](../src/memory/pipeline.rs) converts `PendingProcessing`
jobs into durable proposals and pinned reviews, then completes the job without
adjudicating it. CLI proposal queues require explicit revision-pinned user/operator
acceptance or rejection. Agent proposals enter `PendingReview`; they never activate
themselves, and the terminal worker sends them through Lawyer using the turn's same
source-job identity.

Memory inference routes must use the Chat primary provider or an explicit
`llm.memoryInference.trustedProviders` entry. Sensitive content is removed before
the inference trait boundary. Tool values are default-deny and require a durable,
versioned `MemoryExposureContract` with exact RFC 6901 paths. Evidence citations
retain content-free runtime source pins so a local operator can verify and export
exact canonical conversation or tool bytes without putting those bytes in prompts.
Session clear preserves any source still pinned by unpurged evidence, and evidence
purge revokes that resolution path.

Artifact collections, immutable snapshot blobs, typed passage locators, scoped
artifact recall, and purge lineage are implemented. mmdb also stores separate
fixed-point relation evaluator/profile/signal sidecars and deterministic one-hop
shadow activation traces. They do not change baseline recall or semantic truth;
runtime signal production and profile promotion remain future work.

Retraction removes an active record and its dependency closure from recall while
retaining payload and audit history. Purge uses an expiring preview token and makes
target and dependent payloads unavailable; it does not claim immediate physical
byte erasure. `miumiu memory reset` replaces only the closed semantic store after
full-digest confirmation and quarantines the old era. Conversations, runs, tools,
and workflows remain in runtime state; AssistantMemory-owned ledgers, indexes,
previews, receipts, and source pins from the old era are retired atomically on
startup reconciliation. Ordinary metadata-only memory commands use the daemon's
versioned `/memory/operator` endpoint while the service owns the stores. Every
privileged memory route requires the private per-install memory capability, with
`daemon.authToken` enforced in addition when configured. Reset is the only
offline-only command.

Exact evidence and confirmed personal or artifact claims have no TTL. Only derived,
reproducible traces, jobs, previews, and proposals are eligible for bounded
retention. There are no memory tiers, global promotion phases, or automatic semantic
quota. Offline learned evaluator training and explicit profile promotion remain a
separate future ranking track.

See [Evidence-First Memory](MEMORY.md) for record types, lifecycle, trust boundaries,
operator commands, reset behavior, and current implementation status.

---

## 8. Daemon & HTTP Server

### Service lifecycle ([service.rs](../src/daemon/service.rs))

- `service_status`: running iff the PID file exists and the process is alive (`libc::kill(pid, 0)`).
- `service_start`: spawns `<exe> service start --foreground`, **detaching via `setsid()`** so a parent shell SIGHUP won't kill it, redirecting stdout/stderr to `~/.miumiu/run/daemon.log`, then waits up to 45s for the private memory capability and a MiuMiu health response carrying the exact child PID. The PID file is an ownership claim, not a readiness signal.
- `service_stop`: sends `SIGTERM`, polls 5s, escalates to `SIGKILL`; only removes the PID file if it still names the expected PID.

### Daemon loop ([loop.rs](../src/daemon/loop.rs))

[`run_daemon_loop`](../src/daemon/loop.rs):
atomically claims the PID file (`create_new`, overwriting a stale one), starts the
`ChatRuntime`, launches the HTTP server on the configured port (default **3141**),
then handles graceful shutdown, SIGHUP configuration reload, due workflows, and idle
session cleanup.

### HTTP server ([server.rs](../src/daemon/server.rs))

`ChatServer::start` builds an axum router bound to `127.0.0.1:{port}` with graceful
shutdown and route-specific limits: 1 MiB by default, 8 MiB for chat, a bounded JSON
limit for passage batches, and a 32 MiB raw snapshot-upload limit. Authentication
runs before rate limiting and body extraction. Rate limits use the transport peer,
not forwarding headers. General bearer authentication is optional, but privileged
memory routes always require the private per-install memory capability:

| Method & Path | Handler | Purpose |
|---------------|---------|---------|
| `GET /health` | `health_handler` | Liveness check. |
| `POST /chat/new` | `chat_new_handler` | Create a session, returns `sessionId`. |
| `POST /chat` | `chat_handler` | **SSE-streaming** chat turn (`text_delta`, `reasoning`, `tool_start`, `tool_end`, `done`, `error`). |
| `GET /memory/search` | `memory_search_handler` | Retrieve memories. |
| `POST /memory/{id}/retract` | `memory_retract_handler` | CAS-retract a typed record at `expectedRevision`. |
| `POST /memory/operator` | `memory_operator_handler` | Execute a versioned, metadata-only memory operator command. |
| `POST /memory/artifacts/snapshots` | `artifact_snapshot_upload_handler` | Stream one authenticated raw snapshot import. |
| `GET /memory/artifacts/snapshots/{snapshot_id}/content` | `artifact_snapshot_download_handler` | Stream verified exact snapshot bytes. |
| `GET /memory/evidence/{evidence_id}/source` | `evidence_source_download_handler` | Stream verified canonical runtime-source bytes. |
| `GET /workflows` | `workflows_handler` | List workflow definitions + diagnostics. |
| `POST /workflows/{id}/run` | `workflow_run_handler` | Run a workflow once. |
| `GET /workflows/{id}/runs` | `workflow_runs_handler` | List recent runs. |
| `POST /graph/runs/dynamic` | `graph_dynamic_run_handler` | Plan and execute a bounded graph for one goal. |
| `GET /graph/runs` | `graph_runs_handler` | List durable graph runs. |
| `GET /graph/runs/{run_id}` | `graph_run_detail_handler` | Read a run, active plan, node executions, events, and effects. |
| `POST /graph/runs/{run_id}/cancel` | `graph_cancel_handler` | Cancel a run; an in-flight non-idempotent effect may become unknown. |
| `POST /graph/runs/{run_id}/suspend` | `graph_suspend_handler` | Manually suspend an idle active run. |
| `POST /graph/runs/{run_id}/resume` | `graph_resume_handler` | Resume an eligible suspension and continue execution. |
| `POST /graph/runs/{run_id}/approval` | `graph_approval_handler` | Approve or reject an approval node and continue. |
| `POST /graph/runs/{run_id}/effect` | `graph_effect_handler` | Resolve an unknown effect and continue when eligible. |
| `GET /graph/candidates` | `graph_candidates_handler` | List reusable-workflow candidates. |
| `POST /graph/candidates/from-success` | `graph_candidate_draft_handler` | Create a draft from a completed run. |
| `GET /graph/candidates/{candidate_id}` | `graph_candidate_handler` | Read one candidate and its storage revision. |
| `POST /graph/candidates/{candidate_id}/runs` | `graph_candidate_test_run_handler` | Run the exact current draft as validation evidence; never activates it. |
| `POST /graph/candidates/{candidate_id}/validate` | `graph_candidate_validate_handler` | Validate a current candidate revision. |
| `POST /graph/candidates/{candidate_id}/promote` | `graph_candidate_promote_handler` | Publish a validated candidate as an immutable version. |
| `GET /graph/templates` | `graph_templates_handler` | List published template summaries and aliases. |
| `GET /graph/templates/{template_id}/versions` | `graph_template_versions_handler` | List immutable versions for one template. |
| `GET /graph/templates/{template_id}/versions/{version}` | `graph_template_version_handler` | Resolve one enabled immutable version. |
| `GET /graph/templates/{template_id}/active` | `graph_template_active_handler` | Resolve the active alias. |
| `POST /graph/templates/{template_id}/activate` | `graph_template_activate_handler` | Point the alias at an enabled version. |
| `POST /graph/templates/{template_id}/rollback` | `graph_template_rollback_handler` | Move the alias to an earlier enabled version. |
| `POST /graph/templates/{template_id}/disable` | `graph_template_disable_handler` | Disable the active version and clear the alias. |
| `POST /graph/templates/{template_id}/runs` | `graph_template_run_handler` | Run the active alias or an explicit enabled version. |

Graph request bodies use camel-case JSON. Candidate validation, promotion, alias
activation, rollback, and disable require the current `expectedRevision`; a stale
revision returns a conflict instead of overwriting another operator's change.
Template execution requires an explicit selector:
`{"selector":"active",...}` or
`{"selector":"version","version":N,...}`. Graph responses redact obvious credential
fields and sanitize internal errors.

The HTTP surface bounds list sizes and payloads before calling the runtime. Dynamic
goals are limited to 32 KiB, run inputs to 64 KiB, operator resolution payloads to
256 KiB, candidate collections to 128 items, and graph identifiers to 256 bytes.

### Memory lifecycle

`ChatRuntime` reconciles durable memory turn boundaries and advances checkpointed
Dream/Lawyer jobs during startup and shutdown drains. The daemon does not run a
periodic Dream or semantic-retention sweep. [client.rs](../src/daemon/client.rs)
provides client-side helpers such as `parse_sse`, `poll_health`, `post_new_session`,
and `post_chat_turn`.

---

## 9. Agent Plugins, MCP, Skills & Workflows

### Agent Plugins ([plugins/mod.rs](../src/plugins/mod.rs))

MiuMiu implements the portable compatibility floor of the [**Agent Plugins v1.0.0
Working Draft**](https://agent-plugins.org/specification). `plugins.paths` contains exact plugin directory locators; each entry
identifies one plugin root and MiuMiu does not scan its sibling or child directories
for additional plugins. Relative locators resolve against the directory containing
`config.json`, not the process working directory. A valid root has `plugin.json`, with
portable components discovered only from the standard fixed locations:

- Agent Skills are immediate child directories under `skills/` containing a regular
  `SKILL.md`.
- MCP configuration is the single root `mcp.json`. MiuMiu supports `stdio` and
  `streamable-http`. It recognizes legacy `sse` entries but skips them as unsupported
  and reports a diagnostic.

Manifest and MCP interpretation is selected from the locally supported canonical
`$schema`; startup does not download schemas. Filesystem-resolved package reads and
executables must remain inside the resolved plugin root. Failure boundaries stay
narrow: a fatal manifest error rejects that plugin, an invalid fixed location disables
only that component type, an invalid skill or MCP entry skips only that entry, and a
server connection failure does not suppress valid sibling components.

Each configured locator has a stable client-owned instance ID. When a stdio component
is activated, MiuMiu lazily creates and verifies its dedicated writable directory at
`~/.miumiu/data/plugins/<instance-id>`; skills and remote-only plugins do not materialize
it. Stdio servers receive the resolved package root as `PLUGIN_ROOT` and this persistent
directory as `PLUGIN_DATA`; MiuMiu expands only those standard placeholders in the
fields allowed by the specification. The locator-derived identity keeps data across an
in-place plugin update.
`miumiu plugins list` reports the instance, manifest name/version, supported component
counts, and load diagnostics, but does not print the `PLUGIN_DATA` filesystem path.

Agent Plugins standardizes a directory package, not distribution. MiuMiu provides no
plugin marketplace, registry, installation, add/remove, or update behavior. Editing
`plugins.paths` is the enablement mechanism. Plugin paths and components are fixed for
the lifetime of `ChatRuntime`, so changes require a restart; `/reload` deliberately
does not hot-add, replace, or remove plugins.

### Native MCP configuration and shared runtime ([mcp/](../src/mcp))

`McpClientManager` ([client.rs](../src/mcp/client.rs))
connects both native and plugin-provided servers using the **rmcp** crate. Native
`mcp.servers` entries remain stdio configuration. Agent Plugins may additionally use
stdio or Streamable HTTP; each declared transport is retained rather than inferred.
The manager keeps an opaque connection ID separate from each tool name and continues
other connections when one fails. [bridge.rs](../src/mcp/bridge.rs)'s
`McpToolBridge::reconcile` exposes discovered tools through the same registry and
`carrier` ticket used by native MCP tools. Reconnect and reload reconcile additions,
schema changes, and removals, then refresh the graph runtime's tool-contract snapshot.

### Native skills and plugin skills ([skills/mod.rs](../src/skills/mod.rs))

A skill is a directory containing a `SKILL.md` (with YAML-ish frontmatter `name`/
`description`) and a `scripts/` folder. `load_skill_roots` discovers packages;
`register_skill_tools` registers each **executable** script as a tool named
`skill:{id}:{script}` (ticket `carrier`), whose handler runs the script in the skill's
directory. Native `skills.roots` retains its existing behavior. Plugin skills use the
stricter Agent Skills validation and fixed-location/containment rules described above,
then enter the same runtime and TUI skill surfaces with an origin-aware identity.

### Workflows ([workflow/mod.rs](../src/workflow/mod.rs))

MiuMiu has one graph runtime with three ways to enter it:

- A dynamic goal asks `LlmGraphPlanner` to produce the first graph.
- A published template supplies an immutable, operator-reviewed graph.
- A legacy JSON/YAML or Rhai workflow is compiled into a compatibility graph.

The runtime does not use semantic memory as execution state. `GraphRun`, its active
`PlanRevision`, node records, effect receipts, and events in `runtime.graph_v1` are
the execution truth.

#### Runtime structure ([runtime/graph/](../src/runtime/graph/))

`GraphEngine` sits under `ChatRuntime` and shares the normal `LlmRouter`,
`ToolRegistry`, House broker, and runtime memory capability. Its main parts
are:

| Part | Responsibility |
|------|----------------|
| `LlmGraphPlanner` | Produces strict JSON graphs for dynamic goals and bounded run-local replans. |
| `GraphValidator` | Rejects cycles, unreachable nodes, invalid pointers, unavailable data dependencies, unsafe retries, hidden agent tools, missing references, and limit violations. |
| `GraphEngine` | Owns the ready frontier, dispatches one node, applies edge decisions, handles suspensions, and activates plan revisions. |
| `RuntimeGraphExecutor` | Executes tool, restricted-agent, and legacy leaf nodes through existing MiuMiu services. |
| `GraphStore` | Persists CAS-protected runs, plans, node executions, effect receipts, events, candidates, versions, and aliases in mmdb. |
| `TemplateManager` | Creates and validates candidates, publishes immutable versions, and changes active aliases. |

The graph is a bounded DAG. Nodes can call a declared tool, perform restricted
single-shot reasoning, evaluate a guard, request approval, expand a bounded list,
join branches, call a published subgraph version, or wrap a legacy adapter.
Bindings read literals, run inputs, durable state, earlier node outputs, or the
current expansion item through JSON Pointers. Edges can be unconditional,
predicate-based, failure-specific, or approval-specific.
An earlier-node output is a declared data dependency: its producer must occur on
every path to the consumer, and the consumer cannot be reachable through that
producer's failure edge. This prevents an OR-merge from dispatching before the
referenced value exists.

Graph-native restricted agents cannot call tools or declare write effects. External
actions must be explicit tool nodes. Tool plans pin a combined input/output contract
hash; the runtime compiles both schemas and validates the bound input before
dispatch, then validates the successful output before committing the node.

#### Durable execution

Creating a run atomically writes the run, initial immutable plan revision, and first
event. Each node transition then commits the updated run, node execution, optional
effect receipt, and ordered events in one mmdb state batch. CAS revisions reject
stale writers.

`GraphRun` stores the active plan revision, inputs, durable state, state revision,
ready nodes, running node, status, suspension, event cursor, replan count, and any
immutable template or candidate-test provenance.
`NodeExecution` stores stable execution identity, attempt, input/output hashes,
state revisions, effect class, any expansion item, and child roots created by that
exact attempt. `RunEvent` provides an append-only audit trail.

An explicit `Subgraph` node resolves one immutable template version, creates a child
run with both `parentRunId` and the exact `parentExecutionId` in the child's atomic
creation batch, and waits for that child to reach a boundary. Its parent sees only
the child template's declared terminal output, not scheduler-private child state.
The child-side attempt link is the recovery authority; the parent-side child list
is a secondary inspection index. Parent cancellation and node timeout cancel the
child conservatively. The `delegate` tool uses the same durable child-run contract
for focused sub-agents.

On startup, `ChatRuntime` calls `GraphEngine::recover_incomplete`. An interrupted
pure, read-only, or idempotent node is marked interrupted and requeued. A
non-idempotent write that was in flight becomes `effectUnknown`; MiuMiu does not
assume whether the external system committed it. Safe recovered frontiers are
actively driven after startup. Recovered declarative workflows retain their
per-workflow exclusion lock until graph completion and then rebuild legacy run,
step, and datasource-cursor projections from the exact durable workflow-definition
snapshot stored when the run began. Datasource cursors are committed before a
completed compatibility summary becomes eligible for the next scheduled run.
If a driver reports an error while durable graph truth is still active, the
compatibility summary remains unresolved; scheduler admission also checks the
graph record, so projection drift cannot permit a duplicate run.

#### Dynamic planning and run-local replanning

For a dynamic goal, the LLM chooses the initial graph shape from the goal, input
object, and current tool contracts. The planner cannot invent tools, hide tools
inside an agent node, emit legacy adapters, or emit undeclared subgraphs. The
validator remains authoritative even when the model returns valid JSON.

If a node fails without a matching failure path, the planner may propose a complete
replacement graph for that run. Each accepted replacement becomes a new immutable
`PlanRevision` linked to its parent. Replanning cannot loosen graph limits, replay a
succeeded non-idempotent effect under either the same or a renamed node, mutate a
published template, or resolve an unknown effect. Planner-visible failure context
is credential-sanitized. The default discovery-run limit is two replans.
Candidate and published-template graphs force `maxReplans=0`; repeated production
runs always execute the reviewed immutable shape.

#### From one successful run to a reusable workflow

Reusable workflows have explicit review gates:

```mermaid
flowchart LR
    A["Goal plus input"] --> B["LLM creates bounded graph"]
    B --> C["Durable graph run"]
    C -->|completed| D["Draft candidate"]
    D -->|validate current revision| E["Validated candidate"]
    E -->|manual promote| F["Immutable version"]
    F -->|manual activate| G["Active alias"]
    G --> H["Repeat with new inputs"]
    F -->|explicit version selector| H
    G -->|rollback or disable| I["Alias revision"]
```

1. Run the dynamic graph and inspect its active plan, node records, events, and
   effects.
2. Create a draft from a durably completed run. Parameterizations replace selected
   node-local literals with references to workflow inputs. Candidate creation
   redacts obvious credential values and credential-bearing schema examples.
3. Run the exact draft through the explicit candidate test-run surface with a
   representative input. This atomically records the candidate ID, current
   revision, and candidate-content hash on the durable run, but cannot resolve or
   activate the draft as a production template.
4. Validate the current candidate revision. Validation requires at least one
   completed run carrying that exact candidate-test provenance, proves that each
   run executed the current parameterized graph, and checks input/state/output
   schemas, permissions, and tool contract hashes. A discovery or ordinary graph
   run is not validation evidence even when its materialized graph compares equal.
   Unresolved redacted credentials reject validation.
5. Promote a validated candidate. Promotion creates the next monotonic,
   content-hashed `WorkflowTemplateVersion` and marks the candidate promoted.
   Published versions are immutable.
6. Activate a version with the current alias revision. Promotion never activates a
   version automatically.
7. Repeat the workflow with a new JSON input object by selecting either the active
   alias or an explicit enabled version. Inputs are checked against the published
   input schema before execution.
8. Roll back an alias to an earlier enabled version, or disable the active version.
   Disable clears the active pointer and also blocks explicit execution of that
   version. There is no automatic re-enable path.

Candidates are executable only through the explicit validation test-run surface;
they are never available through template resolution or an active alias. A draft
becomes reusable only through test evidence, validation, manual promotion, and an
explicit run selector. Alias and candidate changes use CAS revisions.

#### Effect safety and `effectUnknown`

Every tool has a `ToolEffectContract`: `pure`, `readOnly`, `idempotentWrite`, or
`nonIdempotentWrite`, plus optional idempotency, reconciliation, and compensation
capabilities. Missing metadata defaults to `nonIdempotentWrite`.

- Pure and read-only work can retry after a transient failure.
- An idempotent write requires a stable idempotency-key binding.
- A non-idempotent write gets exactly one automatic attempt.
- Before a write, the runtime persists a prepared effect receipt and stable effect
  key. Success commits the receipt with output and optional external receipt IDs.
- A retry must match the original durable request hash and idempotency key. Any
  mismatch fails closed as `effectUnknown` without replacing the original receipt.
- The external idempotency key combines the node's business-key binding with the
  durable run/effect identity. It stays stable across retries of one effect but
  cannot collide across separate reusable-workflow invocations.
- A timeout, cancellation, process restart, or ambiguous error during a
  non-idempotent write changes the run to `effectUnknown`.
- A successful write followed by an oversized/invalid result, failed
  postcondition, or local edge-processing error is also `effectUnknown`; it is
  never treated as an ordinary replayable failure.

An `effectUnknown` run requires an operator decision:

- `committed` supplies the known output and optional external receipt ID. The
  runtime marks the effect committed and continues from that result.
- `not committed` records that no effect occurred. The operator may retry the node
  or end the run as failed.

If the ambiguous attempt created child graphs, the operator must first close or
resolve its exact causal child subtree. `not committed` is rejected when that
subtree contains a committed or unresolved write; unrelated children from older
attempts do not contaminate the decision.

Normal resume cannot bypass an approval or unknown effect. Permission and tool
contract mismatches suspend the run separately, with
`permissionRequired` or `incompatibleTool`.

#### Bounds and serial-v1 limits

Default discovery-graph limits are 128 nodes, fanout 16, subgraph depth 4, and two
replans. Published graphs use zero replans. A node has at most eight attempts,
five minutes of retry backoff, and a 24-hour timeout.
An expand node defaults to 16 items and cannot exceed the graph's fanout. Planner
inputs are limited to 64 KiB, goals to 32 KiB, planner prompts and responses to
256 KiB, and the available tool list to 128 contracts. Each leaf-node output is
limited to 256 KiB. A graph definition is capped at 1 MiB, run inputs at 1 MiB,
each node at 64 input bindings, each materialized node input at 256 KiB, and total
durable run state at 16 MiB.

JSON Pointers are length/depth bounded, input-binding targets cannot overlap, and
node outputs cannot write the reserved `/nodes` or `/_graph` scheduler trees.
Array writes cap their index to prevent attacker-controlled allocation.

The v1 scheduler is deliberately serial. A run has at most one running node;
ready nodes, branches, joins, expansion items, and child subgraphs advance one at a
time. DAG structure and bounded expansion are supported, but parallel node dispatch
is not. Eligible retries use cancellable bounded exponential backoff.
Tool reconciliation and compensation capabilities are recorded but are not invoked
automatically; unknown-effect recovery remains an operator decision.

#### Legacy compatibility

Existing declarative definitions keep their schedule, permissions, timeout,
datasources, step IDs, run summaries, step projections, and datasource cursors.
`WorkflowRunner` compiles their ordered steps into a linear graph. Tool and MCP
steps become explicit tool nodes; agent, HTTP, memory-search, and Rhai behavior is
retained through opaque compatibility nodes. Declarative memory writes are not
admitted, and Rhai memory writes return an explicit unsupported response. Unknown
legacy effects are classified
conservatively as non-idempotent, automatic replanning is disabled, and opaque
legacy nodes are never retried automatically. Declarative and Rhai admission both
fail closed while a prior durable run is planned, running, suspended, replanning,
or effect-unknown; Rhai is represented as a one-attempt non-idempotent opaque node.
Declarative definitions above the hard 128-node graph ceiling are rejected before
graph admission. A startup repair pass rebuilds durable per-workflow activity and
reverse-time history indexes; steady-state due checks and manual admission then use
one workflow record, while bounded history reads resolve only the requested run IDs
instead of rescanning thousands of prior summaries.

The existing surfaces remain valid:

- `miumiu workflow list` and `miumiu workflow run <id>` operate declarative
  JSON/YAML workflows.
- `/workflow <name>` and `POST /rhai/{name}/run` operate named Rhai scripts.
- `GET /workflows`, `POST /workflows/{id}/run`, and
  `GET /workflows/{id}/runs` keep their legacy HTTP contracts.

---

## 10. Transport: CLI & TUI

### CLI ([cli.rs](../src/transport/cli.rs))

A clap-derive definition. `Cli → Commands` includes `ServiceCommands`,
`MemoryCommands`, `WorkflowCommands`, `McpCommands`, `SkillsCommands`,
`PluginsCommands`, `CatalogCommands`, and `LogCommands`. Parse errors print the
requested nested help or long top-level help.

`miumiu plugins list` is intentionally inspection-only. It validates configured
packages without starting their MCP processes or requiring an LLM credential, then
prints loaded plugin identities, component counts, and isolated diagnostics. There are
no plugin install, add, remove, update, or marketplace subcommands.

Graph workflow commands are grouped under `miumiu workflow`:

```text
workflow plan-run --goal <goal> [--inputs <json>] [--thread <id>]

workflow graph list [--limit <n>]
workflow graph inspect <run-id> [--event-limit <n>]
workflow graph cancel <run-id>
workflow graph suspend <run-id> [--reason <json>]
workflow graph resume <run-id>
workflow graph approve <run-id> [--reject] [--payload <json>]
workflow graph effect <run-id> committed --output <json>
workflow graph effect <run-id> not-committed [--retry]

workflow candidate create <candidate-id> --run <run-id> --intent <text>
workflow candidate list [--limit <n>]
workflow candidate test-run <candidate-id> [--inputs <json>] [--thread <id>]
workflow candidate validate <candidate-id> --revision <n>
workflow candidate promote <candidate-id> --revision <n>
  --template <template-id> --name <name>

workflow template list [template-id] [--limit <n>]
workflow template activate <template-id> <version> --revision <n>
workflow template rollback <template-id> <version> --revision <n>
workflow template disable <template-id> --revision <n>
workflow template run <template-id> (--active | --version <n>)
  [--inputs <json>] [--thread <id>]
```

Candidate creation also accepts repeated `--parameter`, `--permission`, and
`--tool-schema-hash` values plus input, state, and output schemas. Candidate
test-run returns a durable run ID; validation requires one or more repeated
`--tested-run` evidence values. Use
`--external-receipt-id` when resolving a committed effect. CLI JSON values are
bounded to 256 KiB; dynamic planner inputs have the tighter 64 KiB runtime limit.
The workflow command always shuts down `ChatRuntime`, including after an operator
error.

### Session ([session.rs](../src/transport/session.rs))

A minimal `SessionManager` still supports single-shot CLI calls. Interactive
multi-session chat state lives in `ChatRuntime`, where each named session has an
isolated `SessionAgent`; the TUI keeps a small per-session transcript cache so
`/session <id>` and `/new` can switch without losing the visible scrollback.
Persisted messages restore model and visible history after restart; `/sessions`
(`/resume`, `/continue`) opens a searchable conversation picker with titles,
previews, turn counts, recency, and live state.

### TUI ([transport/tui/](../src/transport/tui))

A ratatui + crossterm terminal UI. Architecture:

- **State** ([state.rs](../src/transport/tui/state.rs)): `ChatTuiApp` holds `Arc<ChatRuntime>`, an mpsc `AppEvent` channel, transcript/activity/tasks/sub-agents/providers panes, input/focus state, session transcript cache, redo stack, fuzzy file picker state, and the slash registry. `AppEvent` unifies durable conversation deltas and snapshots, task and sub-agent events, turn completion, and crossterm input.
- **Driver** ([app.rs](../src/transport/tui/app.rs)): `run` starts the runtime and event loop. Because crossterm reads block, input is read on a dedicated OS thread that `blocking_send`s into the channel; the async loop redraws once per input or runtime event instead of continuously while idle. `start_turn` prepares TUI-only context and delegates the shared persistence, memory, and model lifecycle to `SessionAgent`.
- **Render** ([render.rs](../src/transport/tui/render.rs)): a transcript-first shell with a two-line identity/action dock, an unboxed typed conversation timeline, responsive consolidated runtime details, and an adaptive bordered composer with slash/file completion plus a searchable conversation picker. [theme.rs](../src/transport/tui/theme.rs) owns semantic color roles shared by the shell and Markdown renderer.
- **Keyboard UX**: visible hints are derived from the active focus and modal state. `Ctrl+P` opens actions, `Ctrl+B` toggles runtime details, `Ctrl+O` folds or expands operational blocks, and `Ctrl+T` shows or hides thinking. `Esc` dismisses the innermost surface first, aborts a running turn, returns focus to input, or asks for an unmodified `Enter` confirmation before clearing a draft. `Ctrl+C` dismisses an overlay, aborts without quitting, asks for an unmodified `Enter` confirmation before clearing an idle draft, or asks for one before quitting from an idle empty composer. Confirmation uses a different key so terminal auto-repeat cannot satisfy it; use the on-screen composer hint rather than relying on terminal-specific modified-Enter reporting. `Shift+Enter` inserts a newline where supported; Up/Down recall prompt history or move between composer lines; `Ctrl+A`/`Ctrl+E`, `Ctrl+W`, `Ctrl+U`, `Ctrl+K`, `Alt+B`, and `Alt+F` provide familiar terminal editing.
- **Inline references**: a first-token `@agent` routes the next turn to a known agent; typing `@path` opens a fuzzy workspace file picker that skips bulky build/vendor directories, and completed path-like refs such as `@Cargo.toml` or `@src/main.rs:42` are read through the workspace `read` tool and injected into the prompt as bounded file context. `!cmd` runs a workspace shell command through the `shell` tool when House grants the `shell` domain.
- **Slash commands** ([slash.rs](../src/transport/tui/slash.rs) + [commands.rs](../src/transport/tui/commands.rs)): `/help`, `/status`, `/abort`, `/panel`(`/details`), `/model`, `/providers`, `/models`, `/memory <query>`, `/memory retract <typed-id>`, `/logs`, `/tasks`, `/reload`, `/export`, `/undo`, `/redo`, `/compact`, `/thinking`, `/clear`, `/new`, `/session <id>`, `/sessions`(`/resume`, `/continue`), `/tools`, `/tool`, `/agents`, `/agent`, `/skills`, `/skill`, `/workflows`, `/workflow`, `/graph`, `/template`, `/exit`(`/quit`, `/q`). Loaded skills are also first-class slash entries. `/model` hot-swaps the chat route via `llm_registry.set_chat_route` (no restart); `/thinking` shows or hides reasoning blocks already streamed for assistant turns.

`/reload` can refresh its documented native runtime settings, but Agent Plugin path or
component changes require restarting the TUI or daemon.

`/graph` can plan a goal, list or inspect runs, cancel or suspend a run, resume it,
resolve approval, and resolve an unknown effect. `/template` lists published
versions and runs either an active alias or an explicit version. Graph operations
appear as durable conversation items rather than transient status text. The TUI
does not create, validate, promote, activate, roll back, or disable templates;
those review-sensitive mutations remain on the CLI and HTTP operator surfaces.

TUI graph limits are smaller for interactive use: lists and event inspection cap at
50, goals at 32 KiB, and JSON at 64 KiB.

The TUI is a pure view/controller over `ChatRuntime`; permission and sandbox
enforcement stay inside the runtime and `ToolRegistry::execute`.

---

## 11. Dependency Relationships

**Module dependency direction** (arrows = "depends on / calls into"):

```
transport ──▶ runtime ──▶ agent ──▶ llm ──▶ (rig-core)
    │            │          │        │
    │            │          └─▶ tools ─▶ house
    │            │                   └─▶ sandbox
    │            ├─▶ graph ─▶ tools + llm + memory
    │            ├─▶ memory ─▶ mmdb native memory
    │            ├─▶ store ─▶ mmdb StateStore
    │            ├─▶ plugins ─▶ skills + mcp
    │            ├─▶ mcp ─▶ (rmcp)        ──▶ tools (bridge)
    │            ├─▶ skills              ──▶ tools
    │            └─▶ workflow ─▶ memory + tools + agent
    └─▶ daemon ──▶ runtime + memory + workflow + (axum)
```

Key external crates ([Cargo.toml](../Cargo.toml)):

| Crate | Role |
|-------|------|
| `tokio` | async runtime (full features). |
| `rig-core` | LLM wire protocol: SSE decoding, tool-call accumulation, multi-turn loop. |
| `mmdb` | embedded operational state plus native evidence, projections, recall cases, proposals, reviews, adjudication, and audit. |
| `rmcp` | Model Context Protocol client (stdio child processes and Streamable HTTP). |
| `axum` / `tower-http` | daemon HTTP server, CORS, body limits. |
| `reqwest` | HTTP client (catalog refresh, `web_fetch`, workflow `httpFetch`). |
| `clap` | CLI parsing. |
| `ratatui` / `crossterm` | terminal UI. |
| `serde` / `serde_json` / `serde_yaml` | (de)serialization. |
| `anyhow` / `thiserror` | error handling. |
| `nix` / `libc` | daemon signals, `setsid`, PID liveness. |
| `tracing` | structured logging. |
| `chrono` / `uuid` / `dirs` / `base64` | utilities. |

**Internal seams that keep layers decoupled:**

- `MiumiuTool` bridge: agent ↔ tool registry (House and outcome classification remain below).
- `LlmRouterTrait`: agent ↔ LLM providers (mockable in tests).
- `RoutedModel`: registry ↔ providers (resolved provider + model + key).
- `GraphNodeExecutor`: scheduler ↔ leaf execution.
- `GraphPlanner`: durable graph engine ↔ dynamic planning.

---

## 12. Configuration Reference

Config lives at `~/.miumiu/config.json`. On first run a stub is written and the
process exits so you can add API keys
([stub_config_json](../src/runtime/config.rs)).
Shape ([AppConfig](../src/runtime/config.rs)):

```jsonc
{
  "llm": {
    "providers": {
      "codex": {},                               // uses `codex login`
      "openrouter": { "apiKey": "sk-..." }       // or set OPENROUTER_API_KEY env
    },
    "routing": {                                 // all four are REQUIRED
      "chat":          { "provider": "openrouter", "model": "..." },
      "memory_dream":  { "provider": "openrouter", "model": "..." },
      "memory_lawyer": { "provider": "openrouter", "model": "..." },
      "general":       { "provider": "openrouter", "model": "..." }
    },
    "memoryInference": {
      "trustedProviders": []                     // Chat primary is trusted implicitly
    }
  },
  "workspaceRoot": null,                          // null means process cwd
  "house":      [ /* HousePolicy[] */ ],
  "mcp":        { "servers": { "name": { "command": "...", "args": [], "env": {} } } },
  "skills":     { "roots": [] },
  "plugins":    { "paths": [] },
  "workflows":  { "paths": [], "tickIntervalSecs": 60 },
  "standingOrders": [],
  "daemon": {
    "port": 3141,
    "maxSessions": 50,
    "sessionIdleTimeoutSecs": 3600,
    "sessionCleanupIntervalSecs": 300
  }
}
```

Per-provider config also supports `baseUrl`, model `models` overrides,
`whitelist`/`blacklist`, plus top-level `enabledProviders`/`disabledProviders`.
API keys resolve as **config value > environment variable** (e.g. `ANTHROPIC_API_KEY`,
`OPENAI_API_KEY`, `OPENROUTER_API_KEY`, `DEEPSEEK_API_KEY`, `ZAI_API_KEY`).

**Filesystem layout** ([paths.rs](../src/memory/paths.rs)),
rooted at `~/.miumiu`:

```
~/.miumiu/
├── config.json
├── catalog/catalog.json
├── state/runtime/                       # conversations, runs, workflows, queues
├── state/memory/                        # authoritative evidence-first memory
├── state/memory-operator.capability     # mode-0600 local operator authority
├── data/plugins/<instance-id>/        # created lazily for activated plugin stdio
├── run/{miumiu.pid, daemon.log}
├── skills/
├── workflows/
└── hooks/
```

---

## 13. Building & Running

This is a standard Cargo project (Rust edition 2021).

```bash
# Build (debug)
cargo build

# Build (optimized release: opt-level=z, LTO, stripped)
cargo build --release

# Run the test suite (unit tests live alongside modules)
cargo test
```

The binary is `miumiu`. Common invocations:

```bash
# First run writes a config stub, then exits: add your API keys to ~/.miumiu/config.json
cargo run -- chat

# Interactive TUI
cargo run -- chat

# Plain stdin/stdout REPL (no TUI)
cargo run -- chat --plain

# Show resolved paths + config
cargo run -- config

# Model catalog
cargo run -- catalog show [provider]
cargo run -- catalog refresh        # pull latest from models.dev
cargo run -- catalog diff           # preview changes without writing
cargo run -- catalog reset          # restore bundled seed

# Background daemon (HTTP server on 127.0.0.1:3141)
cargo run -- service start          # detached (setsid), logs to ~/.miumiu/run/daemon.log
cargo run -- service status
cargo run -- service stop

# Other utilities
cargo run -- plugins list
cargo run -- skills list
cargo run -- mcp status
cargo run -- workflow list
cargo run -- workflow run <id>

# Native memory
cargo run -- memory search "tea preference" --json
cargo run -- memory inspect claim:<ulid>
cargo run -- memory retract claim:<ulid> --expected-revision <n>
cargo run -- memory purge preview evidence:<ulid>
cargo run -- memory proposals list
cargo run -- memory jobs dead
cargo run -- memory artifacts search "quoted passage" --collection artifact-collection:<ulid> --json
cargo run -- memory reset
```

A reusable graph workflow starts with a successful run:

```bash
# 1. Let the planner shape one bounded run.
cargo run -- workflow plan-run \
  --goal "Research a topic and save a structured result" \
  --inputs '{"topic":"Rust async cancellation"}'

# 2. Inspect the returned run ID, then create and validate a draft.
cargo run -- workflow graph inspect <run-id>
cargo run -- workflow candidate create research-v1 \
  --run <run-id> \
  --intent "Repeat the same research flow with a new topic" \
  --parameter \
  '{"nodeId":"<node-id>","targetPointer":"/topic","inputPointer":"/topic"}'
# 3. Exercise the exact draft with a different parameter, then validate it.
cargo run -- workflow candidate test-run research-v1 \
  --inputs '{"topic":"Durable workflow recovery"}'
cargo run -- workflow candidate validate research-v1 \
  --revision <candidate-revision> \
  --tested-run <candidate-test-run-id>

# 4. Publish without changing live traffic.
cargo run -- workflow candidate promote research-v1 \
  --revision <validated-revision> \
  --template research \
  --name "Research workflow"

# 5. Activate explicitly, then reuse with different inputs.
# Use alias revision 0 only when the alias does not exist yet.
cargo run -- workflow template activate research 1 --revision 0
cargo run -- workflow template run research \
  --active \
  --inputs '{"topic":"Durable workflow recovery"}'

# Pin a run to a known immutable version instead of following the alias.
cargo run -- workflow template run research \
  --version 1 \
  --inputs '{"topic":"Agent effect safety"}'
```

Commands print the new candidate or alias revision after each mutation. Pass that
current revision to the next validation, promotion, activation, rollback, or disable
request. Choose the parameter `nodeId` and `targetPointer` from the inspected plan;
the selected binding must already contain the source input value or reference the
same `inputPointer`. Omit `--parameter` when no binding needs conversion.

**Prerequisites:** either a ChatGPT-authenticated Codex CLI or at least one LLM
provider API key configured (in `config.json` or the matching env var) for all
four routing task types. The daemon talks to `models.dev` for `catalog refresh`
and requires network access for LLM calls.

---

## 14. Glossary

| Term | Meaning |
|------|---------|
| **ChatRuntime** | The root object wiring every subsystem; shared by all transports. |
| **Agent** | Wrapper over rig's multi-turn tool loop; owns history and the event channel. |
| **rig** | The `rig-core` crate that owns LLM wire protocol and the tool-execution loop. |
| **Router / Registry / Catalog** | Resolves *which* model to use → provider entry + key → metadata source. |
| **Task type** | One of `chat`, `memory_dream`, `memory_lawyer`, or `general`; each is routed independently. |
| **Tool interface vs implementation** | A declared, permission-gated slot vs the highest-priority executable handler. |
| **House** | Permission broker issuing domain-based capability tickets that gate tools. |
| **Ticket / domain** | A capability category (`read`, `write`, `query`, `carrier`) a tool requires. |
| **Sandbox** | A canonicalized workspace jail for file tools, with size/walk limits. |
| **Evidence** | An exact observation that remains authoritative over every derived projection. |
| **Projection** | A revisioned claim, entity, or relation supported by evidence. |
| **Recall case** | A structural record that pins the query digest and exact candidate revisions used for one recall. |
| **Dream** | Bounded inference that proposes typed changes without mutating semantic records. |
| **Lawyer** | A bounded audit that pins findings to evidence, candidates, a proposal revision, and a recall case. |
| **Adjudication** | Explicit user or operator acceptance or rejection of a reviewed proposal. Policy adjudication is absent until a durable policy record exists. |
| **Agent Plugin** | A v1 directory package with root `plugin.json` and optional fixed-location Agent Skills and MCP servers. |
| **MCP** | Model Context Protocol: external tool servers connected over stdio or Streamable HTTP. |
| **Skill** | A `SKILL.md` package whose scripts become callable tools. |
| **Execution graph** | A bounded DAG executed from durable run, plan, node, effect, and event records. |
| **Plan revision** | One immutable graph shape used by a run; replanning creates a child revision for that run only. |
| **Candidate** | A mutable proposal derived from a completed run; executable only as an explicit validation test run, never as a production template. |
| **Template version** | A published, immutable graph plus schemas, permissions, tool hashes, and provenance. |
| **Active alias** | A CAS-protected pointer from a template ID to one enabled immutable version. |
| **`effectUnknown`** | A stopped run whose non-idempotent external effect may or may not have committed. |
| **Workflow** | A dynamic graph run, published graph template, or legacy automation compiled into the graph runtime. |
| **TaskBroker / SubAgentRegistry** | In-memory brokers for background work / child agents, surfaced in the TUI. |
