# MiuMiu — Code Wiki

> MiuMiu — *a fully local, self-contained personal AI agent service.*

MiuMiu is a single Rust binary that runs a personal AI agent on your machine. It
talks to remote LLM providers (Codex, Anthropic, OpenAI, OpenRouter, DeepSeek, z.ai) but
keeps **all state local**: conversation history, a long-term memory database, the
model catalog, skills, and workflows all live under `~/.miumiu`. It ships a rich
terminal UI (TUI), a background daemon with an HTTP API, an evolving memory system
backed by mmdb's consolidation pipeline ("dream cycle"), an MCP client, a permission
broker ("House"), a hook engine, a skill/workflow runner, and a pluggable tool
sandbox.

---

## Table of Contents

1. [High-Level Architecture](#1-high-level-architecture)
2. [Crate Layout & Module Map](#2-crate-layout--module-map)
3. [Runtime Bootstrapping & Entry Points](#3-runtime-bootstrapping--entry-points)
4. [The Agent Core & Tool Loop](#4-the-agent-core--tool-loop)
5. [LLM Layer (Catalog, Registry, Router, Providers)](#5-llm-layer)
6. [Tools, Sandbox, House & Hooks](#6-tools-sandbox-house--hooks)
7. [Memory Subsystem](#7-memory-subsystem)
8. [Daemon & HTTP Server](#8-daemon--http-server)
9. [MCP, Skills & Workflows](#9-mcp-skills--workflows)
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
│  agent · store · router · mcp_manager · skills · workflow_runner   │
│  task_broker · sub_agents · llm_registry                           │
└───┬───────────┬────────────┬───────────┬───────────┬──────────────┘
    │           │            │           │           │
┌───▼───┐  ┌────▼────┐  ┌────▼────┐  ┌───▼────┐  ┌───▼────────┐
│ Agent │  │  LLM    │  │ Tools   │  │ Memory │  │ MCP/Skills │
│ (rig) │  │ Router  │  │Registry │  │ Store  │  │ /Workflow  │
└───┬───┘  └────┬────┘  └────┬────┘  └───┬────┘  └────────────┘
    │           │            │           │
    │      ┌────▼────┐  ┌────▼────┐  ┌────▼────┐
    │      │Providers│  │ House   │  │  mmdb   │
    │      │(rig)    │  │ + Hooks │  │fjall+IR │
    │      └─────────┘  └─────────┘  └─────────┘
    │
    └─ ToolDispatch ─→ RegistryDispatch ─→ ToolRegistry::execute
                                            (House gate + hooks + handler)
```

**Key flow of one chat turn:**

1. A transport calls `ChatRuntime::run_turn(input)` (or a `SessionAgent::run_turn`).
2. Memory context is prepended (`build_memory_prefix`) so the model "remembers" the user.
3. `Agent::prompt` builds `AgentRunParams` and calls `LlmRouter::run_agent`.
4. The router resolves the provider/model route and dispatches into a per-provider
   wrapper that drives **rig's** multi-turn loop (model → tool calls → results → repeat).
5. Tool calls flow through `ToolDispatch` → `RegistryDispatch` → `ToolRegistry::execute`,
   which enforces **House** permissions and fires lifecycle **hooks** before running the handler.
6. Streamed `AgentEvent`s (text deltas, reasoning, tool start/end) are broadcast to subscribers.
7. The raw user episode, transcript, tool events, and extracted facts are persisted
   to mmdb; native maintenance may consolidate accumulated memories.

---

## 2. Crate Layout & Module Map

It is a single crate named `miumiu` with both a binary (`src/main.rs`) and a
library (`src/lib.rs`). The library re-exports the following top-level modules
([lib.rs](file:///Users/bytedance/Workspace/miumiu/src/lib.rs)):

| Module | Path | Responsibility |
|--------|------|----------------|
| `agent` | [src/agent/](file:///Users/bytedance/Workspace/miumiu/src/agent) | The agent abstraction over rig's tool loop; event types; tool dispatch seam; sub-agent registry. |
| `daemon` | [src/daemon/](file:///Users/bytedance/Workspace/miumiu/src/daemon) | Background service lifecycle (PID file, setsid), axum HTTP server, the main loop, and periodic mmdb maintenance. |
| `hooks` | [src/hooks/](file:///Users/bytedance/Workspace/miumiu/src/hooks) | Before/after lifecycle hook engine used by the tool registry and House broker. |
| `house` | [src/house/](file:///Users/bytedance/Workspace/miumiu/src/house) | Permission broker — domain-based capability tickets gating tool execution. |
| `llm` | [src/llm/](file:///Users/bytedance/Workspace/miumiu/src/llm) | Model catalog, runtime registry, per-task router, provider wire-protocol wrappers (built on rig). |
| `mcp` | [src/mcp/](file:///Users/bytedance/Workspace/miumiu/src/mcp) | Model Context Protocol client manager and bridge that exposes MCP tools to the registry. |
| `memory` | [src/memory/](file:///Users/bytedance/Workspace/miumiu/src/memory) | mmdb adapter for semantic memory and durable runtime state, plus extraction, judging, and retrieval. |
| `runtime` | [src/runtime/](file:///Users/bytedance/Workspace/miumiu/src/runtime) | `ChatRuntime` wiring, config loading, memory context/writeback, the background task broker. |
| `skills` | [src/skills/](file:///Users/bytedance/Workspace/miumiu/src/skills) | Loads `SKILL.md` packages and registers their scripts as tools. |
| `tools` | [src/tools/](file:///Users/bytedance/Workspace/miumiu/src/tools) | Tool registry (interfaces vs implementations), sandbox, builtin file/search tools, dispatch adapter. |
| `transport` | [src/transport/](file:///Users/bytedance/Workspace/miumiu/src/transport) | clap CLI, session manager, and the ratatui-based TUI. |
| `workflow` | [src/workflow/](file:///Users/bytedance/Workspace/miumiu/src/workflow) | Declarative multi-step workflow definitions, scheduling, and execution. |

---

## 3. Runtime Bootstrapping & Entry Points

### `main.rs`

[main.rs](file:///Users/bytedance/Workspace/miumiu/src/main.rs) is the binary entry. It
parses the CLI ([parse_args_help](file:///Users/bytedance/Workspace/miumiu/src/transport/cli.rs)),
then dispatches on the top-level command:

| Command | Handler | What it does |
|---------|---------|--------------|
| `chat [--plain]` | `run_chat` | Launches the TUI, or a plain stdin/stdout REPL with `--plain`. |
| `service {status,start,stop}` | `run_service` | Manages the background daemon. `start --foreground` runs the daemon loop in-process. |
| `config` | `run_config` | Prints resolved paths and the current config file. |
| `evolution {history,dream}` | `run_evolution` | Prints memory actions or runs mmdb maintenance manually. |
| `workflow {list,run}` | `run_workflow` | Lists or runs a workflow once. |
| `mcp status` | `run_mcp` | Shows MCP server connection statuses. |
| `skills list` | `run_skills` | Lists loaded skill packages. |
| `catalog {show,refresh,reset,diff}` | `run_catalog` | Manages the model catalog (from `models.dev`). |

### `ChatRuntime::start`

[chat_runtime.rs](file:///Users/bytedance/Workspace/miumiu/src/runtime/chat_runtime.rs#L174-L298)
is the central wiring function. In order it:

1. Loads config ([load_config](file:///Users/bytedance/Workspace/miumiu/src/runtime/config.rs#L154-L281)); writes a stub `config.json` on first run and bails so the user can add API keys.
2. Loads the model catalog, builds the `LlmRegistry`, and wraps it in an `LlmRouter`.
3. Adapts the configured embedding model and LLM router to mmdb clients, then opens
   `~/.miumiu/state/mmdb` with the matching memory profile.
4. Builds the `HookEngine`, the `House` broker (from config policies or defaults), and a `Sandbox` rooted at `workspace_root`.
5. Creates a `ToolRegistry`, registers builtin tool interfaces+implementations, connects MCP servers and bridges their tools, then loads and registers skills.
6. Loads workflows into a `WorkflowRunner`.
7. Builds the default `Agent` and a `SessionAgent`, plus the `TaskBroker` and `SubAgentRegistry`.

The result is a fully-wired `ChatRuntime`
([struct definition](file:///Users/bytedance/Workspace/miumiu/src/runtime/chat_runtime.rs#L148-L171))
that every transport shares via `Arc`.

### Sessions

`ChatRuntime` supports multiple isolated chat sessions
([create_session / get_session / drop_session](file:///Users/bytedance/Workspace/miumiu/src/runtime/chat_runtime.rs#L310-L335)).
Each [`SessionAgent`](file:///Users/bytedance/Workspace/miumiu/src/runtime/chat_runtime.rs#L56-L146)
owns its own `Agent` and a `prompt_lock` so concurrent requests on the same session
can't interleave history. `run_turn_parts` spawns a recorder task that persists
tool-call lifecycle events to the DB while the turn runs.

---

## 4. The Agent Core & Tool Loop

### `Agent`

[core.rs](file:///Users/bytedance/Workspace/miumiu/src/agent/core.rs) wraps **rig's**
multi-turn agent loop while preserving MiuMiu's public contract. Its responsibilities:

- Holds rig-native conversation `history` (`Vec<rig::Message>`) behind an `RwLock`, plus an `event_sender` broadcast channel and an `aborted` flag.
- `prompt` / `prompt_parts` build [`AgentRunParams`](file:///Users/bytedance/Workspace/miumiu/src/llm/providers/agent_loop.rs#L110-L118) and call `router.run_agent`. On success the **full accumulated** history is stored and trimmed (`MAX_CONTEXT_MESSAGES = 20`) with orphan tool-result protection ([trim_history](file:///Users/bytedance/Workspace/miumiu/src/agent/core.rs#L165-L173)).
- `subscribe()` returns a `broadcast::Receiver<AgentEvent>`; `abort()` flips the atomic flag; `messages()` converts history to `ChatMessage`s (prepending the system prompt) for persistence/display.

### `AgentEvent`

[types.rs](file:///Users/bytedance/Workspace/miumiu/src/agent/types.rs#L3-L32) — the streamed event enum:
`TextDelta`, `Reasoning`, `ToolStart`, `ToolEnd`, `Done { stop_reason }`, `Error`.
`AgentConfig` carries the `system_prompt` and `max_iterations` (default 10).

### `ToolDispatch` seam

[dispatch.rs](file:///Users/bytedance/Workspace/miumiu/src/agent/dispatch.rs#L4-L12)
defines the trait that decouples the agent from the concrete tool system:

```rust
#[async_trait]
pub trait ToolDispatch: Send + Sync {
    fn tools(&self) -> Vec<AgentTool>;
    async fn dispatch(&self, name: &str, args: Value) -> Result<Value>;
}
```

The production implementation is `RegistryDispatch` (in `tools/`). Because House
gating and hooks live *inside* `ToolRegistry::execute` (below dispatch), the agent
layer stays oblivious to permissions.

### The rig loop (`agent_loop.rs`)

[agent_loop.rs](file:///Users/bytedance/Workspace/miumiu/src/llm/providers/agent_loop.rs)
contains [`run_agent_with_model<M>`](file:///Users/bytedance/Workspace/miumiu/src/llm/providers/agent_loop.rs#L133-L211),
generic over a rig `CompletionModel`. It:

- Builds a `rig::Agent` with the system prompt as preamble and our tools wrapped via the `DispatchTool` shim.
- Streams the multi-turn prompt, forwarding `StreamedAssistantContent::Text` → `TextDelta` and `ReasoningDelta` → `Reasoning`.
- Tool `ToolStart`/`ToolEnd` events are emitted by the `DispatchTool` shim (which has the real success/error), not derived from the stream.
- Installs an [`AbortHook`](file:///Users/bytedance/Workspace/miumiu/src/llm/providers/agent_loop.rs#L43-L105) that checks the abort flag before every model call, tool call, and text delta — so aborts land mid-stream.
- Returns the **accumulated** history (prior history + this turn) since rig's `FinalResponse.history()` is turn-only.

### Sub-agents & background tasks

- [`SubAgentRegistry`](file:///Users/bytedance/Workspace/miumiu/src/agent/subagent_registry.rs) — tracks child agents (status, streamed text) with a handle that marks failed on drop. Currently a placeholder bound by the TUI; no producer populates it yet.
- [`TaskBroker`](file:///Users/bytedance/Workspace/miumiu/src/runtime/task_broker.rs) — an in-memory broker for background work (dream cycle, shell, MCP, workflows). Producers get a `TaskHandle` (`progress`/`finish_ok`/`finish_err`, finish-on-drop = failed); the TUI subscribes for live panel updates.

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

#### Catalog ([catalog/mod.rs](file:///Users/bytedance/Workspace/miumiu/src/llm/catalog/mod.rs))

Model metadata lives in `~/.miumiu/catalog/catalog.json`. A `BUNDLED_SEED` (embedded
from [assets/catalog-default.json](file:///Users/bytedance/Workspace/miumiu/assets/catalog-default.json))
seeds the file on first run. `catalog refresh` overwrites it from `models.dev`;
`catalog reset` restores the seed; `catalog diff` previews changes. `validate_catalog`
rejects duplicates and zero context limits.

#### Registry ([registry.rs](file:///Users/bytedance/Workspace/miumiu/src/llm/registry.rs))

[`Registry::build`](file:///Users/bytedance/Workspace/miumiu/src/llm/registry.rs#L77-L158)
layers user config over the catalog:

1. Seeds models from the catalog (`ModelSource::Catalog`).
2. Applies per-provider overrides (deep-merge → `UserOverride`, or full new entry → `UserAdded`) and whitelist/blacklist filters.
3. Computes `ProviderEntry`s — resolving API-key or Codex subscription authentication and enabled/disabled state.
4. Validates that every routed task points at a known model (OpenRouter is permissive — it's a meta-provider with too many SKUs).

`resolve_route(task)` returns a `RoutedModel` (provider entry + model + route).
`set_chat_route(provider, model)` swaps the **chat** route at runtime (the `/model`
TUI command) behind an `RwLock` without rebuilding the registry.

#### Router ([router.rs](file:///Users/bytedance/Workspace/miumiu/src/llm/router.rs))

`LlmRouter` implements [`LlmRouterTrait`](file:///Users/bytedance/Workspace/miumiu/src/llm/router.rs#L25-L32):
- `chat(request)` — single-shot completion (used by memory judge/extract).
- `run_agent(params)` — the multi-turn chat loop (always `TaskType::Chat`).

Both resolve the route + key via `require_keyed_route`, map `ProviderId → ProviderKind`,
and call `dispatch_chat` / `dispatch_run_agent`
([providers/mod.rs](file:///Users/bytedance/Workspace/miumiu/src/llm/providers/mod.rs)).

#### Task types & key types ([types.rs](file:///Users/bytedance/Workspace/miumiu/src/llm/types.rs))

- `TaskType`: `Chat`, `MemoryJudge`, `MemoryExtract`, `General` — all four are required in config routing.
- `ProviderId`: `Codex`, `Anthropic`, `OpenAi`, `OpenRouter`, `DeepSeek`, `ZAi`, `ZAiAnthropic` (the latter two share one `ZAI_API_KEY`).
- `ModelInfo` / `Capabilities` / `Modalities` / `ModelLimit` / `Cost` — catalog metadata.
- `ChatMessage` / `ChatContentPart` / `ImageSource` — multimodal message model (text, image, tool result).
- `AssistantMessage`, `ToolCall`, `StopReason` — response model.

#### Secret handling ([secret.rs](file:///Users/bytedance/Workspace/miumiu/src/llm/secret.rs))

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

## 6. Tools, Sandbox, House & Hooks

### Tool Registry ([tools/registry.rs](file:///Users/bytedance/Workspace/miumiu/src/tools/registry.rs))

The central design separates **interfaces** (the declared, schema'd, permission-gated
*slot* presented to the LLM) from **implementations** (executable handlers). Multiple
implementations can register against one interface; the highest `priority` wins.

[`ToolRegistry::execute`](file:///Users/bytedance/Workspace/miumiu/src/tools/registry.rs#L44-L157)
is the gatekeeping pipeline:

1. Look up the interface (unknown → failure).
2. **Agent-type check** — deny if the caller's `AgentKind` isn't in `allowed_agent_types`.
3. Resolve the highest-priority implementation.
4. **Ticket/permission check** — convert `required_tickets[0]` into a House `TicketRequest`; deny short-circuits.
5. Fire the `tool:before` hook (can cancel the call).
6. Run the handler; fire `tool:after` with the result or error.

### Tool types ([tools/types.rs](file:///Users/bytedance/Workspace/miumiu/src/tools/types.rs))

- `AgentKind` — `Main` | `Subagent` (typed, replacing error-prone string labels).
- `ToolInterface` — `name`, `description`, `input_schema`, `output_schema`, `required_tickets`, `allowed_agent_types`.
- `ToolImplementation` — `interface_name`, `priority`, `handler: Box<dyn ToolHandler>`.
- `ToolHandler` — single async `execute(&Value) -> Result<Value>`.

### RegistryDispatch ([registry_dispatch.rs](file:///Users/bytedance/Workspace/miumiu/src/tools/registry_dispatch.rs))

Adapts the registry to the agent's `ToolDispatch` trait: `tools()` maps available
interfaces to `AgentTool`s for the LLM; `dispatch()` calls `execute` with a fixed
`AgentKind` and unwraps the `ToolResult`.

### Builtin tools ([builtins.rs](file:///Users/bytedance/Workspace/miumiu/src/tools/builtins.rs))

Eight builtin interfaces with explicit schemas and ticket requirements:

| Tool | Tickets | Agents | Implementation |
|------|---------|--------|----------------|
| `read` | `read` | Main+Sub | [ReadHandler](file:///Users/bytedance/Workspace/miumiu/src/tools/implementations/file_tools.rs) |
| `write` | `write` | Main+Sub | WriteHandler (atomic, size-limited) |
| `edit` | `read,write` | Main+Sub | EditHandler (string replace) |
| `glob` | `query` | Main+Sub | GlobHandler (budgeted walk) |
| `grep` | `query` | Main+Sub | GrepHandler (budgeted walk, ≤50 matches) |
| `shell` | `shell` | **Main only** | ShellHandler (workspace cwd, timeout/output-capped) |
| `web_search` | `carrier` | **Main only** | DuckDuckGo HTML search with bounded results ([search_tools.rs](file:///Users/bytedance/Workspace/miumiu/src/tools/implementations/search_tools.rs)) |
| `web_fetch` | `carrier` | **Main only** | Bounded text fetch with redirect and private-network protection |

### Sandbox ([sandbox.rs](file:///Users/bytedance/Workspace/miumiu/src/tools/sandbox.rs))

A workspace jail. [`Sandbox::jail`](file:///Users/bytedance/Workspace/miumiu/src/tools/sandbox.rs#L59-L96)
canonicalizes a candidate path (or its parent for new files) and bails with
"escapes workspace root" if it doesn't stay under the canonical root — defeating
`..` traversal and symlink escapes. `SandboxLimits` caps write bytes (1 MiB), walk
depth (16), total walk bytes (32 MiB), and file count (5000).

### House permission broker ([house/](file:///Users/bytedance/Workspace/miumiu/src/house))

A domain-based capability broker. Each `agent_type` has a `HousePolicy` listing
`allowed_domains` (e.g. `read`, `write`, `query`, `carrier`). 
[`House::request_ticket`](file:///Users/bytedance/Workspace/miumiu/src/house/broker.rs#L24-L79)
fires a `house:request` hook (vetoable), checks the policy and domain membership,
and emits `house:grant` / `house:deny` accordingly, returning a `TicketResult`.
Defaults grant the `main` agent `read,write,query,carrier,shell` and sub-agents
`read,write,query`
([default_house_policies](file:///Users/bytedance/Workspace/miumiu/src/runtime/config.rs#L89-L100)).

### Hook engine ([hooks/](file:///Users/bytedance/Workspace/miumiu/src/hooks))

A two-phase event system. [`HookEngine`](file:///Users/bytedance/Workspace/miumiu/src/hooks/engine.rs#L16-L19):
- `emit_before(event, payload)` runs `Before`-phase handlers sequentially, threading a mutable payload; the first to return `cancelled` short-circuits (used to veto tool calls / ticket grants).
- `emit(event, payload)` fires `After`-phase handlers (fire-and-forget observers).

Observed lifecycle events: `tool:before` / `tool:after`, `house:request` /
`house:grant` / `house:deny`.

---

## 7. Memory Subsystem

A local-first long-term memory and application-state system backed entirely by
**mmdb** at `~/.miumiu/state/mmdb`.

### Storage ([store.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/store.rs))

`MemoryStore` owns one shared `mmdb::Database`:

- User memories are mmdb `Fact` nodes, preserving MiuMiu's scoring and tier fields
  in typed metadata.
- Every user turn is ingested first as an immutable `Episode`; extracted facts
  carry a `derived_from` evidence edge to that episode.
- Recall uses mmdb's hybrid BM25/vector pipeline and filters inactive facts.
- Chat sessions, turns, messages, tool calls, MCP metadata, skills, workflows,
  cursors, evolution actions, and audits live in mmdb's tenant-scoped
  `StateStore`.
- State writes use durable fjall batches; semantic indexing and graph state are
  managed by mmdb itself.

### Domain model ([types.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/types.rs))

- `MemoryTier`: `Short` → `Middle` → `Long`.
- `MemoryStatus`: `Active`, `Merged`, `Split`, `Conflicted`, `Pruned`, `Superseded`.
- `MemoryRecord`: content/summary + importance/core-identity/confidence/stability/contradiction scores + mention/reuse counts + timestamps.
- `EvolutionActionType`, `DreamRunStatus`, `JudgeScores`, `MemoryCandidate`, `EvolutionSignals`/`EvolutionDecision`/`TierAction`.

### Data access ([store.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/store.rs))

`MemoryStore` is MiuMiu's typed adapter. Key methods include `upsert_record`,
`get_record`, `list_records`, `fts_search`, and `write_episode`; it also provides
runtime/chat persistence used by every transport
(`start_chat_turn`, `persist_session_messages`, `record_tool_call_*`,
`upsert_mcp_*`, `upsert_skill_packages`).

### Retrieval ([retriever.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/retriever.rs))

`retrieve_memories` starts with mmdb recall, then re-ranks with `score_and_rank`:
`base = importance·0.45 + confidence·0.25 + min(mentions,10)·0.04 − contradiction·0.35`,
plus lexical overlap and same-day date boosts. Falls back to ranking all active
records when recall returns nothing.

### Extraction & Judging (LLM-assisted)

- [extractor.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/extractor.rs): `create_llm_extractor` pulls discrete user facts as a JSON array via `TaskType::MemoryExtract`; falls back to wrapping the whole text on error.
- [judge.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/judge.rs): `create_llm_judge` scores importance/core-identity/contradiction/confidence via `TaskType::MemoryJudge`; `heuristic_judge` recognizes identity signals ("my name is", "i am", …) as a fallback.

### Evolution & Dream

- mmdb owns consolidation, provenance, supersession, and audit through
  `Database::maintain`.
- Turn completion invokes the `TurnEnd` trigger. The daemon invokes
  `ContextCompaction` periodically, and `miumiu evolution dream` invokes
  `Manual`.
- [evolution.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/evolution.rs)
  retains MiuMiu's compatibility scoring and action history.
- [knowledge.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/knowledge.rs)
  remains a filesystem projection for promoted markdown knowledge.

### Memory in the chat loop ([runtime/](file:///Users/bytedance/Workspace/miumiu/src/runtime))

- [memory_context.rs](file:///Users/bytedance/Workspace/miumiu/src/runtime/memory_context.rs): `build_memory_prefix` retrieves up to 5 relevant memories and formats them as a "Relevant things you know about the user" preamble prepended to each prompt.
- [memory_writeback.rs](file:///Users/bytedance/Workspace/miumiu/src/runtime/memory_writeback.rs): `run_writeback` extracts candidates from the user's text after each successful turn, stores them as active facts, and links them to the raw episode.
- `SessionAgent::run_turn_parts` owns this lifecycle for TUI, plain CLI, and daemon transports, so all entry points behave consistently.

---

## 8. Daemon & HTTP Server

### Service lifecycle ([service.rs](file:///Users/bytedance/Workspace/miumiu/src/daemon/service.rs))

- `service_status` — running iff the PID file exists and the process is alive (`libc::kill(pid, 0)`).
- `service_start` — spawns `<exe> service start --foreground`, **detaching via `setsid()`** so a parent shell SIGHUP won't kill it, redirecting stdout/stderr to `~/.miumiu/run/daemon.log`, then polls up to 3s for the child to write its PID file.
- `service_stop` — sends `SIGTERM`, polls 5s, escalates to `SIGKILL`; only removes the PID file if it still names the expected PID.

### Daemon loop ([loop.rs](file:///Users/bytedance/Workspace/miumiu/src/daemon/loop.rs))

[`run_daemon_loop`](file:///Users/bytedance/Workspace/miumiu/src/daemon/loop.rs#L9-L100):
atomically claims the PID file (`create_new`, overwriting a stale one), starts the
`ChatRuntime`, launches the HTTP server on port **3141**, then `select!`s between:
graceful shutdown (watch channel), the **dream cycle** every 300s, and **due workflows**
every 60s.

### HTTP server ([server.rs](file:///Users/bytedance/Workspace/miumiu/src/daemon/server.rs))

`ChatServer::start` builds an axum router bound to `127.0.0.1:{port}` with an 8 MiB
body limit (for base64 image uploads) and graceful shutdown:

| Method & Path | Handler | Purpose |
|---------------|---------|---------|
| `GET /health` | `health_handler` | Liveness check. |
| `POST /chat/new` | `chat_new_handler` | Create a session, returns `sessionId`. |
| `POST /chat` | `chat_handler` | **SSE-streaming** chat turn (`text_delta`, `reasoning`, `tool_start`, `tool_end`, `done`, `error`). |
| `GET /memory/search` | `memory_search_handler` | Retrieve memories. |
| `GET /workflows` | `workflows_handler` | List workflow definitions + diagnostics. |
| `POST /workflows/{id}/run` | `workflow_run_handler` | Run a workflow once. |
| `GET /workflows/{id}/runs` | `workflow_runs_handler` | List recent runs. |

### Memory maintenance

The daemon calls mmdb's native maintenance pipeline on its existing cadence.
[knowledge_writer.rs](file:///Users/bytedance/Workspace/miumiu/src/daemon/knowledge_writer.rs)
can promote/remove markdown knowledge files. [client.rs](file:///Users/bytedance/Workspace/miumiu/src/daemon/client.rs)
provides client-side helpers (`parse_sse`, `poll_health`, `post_new_session`, `post_chat_turn`).

---

## 9. MCP, Skills & Workflows

### MCP ([mcp/](file:///Users/bytedance/Workspace/miumiu/src/mcp))

`McpClientManager` ([client.rs](file:///Users/bytedance/Workspace/miumiu/src/mcp/client.rs))
connects to MCP servers over stdio using the **rmcp** crate's child-process transport.
`connect` calls `env_clear()` then re-adds only the configured env — so daemon API
keys never leak into child MCP processes. `call_tool` splits `"server:tool"` and
forwards the call. [bridge.rs](file:///Users/bytedance/Workspace/miumiu/src/mcp/bridge.rs)'s
`register_mcp_tools` registers each discovered MCP tool as a registry interface +
implementation at **priority 10** (so MCP tools outrank builtins of the same name),
gated by the `carrier` ticket.

### Skills ([skills/mod.rs](file:///Users/bytedance/Workspace/miumiu/src/skills/mod.rs))

A skill is a directory containing a `SKILL.md` (with YAML-ish frontmatter `name`/
`description`) and a `scripts/` folder. `load_skill_roots` discovers packages;
`register_skill_tools` registers each **executable** script as a tool named
`skill:{id}:{script}` (ticket `carrier`), whose handler runs the script with
`env_clear()` in the skill's directory.

### Workflows ([workflow/mod.rs](file:///Users/bytedance/Workspace/miumiu/src/workflow/mod.rs))

Declarative multi-step automations defined in JSON/YAML files. A `WorkflowDefinition`
has a schedule (interval), `permissions` (standing-order ticket grants), retry policy,
timeout, datasources, and `steps`. Step kinds ([`WorkflowStep`](file:///Users/bytedance/Workspace/miumiu/src/workflow/mod.rs#L72-L121)):
`Tool`, `Agent`, `McpTool`, `HttpFetch`, `MemorySearch`, `WriteMemory`.

[`WorkflowRunner`](file:///Users/bytedance/Workspace/miumiu/src/workflow/mod.rs#L167-L505)
loads & persists definitions, runs due workflows (`run_due`) or one on demand
(`run_once`), enforces per-step permissions against the standing-order grants,
applies retry/timeout, and persists run + step records and datasource cursors to the
DB. A per-workflow lock prevents concurrent runs of the same workflow.

---

## 10. Transport: CLI & TUI

### CLI ([cli.rs](file:///Users/bytedance/Workspace/miumiu/src/transport/cli.rs))

A clap-derive definition. `Cli → Commands` with subcommand enums `ServiceCommands`,
`EvolutionCommands`, `WorkflowCommands`, `McpCommands`, `SkillsCommands`,
`CatalogCommands`. `parse_args_help` prints long help on parse error.

### Session ([session.rs](file:///Users/bytedance/Workspace/miumiu/src/transport/session.rs))

A minimal `SessionManager` still supports single-shot CLI calls. Interactive
multi-session chat state lives in `ChatRuntime`, where each named session has an
isolated `SessionAgent`; the TUI keeps a small per-session transcript cache so
`/session <id>` and `/new` can switch without losing the visible scrollback.
Persisted messages restore model and visible history after restart; `/sessions`
(`/resume`, `/continue`) opens a searchable conversation picker with titles,
previews, turn counts, recency, and live state.

### TUI ([transport/tui/](file:///Users/bytedance/Workspace/miumiu/src/transport/tui))

A ratatui + crossterm terminal UI. Architecture:

- **State** ([state.rs](file:///Users/bytedance/Workspace/miumiu/src/transport/tui/state.rs)): `ChatTuiApp` holds `Arc<ChatRuntime>`, an mpsc `AppEvent` channel, transcript/activity/tasks/sub-agents/providers panes, input/focus state, session transcript cache, redo stack, fuzzy file picker state, and the slash registry. `AppEvent` unifies `Agent`, `Task`, `SubAgent`, `TurnFinished`, and `Crossterm` events.
- **Driver** ([app.rs](file:///Users/bytedance/Workspace/miumiu/src/transport/tui/app.rs)): `run` starts the runtime and event loop. Because crossterm reads block, input is read on a dedicated OS thread that `blocking_send`s into the channel; the async loop redraws once per input or runtime event instead of continuously while idle. `start_turn` prepares TUI-only context and delegates the shared persistence, memory, and model lifecycle to `SessionAgent`.
- **Render** ([render.rs](file:///Users/bytedance/Workspace/miumiu/src/transport/tui/render.rs)): a width-aware status bar, a conversation pane with inline tool progress, responsive runtime details (side-by-side when wide, full-width when narrow), and an adaptive multiline composer with slash/file completion plus a searchable two-line conversation picker.
- **Keyboard UX**: `Ctrl+P` opens the command palette, `Ctrl+B` toggles details, `Esc` aborts a running turn, and `Ctrl+C` exits cleanly. `Shift+Enter` inserts a newline; Up/Down recall prompt history or move between composer lines; `Ctrl+A`/`Ctrl+E`, `Ctrl+W`, `Ctrl+U`, `Ctrl+K`, `Alt+B`, and `Alt+F` provide familiar terminal editing.
- **Inline references**: a first-token `@agent` routes the next turn to a known agent; typing `@path` opens a fuzzy workspace file picker that skips bulky build/vendor directories, and completed path-like refs such as `@Cargo.toml` or `@src/main.rs:42` are read through the workspace `read` tool and injected into the prompt as bounded file context. `!cmd` runs a workspace shell command through the `shell` tool when House grants the `shell` domain.
- **Slash commands** ([slash.rs](file:///Users/bytedance/Workspace/miumiu/src/transport/tui/slash.rs) + [commands.rs](file:///Users/bytedance/Workspace/miumiu/src/transport/tui/commands.rs)): `/help`, `/status`, `/abort`, `/panel`(`/details`), `/model`, `/providers`, `/models`, `/memory`, `/logs`, `/tasks`, `/reload`, `/export`, `/undo`, `/redo`, `/compact`, `/thinking`, `/clear`, `/new`, `/session <id>`, `/sessions`(`/resume`, `/continue`), `/tools`, `/tool`, `/agents`, `/agent`, `/skills`, `/skill`, `/workflows`, `/workflow`, `/exit`(`/quit`, `/q`). Loaded skills are also first-class slash entries. `/model` hot-swaps the chat route via `llm_registry.set_chat_route` (no restart); `/thinking` shows or hides reasoning blocks already streamed for assistant turns.

The TUI is a pure view/controller over `ChatRuntime`; all permission/sandbox/hook
enforcement stays inside `ToolRegistry::execute`.

---

## 11. Dependency Relationships

**Module dependency direction** (arrows = "depends on / calls into"):

```
transport ──▶ runtime ──▶ agent ──▶ llm ──▶ (rig-core)
    │            │          │        │
    │            │          └─▶ tools ─▶ house ─▶ hooks
    │            │                   └─▶ sandbox
    │            ├─▶ memory ─▶ (mmdb ─▶ fjall)
    │            ├─▶ mcp ─▶ (rmcp)        ──▶ tools (bridge)
    │            ├─▶ skills              ──▶ tools
    │            └─▶ workflow ─▶ memory + tools + agent
    └─▶ daemon ──▶ runtime + memory + workflow + (axum)
```

Key external crates ([Cargo.toml](file:///Users/bytedance/Workspace/miumiu/Cargo.toml)):

| Crate | Role |
|-------|------|
| `tokio` | async runtime (full features). |
| `rig-core` | LLM wire protocol: SSE decoding, tool-call accumulation, multi-turn loop. |
| `mmdb` | embedded semantic memory, graph/evidence, hybrid recall, and durable state. |
| `rmcp` | Model Context Protocol client (child-process transport). |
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

- `ToolDispatch` trait — agent ↔ tool system (House/hooks hidden below).
- `LlmRouterTrait` — agent ↔ LLM providers (mockable in tests).
- `RoutedModel` — registry ↔ providers (resolved provider + model + key).

---

## 12. Configuration Reference

Config lives at `~/.miumiu/config.json`. On first run a stub is written and the
process exits so you can add API keys
([stub_config_json](file:///Users/bytedance/Workspace/miumiu/src/runtime/config.rs#L108-L148)).
Shape ([AppConfig](file:///Users/bytedance/Workspace/miumiu/src/runtime/config.rs#L20-L44)):

```jsonc
{
  "llm": {
    "providers": {
      "codex": {},                               // uses `codex login`
      "openrouter": { "apiKey": "sk-..." }       // or set OPENROUTER_API_KEY env
    },
    "routing": {                                 // all four are REQUIRED
      "chat":           { "provider": "openrouter", "model": "..." },
      "memory_judge":   { "provider": "openrouter", "model": "..." },
      "memory_extract": { "provider": "openrouter", "model": "..." },
      "general":        { "provider": "openrouter", "model": "..." }
    }
  },
  "database":   { "path": null },                // null → ~/.miumiu/state/mmdb
  "workspaceRoot": null,                          // null → process cwd (file-tool jail)
  "house":      [ /* HousePolicy[] */ ],          // empty → main: read,write,query,carrier,shell; subagent: read,write,query
  "mcp":        { "servers": { "name": { "command": "...", "args": [], "env": {} } } },
  "skills":     { "roots": [] },                  // empty → ~/.miumiu/skills
  "workflows":  { "paths": [], "tickIntervalSecs": 60 },
  "standingOrders": []
}
```

Per-provider config also supports `baseUrl`, model `models` overrides,
`whitelist`/`blacklist`, plus top-level `enabledProviders`/`disabledProviders`.
API keys resolve as **config value > environment variable** (e.g. `ANTHROPIC_API_KEY`,
`OPENAI_API_KEY`, `OPENROUTER_API_KEY`, `DEEPSEEK_API_KEY`, `ZAI_API_KEY`).

**Filesystem layout** ([paths.rs](file:///Users/bytedance/Workspace/miumiu/src/memory/paths.rs)),
rooted at `~/.miumiu`:

```
~/.miumiu/
├── config.json
├── catalog/catalog.json
├── state/mmdb/
├── data/memory/{knowledge,agents,conversations}/ + profile.md, index.md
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

# Build (optimized release — opt-level=z, LTO, stripped)
cargo build --release

# Run the test suite (unit tests live alongside modules)
cargo test
```

The binary is `miumiu`. Common invocations:

```bash
# First run writes a config stub, then exits — add your API keys to ~/.miumiu/config.json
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
cargo run -- skills list
cargo run -- mcp status
cargo run -- workflow list
cargo run -- workflow run <id>
cargo run -- evolution history
```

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
| **Task type** | One of `chat`, `memory_judge`, `memory_extract`, `general` — each routed independently. |
| **Tool interface vs implementation** | A declared, permission-gated slot vs the highest-priority executable handler. |
| **House** | Permission broker issuing domain-based capability tickets that gate tools. |
| **Ticket / domain** | A capability category (`read`, `write`, `query`, `carrier`) a tool requires. |
| **Hook** | A before (vetoable) or after (observer) callback on lifecycle events. |
| **Sandbox** | A canonicalized workspace jail for file tools, with size/walk limits. |
| **Memory tier** | `Short → Middle → Long`; promotion driven by evolution rules. |
| **Dream cycle** | A periodic background job that consolidates/merges memories (sleep analogy). |
| **Evolution** | Rules that adjust a memory's tier/status based on accumulated signals. |
| **MCP** | Model Context Protocol — external tool servers connected over stdio. |
| **Skill** | A `SKILL.md` package whose scripts become callable tools. |
| **Workflow** | A declarative, scheduled, multi-step automation. |
| **TaskBroker / SubAgentRegistry** | In-memory brokers for background work / child agents, surfaced in the TUI. |
```
