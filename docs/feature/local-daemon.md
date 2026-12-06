# Local daemon and client protocol

Status: shipped

Desktop, CLI and TUI clients share one daemon per data root. Configuration, state and capability negotiation belong to that daemon.

## Architecture

MiuMiu separates its control plane from its data plane.

```text
Desktop / CLI / TUI / plain chat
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
  |-- Work Runtime / Driver (optional)
  `-- Memory / Skills / MCP / Workflow
```

Nucleus owns service activation, effect registrations and shutdown order. The
daemon passes its selected catalog to `miumiu-bundle::boot`. Each catalog entry
supplies both a mount name and its factory. Boot validates the configuration
before opening storage and waits for teardown if mounting or resolving a
required service fails. After mounting, the daemon resolves typed services from
the app and reconciles unfinished work.

[`Runtime`](../../src/runtime/chat_runtime.rs) is a narrow facade over the mounted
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

`config.json` requires an `agents` section and `llm` section when Runtime starts.
`llm.routing` may be empty (`{}`) when a user skips initial provider setup so
the workspace can open before credentials are configured; once any route is set,
all four required task routes (`chat`, `memory_dream`, `memory_lawyer`, `general`)
and their credentials must validate. The first-run stub uses the selected Bundle's
built-in profile.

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

Work profile grants and concurrency are described in [Persistent work](persistent-work.md). Optional model, token and time budgets apply per run. An omitted dimension is unlimited.

## Interfaces

The binary supports:

- interactive and plain chat through the daemon;
- local daemon lifecycle and bootstrap/offline commands;
- daemon-backed memory operator commands;
- daemon-backed graph and workflow operator commands;
- daemon-backed MCP, skill, catalog, log, and extension inspection.

`GET /health` reports Bundle name and the active feature profile identity,
digest, and feature list. Before sending any control-plane credentials, local
clients challenge `GET /health` with a fresh `x-miumiu-health-nonce` and verify
the daemon's keyed `x-miumiu-identity-proof` against the per-install `0600`
capability, API version, and data root, with HTTP redirects disabled. Unverified
listeners never receive credentials; local clients stop and replace an
unverified listener at most once only when `miumiu.pid`, `/health`, and OS
process inspection confirm it is an outdated same-user `miumiu` or
`miumiu-desktop service start --foreground` daemon for the same data root. Endpoints
for unavailable optional capabilities
return `feature_unavailable` rather than constructing hidden fallback services.
`POST /chat/{session_id}/cancel` explicitly cancels the matching active request; SSE disconnect alone does not. `/chat` accepts a stable `messageId` with separate canonical and model inputs plus validated local `attachments` (`<= 32 MiB`). First admission streams SSE; an identical retry returns the original Run and durable receipt as JSON, and a changed payload conflicts. Clients can also edit and resubmit (`POST /v1/sessions/{session_id}/history` with `TruncateFrom`) or durably fork (`POST /v1/sessions/{session_id}/fork`).

The versioned client control plane starts with `GET /v1/bootstrap`, which returns the daemon identity, data root, active Feature Profile, routes (`chatRoute` including optional `reasoningEffort`), tools, `projects`, `sessions`, tasks, extensions, and metrics. Project management (`GET/POST /v1/projects`, `PATCH/DELETE /v1/projects/{project_id}`), session metadata (`PATCH /v1/sessions/{session_id}`), model routing (`POST /v1/models/chat-route`), workspace browsing (`GET /v1/workspace/files`), and desktop/provider settings (`GET/POST /v1/settings` returning masked API keys and `appearance`) expose state consistently across clients. `GET /v1/events` multiplexes conversation, project/session updates, task, and sub-agent updates with sequence numbers. A lagging or reconnected client receives a resync signal and reloads its session snapshot from `GET /v1/sessions/{session_id}`. Every non-health daemon request requires the per-install 0600 local capability. Client-control, chat, graph, and workflow routes also require the matching API-version header; the optional bearer token remains an additional policy layer.

Session snapshots return bounded pages of turns and items through `nextCursor`.
Clients merge those pages before presenting the transcript and retain the current
cursor when retrying a rate-limited page according to `Retry-After`. Large fields carry
previews with original source references; `/history` and `/source` retain access
to the complete bytes. SSE text preserves blank lines and leading whitespace.

Initial setup is served by the daemon before model credentials or the required
agent profile exist. Setup validates the selected bundle before saving choices,
or accepts `POST /v1/setup/skip` to persist an unconfigured `llm.routing` (`{}`)
so the user can enter the workspace immediately and configure providers later.
The same bound socket stays reserved while the runtime opens its stores, then
passes directly to the production server. Both executable targets handle the
foreground service arguments before opening a desktop window.
Changing provider credentials, endpoints, or model routes via `POST /v1/settings`
saves the validated configuration and hot-reloads the live model registry without
restarting the daemon; changing `workspaceRoot` still reports that a daemon
restart (`miumiu service stop` followed by `miumiu service start`) is required.
