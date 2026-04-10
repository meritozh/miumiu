# MiuMiu v4 Deno Migration — Handoff Document

**Date:** 2026-04-10
**Branch:** `v4/phase1-scaffold` (49 commits ahead of `master`)
**Status:** All 9 architecture phases complete. Runtime integration pending.

---

## What This Project Is

MiuMiu is a **self-improving local-first personal AI agent** — Claude-like in style but designed to run as a single binary on the user's machine, store memory locally, and evolve that memory over time through "dream" cycles (background batch processing during idle periods).

The repo originally contained a Node.js/TypeScript prototype in `apps/` and `packages/`. **Phases 1-9 are a complete Deno rewrite in `src/`** following a fresh architecture spec, kept side-by-side with the old prototype for reference.

---

## Critical Working Principles

These were established during the migration and **must be preserved**:

1. **Ask before adding dependencies.** Every new library, JSR module, or npm package requires user approval before introduction. Present trade-offs if multiple options exist.
2. **Local-first.** No external services for core operation. SQLite for storage, Markdown for knowledge, configurable LLM provider only for reasoning.
3. **Config over env vars.** API keys live in `~/.miumiu/config.json`, env vars are only a fallback.
4. **Fresh rewrite, not a port.** The old Node code in `apps/` and `packages/` is reference material — not migration source. The new `src/` follows v4 architecture strictly.
5. **TDD for non-trivial code.** Tests first, then implementation. Pure functions are fully testable; LLM-touching code has heuristic fallbacks.

See `/Users/gaowanqiu/.claude/projects/-Users-gaowanqiu-Develop/memory/feedback_dependency_approval.md` for the saved feedback memory.

---

## Key Architecture Decisions

| Decision | Choice | Why |
|----------|--------|-----|
| Runtime | **Deno 2.x** | v4 spec target, single binary via `deno compile` |
| Storage | **SQLite + FTS5** (`node:sqlite`) | Truly local; Deno KV would have been a remote service |
| LLM abstraction | **`pi-ai` via `npm:` specifier** | Already used in old code, handles multi-provider chaos |
| Vector search | **Deferred** | FTS-only for now; sqlite-vec can come later |
| MCP client | **Official `@modelcontextprotocol/sdk`** | SSE + OAuth + protocol correctness worth the dep weight |
| Migration strategy | **Fresh rewrite** | v4 is a clean architectural redesign, not a refactor |
| Agent memory scope | **Full visibility for all agents** | No scoping between main and subagents |

The full design spec is at `docs/superpowers/specs/2026-04-09-v4-deno-migration-design.md`. **Note:** `docs/superpowers/` is in `.gitignore`, so the spec and 9 plan files are local-only, not in git history.

---

## Source Layout (`src/`)

```
src/
├── main.ts                       # CLI entry point (Phase 9)
├── mod.ts                        # Root barrel export
├── memory/                       # Phase 3
│   ├── db.ts                     # node:sqlite wrapper, WAL+FTS5
│   ├── paths.ts                  # ~/.miumiu/ directory layout
│   ├── schema.ts                 # 7 tables + FTS5 triggers
│   ├── store.ts                  # CRUD + UPSERT + FTS search
│   ├── retriever.ts              # Weighted ranking
│   ├── judge.ts                  # LLM scoring + heuristic fallback
│   ├── extractor.ts              # LLM extraction + fallback
│   ├── evolution.ts              # Signals, foreground/dream policy, tier promotion
│   ├── dream.ts                  # Near-duplicate detection, batch merging
│   ├── knowledge.ts              # Markdown knowledge base
│   ├── types.ts                  # Domain types
│   └── mod.ts
├── llm/                          # Phase 2
│   ├── router.ts                 # Wraps pi-ai with task-based routing
│   ├── config.ts                 # Config validation + route resolution
│   ├── types.ts
│   └── mod.ts
├── hooks/                        # Phase 4
│   ├── engine.ts                 # Typed event bus, before/after, error isolation
│   ├── types.ts
│   └── mod.ts
├── house/                        # Phase 4
│   ├── broker.ts                 # Permission ticket broker
│   ├── types.ts
│   └── mod.ts
├── tools/                        # Phase 5
│   ├── registry.ts               # Interface/impl split, House-gated execution
│   ├── types.ts
│   ├── interfaces/builtins.ts    # 9 built-in tool interfaces
│   ├── implementations/
│   │   ├── file_tools.ts         # read, write, edit
│   │   └── search_tools.ts       # glob, grep
│   └── mod.ts
├── transport/                    # Phase 6
│   ├── session.ts                # In-memory session manager
│   ├── http.ts                   # Deno.serve() based server
│   ├── cli.ts                    # CLI arg parser
│   └── mod.ts
├── mcp/                          # Phase 7
│   ├── client.ts                 # MCP manager (stdio/http/sse via SDK)
│   ├── bridge.ts                 # Registers MCP tools into Tool Registry
│   ├── types.ts
│   ├── sdk-shim.d.ts             # Ambient types for SDK subpath imports (workaround)
│   └── mod.ts
├── agent/                        # Phase 8
│   ├── pool.ts                   # Agent lifecycle, concurrency limits
│   ├── types.ts
│   └── mod.ts
├── broker/                       # Phase 8
│   ├── broker.ts                 # Task priority queue, state transitions
│   ├── types.ts
│   └── mod.ts
└── supervisor/                   # Phase 8
    ├── supervisor.ts             # Health monitoring, stuck task recovery
    └── mod.ts
```

---

## Tech Stack

| Layer | Choice |
|-------|--------|
| Runtime | Deno 2.7.11 |
| Storage | `node:sqlite` (built into Deno, FTS5 compiled in) |
| LLM | `npm:@mariozechner/pi-ai@^0.66.1` (multi-provider abstraction) |
| MCP | `npm:/@modelcontextprotocol/sdk@^1.29.0/` (note leading slash for URL-parseable import) |
| HTTP | `Deno.serve()` (built-in) |
| Test | `deno test` + `jsr:@std/assert` + `jsr:@std/testing/bdd` |

**No** external dependencies beyond pi-ai and the MCP SDK. Everything else is built-in.

### deno.json import map

```json
"imports": {
  "@mariozechner/pi-ai": "npm:@mariozechner/pi-ai@^0.66.1",
  "@modelcontextprotocol/sdk/": "npm:/@modelcontextprotocol/sdk@^1.29.0/"
}
```

The leading slash on `npm:/@modelcontextprotocol...` is required for Deno's URL parser to handle the version range with subpath imports.

---

## How to Run / Test / Compile

```bash
# Run tests (45 tests, 139 steps)
deno task test

# Lint
deno task lint

# Format check
deno task fmt --check

# Type check
deno task check

# Compile native binary (~252 MB on macOS arm64)
deno task compile
./miumiu help
./miumiu --version

# Cross-compile
deno task compile:darwin-arm64
deno task compile:darwin-x64
deno task compile:linux-x64
deno task compile:all
```

---

## Phase Completion Map

| Phase | Module | Tests | Status |
|-------|--------|-------|--------|
| 1 | Scaffold + SQLite + FTS5 | 10 | ✅ |
| 2 | LLM Router (pi-ai) | 12 | ✅ |
| 3 | Memory Layer (full) | 23 sub-tests across 9 files | ✅ |
| 4 | Hook Engine + House Broker | 13 | ✅ |
| 5 | Tool Registry + 9 built-ins | 12 | ✅ |
| 6 | Session + HTTP + CLI parser | 15 | ✅ |
| 7 | MCP Client + Bridge | 7 | ✅ |
| 8 | Agent Pool + Broker + Supervisor | 19 | ✅ |
| 9 | Single Binary | (compile verified) | ✅ |

**Total:** 45 test cases / 139 test steps / 49 source files / 26 test files / 49 commits.

---

## Working CLI

```bash
$ ./miumiu help                  # ✅ Shows full help
$ ./miumiu --version             # ✅ "miumiu 0.1.0"
$ ./miumiu config                # ✅ Shows config path, reads file if exists
$ ./miumiu chat                  # ⚠️  Stub — needs runtime integration
$ ./miumiu service status        # ⚠️  Stub
$ ./miumiu service start         # ⚠️  Stub
$ ./miumiu service stop          # ⚠️  Stub
$ ./miumiu evolution history     # ⚠️  Stub
```

The bootstrap of `~/.miumiu/` (config dir, state dir, knowledge dirs, etc.) **does** happen on every CLI invocation — it's wired in `main.ts` via `bootstrapDirectories(paths)`. Set `MIUMIU_ROOT=...` to override the location for testing.

---

## Known Gaps (Future Work)

The architecture is complete but **runtime integration** between the layers is not yet wired. These are "connect the dots" tasks, not new architecture:

### High priority (needed for working chat agent)
1. **Chat loop wiring** in `main.ts cmdChat()`:
   - Load config → instantiate LLM Router, Memory Store, Hook Engine, Tool Registry, House
   - Create a session via `createSessionManager()`
   - On each user input: retrieve memories, build context, stream LLM response, append to session, fire foreground evolution hooks
   - The pieces all exist — they need to be composed
2. **Daemon process** in `cmdService("start")`:
   - Spawn detached Deno process running a loop
   - Loop: heartbeat → check idleness → run dream batch via `runDreamBatch(store, candidateIds)`
   - Write PID to `paths.pidFile`, signal handling for SIGTERM/SIGINT
3. **`evolution history` command**:
   - Read `getRecentEvolutionActions(limit)` from store, format and print

### Medium priority
4. **Service status/stop commands** — read PID file, send signal
5. **Memory judge LLM prompt** — currently has a basic prompt + JSON parsing, may need iteration based on real LLM output
6. **Memory extractor LLM prompt** — same
7. **WebSocket transport** — deferred from Phase 6 (HTTP works, WS would add streaming to web clients)

### Low priority / nice-to-have
8. **`config edit` mode** — currently config command just prints; could open `$EDITOR`
9. **Vector embeddings** — `sqlite-vec` integration for semantic retrieval beyond FTS
10. **Cross-platform CI** — verify binaries actually work on Linux from a real Linux box

---

## Key Implementation Notes

### Memory Layer

- **Schema version:** 1 (in `src/memory/schema.ts` `SCHEMA_VERSION` constant)
- **FTS5 triggers** auto-index `memory_records` content/summary on insert/update/delete
- **Retriever ranking formula:** `importance*0.45 + confidence*0.25 + min(mentions,10)*0.04 - contradictionRisk*0.35` plus lexical overlap boost (content*0.3, summary*0.2) and same-day date boost (+0.35)
- **Tier promotion thresholds:**
  - Long: importance ≥ 0.9 AND coreIdentity ≥ 0.9 AND mentions ≥ 3
  - Middle: importance ≥ 0.6 OR mentions ≥ 2 OR reuse ≥ 2
  - Conflicted: contradictionRisk ≥ 0.8
- **Dream near-duplicate threshold:** token overlap ≥ 0.75 AND shared tokens ≥ 2 AND no preference direction conflict (positive vs negative)
- **Dream stop words** (subset of normal stop words): `a, an, and, during, for, in, is, my, of, prefer, the, to, user`
- **Foreground evolution:** `mentionStrength >= 3` triggers immediate promotion; identity-critical or contradicted memories defer to dream
- **Dream evolution:** `staleness >= 10000ms && mentions == 0 && reuse == 0` triggers prune; `reuse >= 3` triggers promotion

### Pi-ai Integration

- pi-ai exposes `getModel(provider, modelId)`, `streamSimple()`, `completeSimple()`, `getEnvApiKey()`
- The router uses `apiKey` option in stream/complete to pass keys from config
- Provider/model strings are passed as `as any` because pi-ai's types are narrowly typed for known providers; the lint rule is suppressed with a `// deno-lint-ignore no-explicit-any` comment

### MCP Integration

- The official SDK requires a **type shim** at `src/mcp/sdk-shim.d.ts` because Deno's type checker can't resolve the SDK's wildcard `./*` exports through subpath imports. Runtime resolution works fine, but `deno check` fails without the shim.
- Tools are namespaced as `serverName:toolName` in the registry (e.g., `exa:web_search`)
- All MCP tools are gated with `requiredTickets: ["carrier"]` since they're external execution

### Hook Engine

- Sync and async handlers both supported
- `before` hooks can cancel the operation by returning `{ cancelled: true, reason: "..." }`
- `after` hooks are informational only, errors are caught and forwarded to `onError` callback
- Handler errors **never** crash the system

### House Broker

- Default policies are passed at creation: `createHouse(policies, hookEngine)`
- Each request emits `house:request` then either `house:grant` or `house:deny`
- Before hooks on `house:request` can cancel the entire flow with a custom reason

### Tool Registry

- Multiple implementations per interface supported (highest priority wins)
- Execution flow: validate agent type → resolve impl → House ticket request → `tool:before` hook → execute → `tool:after` hook → return
- MCP tools are registered alongside built-ins via `registerMcpTools(manager, registry)` from `src/mcp/bridge.ts`

### Compile Workaround

- `node:sqlite` works perfectly with `deno compile` — no FFI bundling issues, the feared Phase 1 risk did not materialize
- Binary size is ~252 MB on macOS arm64, mostly from bundled `node_modules` (pi-ai's provider SDKs and MCP SDK each pull large dep trees)

---

## Old Node.js Codebase (Reference Only)

The old prototype still exists at:
- `apps/cli/`, `apps/daemon/`
- `packages/memory/`, `packages/runtime-core/`, `packages/service/`
- `tests/e2e/`

These are **excluded** from Deno's lint/check/test via `deno.json` `exclude` field. They were used as algorithm reference for Phase 3 (memory layer) — the dream/scoring formulas and SQL DDL were ported conceptually, not literally. They should be kept as reference until the new code is fully wired into a working chat loop, then can be deleted.

---

## Testing Notes

- Tests use temporary directories (e.g., `/tmp/miumiu-test-${Date.now()}`) — no state pollution between tests
- LLM-touching code (judge, extractor) is tested with `null` router which forces fallback
- HTTP server tests use port 3142 (non-default) to avoid conflicts
- MCP tests use mock manager objects, no real MCP server connections needed
- Run a single test file: `deno test --allow-read --allow-write --allow-env --allow-ffi --allow-net --allow-run tests/memory/store_test.ts`

---

## Important Files for the Next Session

If you're picking this up, read these in order:

1. **`docs/superpowers/specs/2026-04-09-v4-deno-migration-design.md`** — full architectural spec (gitignored, local only)
2. **`HANDOFF.md`** — this file
3. **`src/mod.ts`** — root barrel showing all exported modules
4. **`src/main.ts`** — current CLI entry point (most stubs are here)
5. **`deno.json`** — tasks, imports, exclude config
6. **The 9 plan files at `docs/superpowers/plans/2026-04-10-phase{1..9}-*.md`** — detailed task breakdown for each phase, useful as historical record (gitignored, local only)

Memory bank for the project lives at `/Users/gaowanqiu/.claude/projects/-Users-gaowanqiu-Develop/memory/` — particularly `feedback_dependency_approval.md`.

---

## Git Branch Status

```
v4/phase1-scaffold (current)
└── 49 commits ahead of master
    ├── Phase 1: 8 commits (scaffold, deno.json, src layout, db, FTS5, paths, compile)
    ├── Phase 2: 5 commits (LLM router, types, config, compat test)
    ├── Phase 3: 11 commits (memory: types, schema, store, retriever, judge, extractor, evolution, dream, knowledge)
    ├── Phase 4: 5 commits (hooks types/engine, house types/broker, barrel)
    ├── Phase 5: 4 commits (tool types, registry, builtins, barrel)
    ├── Phase 6: 4 commits (session, http, cli, barrel)
    ├── Phase 7: 5 commits (MCP types, client, bridge, sdk dep, barrel)
    ├── Phase 8: 4 commits (agent pool, broker, supervisor, barrel)
    └── Phase 9: 3 commits (main.ts, gitignore, cross-platform compile)
```

The branch is ready to either:
- **Merge to master** (architecture is complete, runtime integration can happen on master)
- **Continue iterating** on the same branch (wire up the runtime gaps before merging)

---

## TL;DR for the Next Session

You're inheriting a working Deno project with all 9 phases of the v4 architecture complete. **45 tests pass, lint/fmt/check clean, single binary compiles**. The architectural pieces (memory, LLM, hooks, house, tools, transport, MCP, agents, broker, supervisor) all exist, are tested, and export through `src/mod.ts`.

**What's missing:** the chat command in `src/main.ts cmdChat()` is a stub. The next obvious work is wiring the existing pieces together so `./miumiu chat` actually streams an LLM response with memory context. Everything you need is already in `src/`. Read `cmdChat()` in `main.ts`, then `createRouter` in `src/llm/router.ts`, `createMemoryStore` in `src/memory/store.ts`, `retrieveMemories` in `src/memory/retriever.ts`, and compose them.

**Before adding any new dependency, ask the user.**
