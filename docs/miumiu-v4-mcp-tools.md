# MiuMiu — Latest Architecture

## Design Philosophy

MiuMiu is a **fully local, self-contained** personal AI agent service. It runs on your machine, compiles to a single Deno binary, keeps memory locally in **Deno KV + Markdown**, and may call external LLM APIs or MCP servers only as configured runtime integrations.

### Core Principles

1. **Fully Local Core** — state, memory, hooks, tools, and orchestration stay local.
2. **Non-Blocking Multi-Agent Runtime** — the main agent stays responsive while subagents execute asynchronously.
3. **House-Gated Host Access** — all shell, filesystem, query, and carrier access flows through a permission broker.
4. **Hooks Everywhere** — lifecycle events are observable and extensible across agents, tasks, tools, memory, and MCP.
5. **Interface-First Tooling** — agents target stable tool contracts, not concrete implementations.
6. **MCP as a First-Class Extension Layer** — remote and local MCP tools are discovered and exposed through the same registry as built-ins.

---

## System Overview

```
┌─────────────────────────────────────────────────────────────────────┐
│                            MiuMiu Binary                           │
├─────────────────────────────────────────────────────────────────────┤
│                                                                     │
│  Interface Layer                                                     │
│  HTTP / WS / CLI                                                     │
│          │                                                           │
│          ▼                                                           │
│  Main Agent / Router ───────▶ Agent Pool Manager                     │
│          │                         │                                 │
│          ▼                         ▼                                 │
│      Task Broker / Event Bus ──▶ Subagents                          │
│          │                                                           │
│          ├──────────────▶ House (permission broker)                 │
│          ├──────────────▶ Hook Engine                               │
│          ├──────────────▶ Memory Layer                              │
│          ├──────────────▶ Tool Registry                             │
│          ├──────────────▶ LLM Router                                │
│          └──────────────▶ Supervisor                                │
│                                                                     │
│  Tool Registry = Built-in tool interfaces + active implementations  │
│               + discovered MCP tools                                │
└─────────────────────────────────────────────────────────────────────┘
```

### Primary Runtime Layers

| Layer | Responsibility |
|-------|----------------|
| **Interface Layer** | Accepts HTTP, WebSocket, and CLI requests |
| **Main Agent** | Routes tasks, plans execution, coordinates workers |
| **Task Broker** | Async dispatch, event propagation, retries, cancellation |
| **Agent Pool** | Manages subagent lifecycle and concurrency |
| **House** | Validates and grants tickets for host access |
| **Hook Engine** | Emits and handles lifecycle events |
| **Memory Layer** | Stores structured state and long-form knowledge locally |
| **Tool Registry** | Resolves tool interfaces to active implementations |
| **MCP Client Manager** | Connects to MCP servers and imports tools |
| **Supervisor** | Health checks, heartbeats, stuck-task handling |
| **LLM Router** | Selects models/providers per task |

---

## Memory Architecture

MiuMiu uses a **local-first dual storage model**:

| Storage | Purpose |
|---------|---------|
| **Deno KV** | task state, indexes, caches, agent registry, hook state |
| **Markdown files** | knowledge base, user profile, learnings, conversation logs, skills |

### Memory Rules

- No external memory database is required.
- Markdown is the human-readable source of long-form knowledge.
- Deno KV supports fast lookup, indexes, and runtime state.
- Search uses local indexing and text retrieval, with optional LLM reranking.

### Canonical Local Layout

```
~/.miumiu/
├── config.json
├── data/
│   ├── kv/
│   └── memory/
│       ├── knowledge/
│       ├── agents/
│       ├── conversations/
│       ├── profile.md
│       └── index.md
├── skills/
└── hooks/
```

---

## House Permission Model

No agent talks to the host directly. Every privileged operation requires a House ticket.

### Ticket Domains

- `shell` — command execution
- `read` / `write` — filesystem access
- `query` — search, grep, glob, indexing
- `carrier` — external execution environments such as `uv`, `proto`, or system runtimes

### Enforcement Model

1. Agent requests a tool by interface name.
2. Tool Registry determines the required ticket types.
3. House validates scope, policy, and agent permissions.
4. Approved execution proceeds through the selected implementation.
5. Hook events are emitted before and after execution.

---

## Hook Engine

Hooks make runtime behavior observable and extensible.

### Representative Events

- `agent:spawn`, `agent:start`, `agent:end`, `agent:error`
- `task:create`, `task:dispatch`, `task:progress`, `task:complete`, `task:fail`
- `house:request`, `house:grant`, `house:deny`
- `tool:before`, `tool:after`
- `memory:write`, `memory:read`, `memory:prune`
- `mcp:connected`, `mcp:connect_failed`, `mcp:tool_call`

Hooks may be implemented in TypeScript or external scripts, but the hook engine remains part of the local runtime.

---

## Tool System

Every tool is split into an **interface** and an **implementation**.

### Interface Layer

The interface defines:

- tool name
- human-readable description
- input and output schemas
- required House tickets
- allowed agent types

Agents and LLM prompts see only the interface contract.

### Implementation Layer

Implementations provide executable behavior:

- default built-in implementations
- environment-specific implementations
- user overrides
- MCP-backed implementations registered from remote or local servers

### Registry Rules

- Multiple implementations may exist for the same interface.
- Resolution selects the highest-priority available implementation.
- House validates against the interface, not the implementation.
- Tools are exposed to agents only when an implementation is available.

### Built-in Tool Surface

The core built-in tool interfaces are:

- `read`
- `write`
- `edit`
- `glob`
- `grep`
- `task`
- `web_search`
- `web_fetch`
- `notebook`

### Tool Semantics

- `edit` uses deterministic search-and-replace blocks for precise, context-safe file edits.
- `write` is reserved for whole-file or whole-path create / override / delete operations.
- Partial file mutation belongs to `edit`, not `write`.

---

## MCP Integration

MiuMiu acts as an **MCP client**.

### MCP Model

- Connect to configured MCP servers at startup.
- Discover remote tools dynamically.
- Register discovered tools into the same Tool Registry as built-ins.
- Namespace tools by server, unless an alias is explicitly configured.
- Gate usage by agent type and normal permission policy.

### Typical MCP Sources

- remote streamable HTTP servers such as Exa
- local stdio servers such as GitHub or filesystem providers
- custom internal or personal MCP servers

### Example Naming

- `exa:web_search`
- `exa:get_contents`
- `github:create_issue`
- `filesystem:read_file`

### MCP Runtime Responsibilities

- connect and reconnect clients
- discover and filter server tools
- apply aliasing or prefix rules
- expose tools through the registry
- emit MCP lifecycle hooks

---

## Startup Flow

```
1. Load config
2. Initialize Deno KV + markdown memory paths
3. Start Hook Engine
4. Initialize House
5. Register built-in tool interfaces
6. Register built-in implementations
7. Connect configured MCP servers
8. Discover MCP tools and register them
9. Resolve active implementations in Tool Registry
10. Start interface transports (CLI / HTTP / WS)
11. Accept tasks
```

---

## Canonical Source Layout

```
src/
├── agent/
├── broker/
├── hooks/
├── house/
├── llm/
├── mcp/
├── memory/
├── supervisor/
├── tools/
│   ├── interface.ts
│   ├── registry.ts
│   ├── interfaces/
│   └── implementations/
└── transport/
```

---

## Non-Goals and Pruned Directions

The latest architecture does **not** treat these as core design directions:

- external memory services as a required dependency
- a standalone remote sync engine for memory as part of the baseline runtime
- concrete-tool-only architecture without interface / implementation separation
- MCP as a sidecar afterthought rather than a first-class extension layer
- direct agent host access that bypasses House

---

## Canonical Status

This document is the **single source of truth** for the current MiuMiu architecture.

- It supersedes earlier architecture, tool addendum, and plan documents.
- If future revisions are needed, they should update this document instead of introducing parallel architecture files.
