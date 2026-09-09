# MiuMiu Architecture

MiuMiu is a local personal AI agent service. Conversation state, durable runs,
workflow state, and semantic memory stay under the local MiuMiu data directory.
Remote LLM providers and configured MCP servers are external execution
dependencies.

Product baseline: [Graph Context and Dynamic Workflow](FEATURES.md). Context
contract: [Continuous Context and Dynamic Workflows](CONTEXT-DESIGN.md). The
[2026-09-09 acceptance evidence](CONTEXT-ACCEPTANCE.md) describes the recorded
pre-integration run and is not a new acceptance claim for this merge.

## Architecture

MiuMiu separates its control plane from its data plane.

```text
CLI / TUI / plain chat
        |
        | versioned HTTP commands + SSE events
        v
Daemon (required, one per data root)
        |
        | owns the only Runtime instance
        v
Runtime facade
        |
        v
Nucleus App
  |-- host plugins
  |-- provider plugins
  |-- feature plugins
  `-- lifecycle effects
        |
        v
Domain runtimes
  |-- LLM Adapter Registry
  |-- Tool Registry
  |-- Prompt Runtime
  |-- Agent Factory / Session Runtime
  |-- Run / Graph Runtime
  `-- Memory / Skills / MCP / Workflow
```

Nucleus owns construction, dependency activation, reversible registration,
background resources, and shutdown order. Domain modules do not receive a
Nucleus `Context`; only adapters under
[`src/composition/`](../src/composition/) cross that boundary.

[`Runtime`](../src/runtime/chat_runtime.rs) is a narrow facade over the mounted
services. Optional bundle capabilities are accessed through methods that return
an explicit unavailable error. The daemon is the only production owner allowed
to construct this facade. CLI, plain chat, and TUI use `DaemonClient`, validate
the daemon API version and data root, and never fall back to an embedded
Runtime.

`service start/status/stop`, `setup`/`config`, and `memory reset` are bootstrap
or offline operations and therefore remain outside the daemon. All ordinary
Memory, Workflow, Graph, MCP, Skills, Catalog, Logs, and Plugins operations run
inside the daemon so the data root has one lifecycle owner and one set of store
leases.

## Workspace

The repository is a Cargo workspace:

| Package/module | Responsibility |
|---|---|
| [`miumiu-core`](../crates/miumiu-core/) | Stable feature, effect, and run identity contracts |
| [`composition`](../src/composition/) | Nucleus plugin adapters, typed service keys, and bundles |
| [`agent`](../src/agent/) | Rig agent wrapper, prompt registry, factory, and subagent tracking |
| [`llm`](../src/llm/) | Catalog, route registry, adapter registry, and provider implementations |
| [`tools`](../src/tools/) | Scoped tool registry, immutable snapshots, sandbox, and handlers |
| [`runtime`](../src/runtime/) | Session facade, durable run state, graph execution, and storage |
| [`memory`](../src/memory/) | Evidence-first semantic memory and projection worker |
| [`skills`](../src/skills/) | Skill package loading and tool registration |
| [`mcp`](../src/mcp/) | MCP connections and generation-safe tool reconciliation |
| [`workflow`](../src/workflow/) | Declarative/Rhai workflows and graph templates |
| [`daemon`](../src/daemon/) | Local HTTP service and lifecycle |
| [`transport`](../src/transport/) | CLI and TUI adapters |

The current migration has extracted the stable cross-domain contracts into
`miumiu-core`. Other domain modules remain in the root package until their
dependency boundaries can be moved without introducing facade crates.

## Bundles

Exactly one default Bundle is selected by Cargo features. If several Bundle
features are enabled, `bundle-standard` has precedence so `--all-features`
remains a valid verification target.

| Bundle | Agent capabilities |
|---|---|
| `StandardBundle` | Full local assistant |
| `MinimalBundle` | Chat plus workspace read/write |
| `ResearchBundle` | Workspace read, web, memory, and skills |

Build examples:

```bash
cargo build
cargo build --no-default-features --features bundle-minimal
cargo build --no-default-features --features bundle-research
```

Provider and feature implementations are separately gated:

```text
provider-codex
provider-anthropic
provider-openai
provider-openrouter
provider-deepseek
provider-zai
provider-zai-anthropic

feature-workspace-read
feature-workspace-write
feature-shell
feature-web
feature-memory
feature-skills
feature-mcp
feature-delegate
feature-workflow
```

`Bundle` supplies the static plugin source, mount list, built-in profile,
compiled feature IDs, and compiled provider IDs. Startup mounts Config first,
validates every configured profile and route, and only then atomically mounts
the remaining plugins. A failed activation shuts down the partial App before
returning.

## Feature Scope

Feature profiles are the only source of Agent capabilities.

```json
{
  "agents": {
    "defaultProfile": "standard",
    "profiles": {
      "standard": {
        "id": "standard",
        "revision": 1,
        "features": [
          { "id": "workspace/read", "feature": "workspace/read" },
          { "id": "workspace/write", "feature": "workspace/write" },
          { "id": "process/shell", "feature": "process/shell" },
          { "id": "network/web", "feature": "network/web" },
          { "id": "knowledge/memory", "feature": "knowledge/memory" },
          { "id": "extension/skills", "feature": "extension/skills" },
          { "id": "extension/mcp", "feature": "extension/mcp" },
          { "id": "orchestration/delegate", "feature": "orchestration/delegate" },
          { "id": "orchestration/workflow", "feature": "orchestration/workflow" }
        ]
      }
    }
  }
}
```

Each profile becomes an immutable `FeatureSnapshot` containing:

- profile ID and revision;
- exact feature instance IDs;
- a digest over sorted instances and configuration digests.

`FeatureScopeId` is process-local and is never persisted. Durable records store
`profile_id`, `profile_revision`, and `feature_digest`.

Child agents receive an attenuation of their parent snapshot. They may remove
exact instances but cannot add an instance or change its configuration.

## Plugin Composition

Host plugins provide shared runtimes:

- config and paths;
- runtime store and metrics;
- LLM registry, provider adapters, and router;
- sandbox, tool registry, prompt registry, and agent factory;
- run, session, and subagent runtimes;
- optional memory, graph, MCP, skills, and workflow runtimes.

Feature plugins contribute tools or behavior:

- workspace read and write;
- shell;
- web search and fetch;
- semantic memory context;
- skills;
- MCP;
- delegation;
- workflows.

Each registration is owned by a Nucleus effect. Disposing a plugin removes only
the generation it registered. Nucleus marks a provider unavailable, disposes
resolved dependents first, then releases provider resources.

## LLM Runtime

[`LlmAdapterRegistry`](../src/llm/providers/mod.rs) maps `ProviderId` to an
`LlmAdapter`. Provider plugins register independently; the router contains no
central provider dispatch match.

The router still owns route selection, retries, fallback, and circuit breaking.
Provider modules are compiled only when their Cargo feature is enabled.

Adding a provider requires:

1. an `LlmAdapter` implementation;
2. a provider plugin factory;
3. inclusion in a Bundle's compiled provider set.

## Tool Runtime

[`ToolRegistry`](../src/tools/registry.rs) stores tools by
`(FeatureScopeId, name)`.

- Same-scope collisions fail closed.
- A local registration shadows a global registration.
- Registrations carry generations and remove only their own generation.
- A turn or graph dispatch uses an immutable `ToolSetSnapshot`.
- Snapshot creation filters tools by `FeatureSnapshot`.
- Execution verifies both scope ID and feature digest.

Tool visibility and executability therefore use the same snapshot.

`ToolEffectContract` remains separate from capability visibility. It classifies
pure, read-only, idempotent-write, and non-idempotent-write operations and
drives retry and recovery behavior.

The filesystem sandbox remains authoritative for path containment and resource
limits. Web fetch retains redirect and private-network checks.

## Prompt And Agent Runtime

[`PromptRuntime`](../src/agent/prompt.rs) is a scoped, generation-safe
contribution registry. Contributions have stable IDs, priorities, targets, and
optional feature requirements.

The core persona does not claim optional tools. Web guidance is included only
when `network/web` is present.

[`AgentFactory`](../src/agent/factory.rs) creates each Agent with:

- a distinct process-local feature scope;
- one immutable feature snapshot;
- a prompt snapshot filtered by that feature set;
- access to ToolRuntime snapshots for the same scope.

[`SessionRuntime`](../src/runtime/chat_runtime.rs) owns the default and named
sessions. Semantic recall and capture run only when the session profile contains
`knowledge/memory`.

Agent runs are completion-driven and have no model-iteration, token, or
wall-clock limit by default. Rig's finite 32-turn loop is an internal epoch:
reaching it retains the same run, emits and persists progress, and continues.
Model input is bounded by committed MMDB checkpoints; each model request freezes
one feature-filtered tool snapshot for both descriptors and dispatch.

Optional run budgets produce typed `iteration_limit`, `token_budget`, or
`deadline` stop reasons. These stops retain completed tool results and mark the
unfinished turn as failed with its stop reason; they cannot complete the task.
Cooperative cancellation and repeated identical tool
call detection remain independent safety controls. Epoch progress persists the
epoch number, model-iteration count, compacted-message count, and token usage.
Progress supports inspection. A subsequent chat turn can restore its original
history and checkpoint; durable graph execution retains its separate recovery
and effect-reconciliation state.

Daemon chat streaming is transport-independent from turn execution. Dropping
an SSE connection stops delivery but leaves the tracked turn running. An
operator can explicitly cancel it with
`POST /chat/{session_id}/cancel`.

## Original History And Context

Every production session uses `ContextCoordinator` from the always-mounted
context plugin. One native MMDB lease owns original history, source-backed
records and checkpoints. The optional memory plugin shares that database.
`knowledge/memory` controls recall and the model's context tool; omitting the
feature does not turn off recording the current session's original history.

The execution path awaits complete tool-call and tool-result persistence before
returning a bounded model view. Context reads retain exact source pins and byte
continuations. Window replacement happens only after a checkpoint is committed
and read back. Checkpoint model calls share the run's iteration, token and time
budgets. Restart restores the saved window and marks unresolved dispatches as
`effectUnknown`; it never re-executes a missing result.

Trusted business-action bindings retain the bound tool's exact feature instance
and contract fingerprint. Nested action dispatch uses the caller's already
validated tool snapshot. Registration leases remove only the generation owned
by that context coordinator.

## Durable Runs And Graphs

Runtime records use schema version 2. `RunRecord` and `GraphRun` persist feature
identity. A graph run also pins the ToolRegistry generation.

Before drive or resume, GraphEngine compares:

- the persisted feature digest with the active digest;
- the persisted tool generation with the active tool generation.

A mismatch suspends the run before dispatch with
`incompatible_feature_snapshot` or `incompatible_tool_snapshot`.

Graph effect handling remains conservative:

- pure/read-only work may retry;
- idempotent writes require a stable idempotency key;
- non-idempotent writes receive one automatic attempt;
- ambiguous completion becomes `effectUnknown`;
- approval and unknown effects require explicit operator resolution.

Legacy HTTP and memory workflow adapters check `network/web` and
`knowledge/memory` respectively. Rhai `agent()` and `call()` use the graph's
scoped snapshots; Rhai memory functions fail when memory is absent.

## State

Version 2 state is isolated from older binaries:

```text
~/.miumiu/
|-- config.json
|-- catalog/catalog.json
|-- state-v2/runtime-context-v1/
|-- state-v2/context-v1/
|-- data/plugins/<instance-id>/
|-- run/
|-- skills/
`-- workflows/
```

The runtime store format ID is `miumiu-runtime-v2`; graph records use schema
version 2. There is no automatic migration. Old state remains untouched for
rollback with an old binary.

## Configuration

`config.json` requires LLM routes and an `agents` section when Runtime starts.
The first-run stub uses the selected Bundle's built-in profile.

```json
{
  "llm": {
    "providers": {
      "openrouter": { "apiKey": "sk-..." }
    },
    "routing": {
      "chat": { "provider": "openrouter", "model": "..." },
      "memory_dream": { "provider": "openrouter", "model": "..." },
      "memory_lawyer": { "provider": "openrouter", "model": "..." },
      "general": { "provider": "openrouter", "model": "..." }
    }
  },
  "agents": {
    "defaultProfile": "minimal",
    "profiles": {
      "minimal": {
        "id": "minimal",
        "revision": 1,
        "features": [
          { "id": "workspace/read", "feature": "workspace/read" },
          { "id": "workspace/write", "feature": "workspace/write" }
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
  "mcp": { "servers": {} },
  "skills": { "roots": [] },
  "plugins": { "paths": [] },
  "workflows": { "paths": [], "tickIntervalSecs": 60 },
  "standingOrders": [],
  "daemon": {
    "port": 3141,
    "maxSessions": 50,
    "sessionIdleTimeoutSecs": 3600,
    "sessionCleanupIntervalSecs": 300
  }
}
```

Unknown or uncompiled features and providers fail during Bundle preflight.
Profile map keys must match profile IDs, revisions must be positive, and
feature instance IDs must be unique.
The supplied bundles mount each feature under the instance ID matching its
feature ID. Other instance IDs are rejected before runtime stores open; the
core snapshot and registry types retain exact instance identity support.

`agents.runBudget` is optional. Omitting the object, or any individual field,
leaves that dimension unlimited.

## Interfaces

The binary supports:

- interactive and plain chat through the daemon;
- local daemon lifecycle and bootstrap/offline commands;
- daemon-backed memory operator commands;
- daemon-backed graph and workflow operator commands;
- daemon-backed MCP, skill, catalog, log, and extension inspection.

`GET /health` reports Bundle name and the active feature profile identity,
digest, and feature list. Endpoints for unavailable optional capabilities
return `feature_unavailable` rather than constructing hidden fallback services.
`POST /chat/{session_id}/cancel` explicitly cancels an active chat turn; SSE
disconnect alone does not.

The versioned client control plane starts with `GET /v1/bootstrap`, which
returns the daemon identity, data root, active Feature Profile, routes, tools,
sessions, tasks, extensions, and metrics. `GET /v1/events` multiplexes
conversation, task, and sub-agent updates with sequence numbers. A lagging or
reconnected client receives a resync signal and reloads its session snapshot
from `GET /v1/sessions/{session_id}`. Every non-health daemon request requires
the per-install 0600 local capability. Client-control, chat, graph, and
workflow routes also require the matching API-version header; the optional
bearer token remains an additional policy layer.

Session snapshots return bounded pages of turns and items through `nextCursor`.
Clients merge those pages before presenting the transcript and retain the current
cursor when retrying a rate-limited page according to `Retry-After`. Large fields carry
previews with original source references; `/history` and `/source` retain access
to the complete bytes. SSE text preserves blank lines and leading whitespace.

Initial setup is served by the daemon before model credentials or the required
agent profile exist. Setup validates the selected bundle before saving choices.
The same bound socket stays reserved while the runtime opens its stores, then
passes directly to the production server. Both executable targets handle the
foreground service arguments before opening a desktop window.
Changing provider or model settings while the daemon is running saves the
validated configuration and reports that `miumiu service stop` followed by
`miumiu service start` is required to use it.

## Verification

```bash
cargo test -p miumiu-core
cargo test --workspace
cargo check -p miumiu --no-default-features --features bundle-minimal
cargo check -p miumiu --no-default-features --features bundle-research
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

MiuMiu pins the Nucleus lifecycle dependency. The context integration uses the
sibling `../mmdb` workspace, including its versioned context, checkpoint and
redaction contracts. Validate both workspaces together.
