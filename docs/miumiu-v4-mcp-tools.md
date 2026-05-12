# MiuMiu — Latest Architecture

## Design Philosophy

MiuMiu is a Rust-first, local personal assistant runtime. It runs as a local
binary, keeps runtime state in a Turso database file, keeps long-form knowledge
and packages on disk, and connects to external LLM APIs or MCP servers only
through explicit configuration.

The assistant may act proactively only inside user-defined standing orders:
enabled workflow definitions, configured schedules, declared datasource scope,
declared workflow permissions, and House policy. Outside those standing orders,
the assistant proposes actions in chat instead of executing them automatically.

## Core Principles

1. **Local Core** — sessions, memory, tools, hooks, workflows, and orchestration
   stay under the local runtime root.
2. **Rust Runtime** — CLI, TUI, daemon, HTTP, agent loop, MCP client, and storage
   are all part of the Rust binary.
3. **Turso State Store** — structured memory and runtime state live in the local
   Turso database file.
4. **House-Gated Host Access** — filesystem, query, write, and carrier actions
   flow through the permission broker.
5. **Interface-First Tooling** — agents target stable tool contracts; built-ins,
   MCP tools, and executable skills are implementations.
6. **Standing-Order Automation** — periodic assistant automation is declarative,
   auditable, and permission scoped.

## Runtime Layers

| Layer | Responsibility |
|-------|----------------|
| CLI / TUI / HTTP | User-facing transports and daemon control |
| Agent Loop | Text, multimodal input, tool-call iteration, streaming events |
| LLM Router | OpenAI-compatible and Anthropic provider adapters |
| Tool Registry | Built-in tools, MCP tools, and skill script tools |
| House | Ticket policy for privileged local and carrier actions |
| MCP Client Manager | Stdio MCP startup, tool discovery, status tracking |
| Skill Loader | Filesystem `SKILL.md` packages plus scripts/templates/assets |
| Workflow Runner | Scheduled and manual standing-order execution |
| Memory Store | Turso tables plus markdown knowledge paths |

## Storage

The canonical database is `~/.miumiu/state/memory.db`, unless
`database.path` overrides it. Startup initializes schema idempotently and creates
a timestamped database-file backup before the first Turso-backed migration of an
existing memory schema.

The Turso schema preserves memory tables and adds runtime tables for:

- chat sessions, turns, messages, and tool calls
- MCP servers and discovered MCP tools
- skill packages and executable skill scripts
- workflow definitions, runs, step runs, and datasource cursors

Memory search uses Turso's Tantivy-backed FTS index method:
`CREATE INDEX ... USING fts`. It intentionally does not use SQLite FTS5 virtual
tables. A local table-search fallback remains in place for runtimes compiled
without Turso's FTS feature.

## Config

`config.json` remains the single runtime config file. Current top-level
sections are:

- `llm`
- `database.path`
- `workspaceRoot`
- `house`
- `mcp.servers`
- `skills.roots`
- `workflows.paths`
- `workflows.tickIntervalSecs`
- `standingOrders`

Empty `skills.roots` defaults to `~/.miumiu/skills`. Empty `workflows.paths`
defaults to `~/.miumiu/workflows`.

## HTTP Surface

- `POST /chat/new`
- `POST /chat`
- `GET /memory/search`
- `GET /workflows`
- `POST /workflows/{id}/run`
- `GET /workflows/{id}/runs`

`POST /chat` accepts legacy `{ "sessionId", "message" }` bodies and multimodal
`messages` bodies whose final user message contains text/image/tool-result
parts.

## CLI Surface

- `miumiu chat`
- `miumiu service`
- `miumiu config`
- `miumiu workflow list`
- `miumiu workflow run <id>`
- `miumiu mcp status`
- `miumiu skills list`

## Workflow Format

JSON is canonical. YAML is accepted for ergonomics.

Workflow fields:

- `id`
- `enabled`
- `schedule`
- `trigger`
- `datasources`
- `steps`
- `retry`
- `timeout`
- `permissions`

Step kinds:

- `tool`
- `agent`
- `mcpTool`
- `httpFetch`
- `memorySearch`
- `writeMemory`

Scheduled workflows only run when enabled and due. Each run takes a per-workflow
lock, records run and step history, applies retry/timeout policy, updates
datasource cursors, and checks declared standing-order permissions before
performing side effects. Tool and MCP steps also go through House via the
registry.

## Local Layout

```text
~/.miumiu/
├── config.json
├── state/
│   └── memory.db
├── data/
│   └── memory/
│       ├── knowledge/
│       ├── agents/
│       ├── conversations/
│       ├── profile.md
│       └── index.md
├── skills/
├── workflows/
├── hooks/
└── run/
```

## Non-Goals

- Turso Cloud or remote sync as a baseline requirement
- unbounded autonomous execution outside standing orders
- direct tool execution that bypasses House
- a separate sidecar runtime for MCP, skills, or workflows

## Canonical Status

This document is the single source of truth for the current MiuMiu
architecture. Update it in place when the canonical runtime changes.
