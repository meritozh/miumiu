# Plugin composition and feature profiles

Status: shipped

MiuMiu uses **compile-time static plugin composition** within a single Cargo workspace (`crates/mmdb*` and `crates/nucleus-core` are in-repo; there is no WASM or dynamic runtime plugin loading). A bundle selects the implementations available to the daemon. A feature profile selects which of those capabilities an agent may use. Custom bundles can replace a service or the agent loop while keeping host authorization and durable receipts.

## Bundles

Exactly one default Bundle is selected by Cargo features. If several Bundle
features are enabled, `bundle-standard` has precedence so `--all-features`
remains a valid verification target.

| Bundle | Agent capabilities |
|---|---|
| `StandardBundle` | Full local assistant; persistent work |
| `MinimalBundle` | Chat plus workspace read/write |
| `ResearchBundle` | Workspace read, web, memory, skills; persistent work |

Build examples:

```bash
cargo build
cargo build --no-default-features --features bundle-minimal
cargo build --no-default-features --features bundle-research
```

Provider and feature implementations are separately gated:

```text
provider-custom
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
feature-work  # included by standard/research
```

`Bundle` supplies the static plugin source, mount list, built-in profile,
compiled feature IDs, and compiled provider IDs. Startup mounts Config first,
validates every configured profile and route, and only then atomically mounts
the remaining plugins. A failed activation shuts down the partial App before
returning.

## Feature Scope

Feature profiles are the only source of Agent capabilities. This revision 1 example has no Work grant. New Standard and Research templates use revision 2.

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

## Plugin contracts

A plugin can implement a capability or consume it through `miumiu-contracts`.
The shared crate depends on MiuMiu core types, MMDB record types and Nucleus
service keys. The bundle chooses the service implementations.

| Contract modules | What crosses the boundary | Implementation and ownership |
|---|---|---|
| `llm`, `model`, `agent_loop`, `agent_event` | Model requests, usage, provider model creation, turn phases and streamed events | Provider plugins supply models. The router binds a route, and the selected Loop drives the turn through host-authorized calls. |
| `scope`, `tool`, `prompt`, `workspace` | Tool definitions and handlers, prompt contributions and snapshots, bounded workspace access and approved targets | The registry owns tool scopes and execution checks. The prompt plugin owns contribution order and disposal. The sandbox checks each target. |
| `execution`, `harness`, `work` | Model reservations and settlement, harness capabilities and native receipts, versioned Work commands, grants and operation results | The host issues the lease, chooses the harness, commits effects and settles usage. A serialized Work request carries intent and its expected revision. |
| `session`, `run`, `context`, `working_context`, `memory` | Conversation events, durable run inputs and tool receipts, source pages, per-run pins and memory inference | Session and Run implementations project durable facts. The context and memory owners check access and current source revisions when resolving them. |
| `graph`, `workflow`, `extensions`, `mcp` | Planner and node executor requests, effect uncertainty, workflow definitions and triggers, skill discovery and MCP tool calls | The graph engine persists recovery decisions. The workflow compiler, extension loader and MCP connection manager own their respective execution resources. |
| `log`, `metrics`, `progress`, `paths` | Run log queries, dispatch diagnostics, runtime counters, task and child-agent observations, installation paths | Store, trace, metrics, task, subagent and config plugins publish these views. HTTP and desktop consumers read the same facts. |

Native tool and prompt contributions share the mount group’s feature scope. A plugin resolves it with `ctx.service_key(FEATURE_SCOPES)?.for_component(ctx.scope())`. Registrations have a scoped lifetime. Dropping the
registration removes its contribution from subsequent snapshots. An already
frozen turn keeps its tool and prompt selection. The host rechecks execution
authority before dispatch.

The remaining direct dependencies between plugin packages share implementations.
Extension discovery uses the skill loader. The LLM package and Codex provider
share Codex credential handling from the config plugin. Working Context uses the
context token estimator and supplies the trace plugin's default sink for standalone
callers. The daemon injects its selected sink.

## Plugin Composition

Host plugins provide shared runtimes:

- config and paths;
- runtime store and metrics;
- LLM registry, provider adapters, agent loop, dispatch trace, and router;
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

## Tool Runtime

[`ToolRegistry`](../../src/tools/registry.rs) stores tools by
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

[`PromptRuntime`](../../src/agent/prompt.rs) is a scoped, generation-safe
contribution registry. Contributions have stable IDs, priorities, targets, and
optional feature requirements.

The core persona does not claim optional tools. Web guidance is included only
when `network/web` is present.

[`AgentFactory`](../../src/agent/factory.rs) creates each Agent with:

- a distinct process-local feature scope;
- one immutable feature snapshot;
- a prompt snapshot filtered by that feature set;
- access to ToolRuntime snapshots for the same scope.

[`SessionRuntime`](../../src/runtime/chat_runtime.rs) owns the default and named
sessions. Semantic recall and capture run only when the session profile contains
`knowledge/memory`.

## Workspace and ownership

The root package contains the daemon, transports and code that needs a live
Work authorization or coordinates several services. The following workspace
packages define the shared types and provide their implementations.

| Packages | Responsibility |
|---|---|
| [mmdb](../../crates/mmdb/) and [nucleus-core](../../crates/nucleus-core/) | In-repo embedded context, evidence memory, and state store (`mmdb`) and compile-time plugin container/effect lifecycle (`nucleus-core`) |
| [miumiu-core](../../crates/miumiu-core/) | Run and Work identity, feature scopes and snapshots, tool effects and outcomes |
| [miumiu-contracts](../../crates/miumiu-contracts/src/lib.rs) | Rust interfaces, scoped service keys and durable facts exchanged between plugins and the host |
| [miumiu-bundle](../../crates/miumiu-bundle/) and [composition](../../src/composition/) | A single daemon startup path, ordered plugin factories, product grants and typed service registration |
| [miumiu-native](../../crates/miumiu-native/) | NSH native module (`"miumiu/native"`, declared in root [nsh.json](../../nsh.json)) owning the default `LocalDaemonHost` discovery/spawn bridge, daemon HTTP/SSE operations, attachments, artifacts and macOS desktop helpers for [desktop/](../../desktop/) TSX |
| [plugin-config](../../crates/plugin-config/) and [plugin-store](../../crates/plugin-store/) | Validate configuration, resolve paths and check database compatibility before recovery |
| [plugin-llm](../../crates/plugin-llm/), the provider packages, [plugin-loop](../../crates/plugin-loop/) and [plugin-trace](../../crates/plugin-trace/) | Resolve models, implement provider requests, schedule authorized model and tool steps, and record dispatch outcomes |
| [plugin-tools](../../crates/plugin-tools/), [plugin-sandbox](../../crates/plugin-sandbox/), [plugin-workspace](../../crates/plugin-workspace/), [plugin-shell](../../crates/plugin-shell/) and [plugin-web](../../crates/plugin-web/) | Contribute native tools, enforce rooted file access, own child process groups and validate HTTP redirects. The plugin-tools crate retains the former import path |
| [plugin-context](../../crates/plugin-context/), [plugin-working-context](../../crates/plugin-working-context/) and [plugin-memory](../../crates/plugin-memory/) | Read and record MMDB originals, bound the model window, persist per-run references and control evidence disclosure |
| [plugin-runs](../../crates/plugin-runs/), [plugin-graph](../../crates/plugin-graph/) and [plugin-workflow](../../crates/plugin-workflow/) | Own durable run records, graph revisions, validation, frontier changes and workflow compilation |
| [plugin-sessions](../../crates/plugin-sessions/), [plugin-agents](../../crates/plugin-agents/) and [plugin-prompts](../../crates/plugin-prompts/) | Restore and evict sessions, project conversations, track subagents and assemble scoped prompts |
| [plugin-skills](../../crates/plugin-skills/), [plugin-extensions](../../crates/plugin-extensions/) and [plugin-mcp](../../crates/plugin-mcp/) | Discover validated extensions, implement skill scripts and manage bounded MCP connections |
| [plugin-metrics](../../crates/plugin-metrics/) and [plugin-tasks](../../crates/plugin-tasks/) | Publish runtime counters and background-task progress |
| [Work](../../src/work/) and [runtime](../../src/runtime/) | Issue execution leases, validate inputs, commit work-owned child graphs with the work format fence and settle effects |
| [daemon](../../src/daemon/) and [transport](../../src/transport/) | Expose authenticated commands and state to desktop, CLI and TUI clients |

Model provider registration and loop selection are described in [Execution harnesses](execution-harnesses.md).
