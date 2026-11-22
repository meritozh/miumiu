# Nucleus-Based MiuMiu Refactor Plan

Design record for the Nucleus composition refactor. The proposal below records its original scope and acceptance criteria. The implemented interfaces and package layout are documented in the current feature contract.

## Original proposal

The design intentionally permits breaking Rust interfaces, configuration, and
runtime-state formats. The objective is a smaller and more coherent agent
architecture whose capabilities are selected as features and assembled through
Nucleus plugins.

Research basis:

- [DeepSeek Harness plugin architecture](https://github.com/meritozh/miumiu/blob/50ea1f00e3188bddc1d49c9d600ee4301cbc47c9/docs/research/deepseek-harness-plugin-architecture.md)
- Nucleus commit `7ae6762721d7b3e6e225129a48478896b2ab9173`
- MiuMiu commit `9dfb2ba`

## Review Verdict

The previous plan should not be implemented as written.

It correctly selected Nucleus as the composition and lifecycle kernel, but it
had four structural problems:

1. It treated most existing structs as peer Nucleus services. DeepSeek Harness
   instead uses a small number of domain registries, with provider and policy
   plugins contributing reversible registrations.
2. It retained `House`, `AgentKind`, tool allowlists, permission tickets, and
   graph permissions beside feature selection. Those mechanisms overlap and
   can disagree.
3. It treated process-global composition as the primary axis. Agent behavior
   should instead be assembled inside an agent scope from an immutable feature
   profile.
4. It assumed Nucleus v0.1 lifecycle behavior was already sufficient for
   durable resources. Its current teardown and error-reporting semantics need
   hardening before it owns stores, workers, MCP processes, or sessions.

## Design Vocabulary

- **Module**: domain logic behind a small interface. Modules do not depend on
  Nucleus.
- **Plugin**: a Nucleus adapter that constructs modules, registers
  contributions, and owns their lifecycle.
- **Domain registry**: a deep module that owns registration conflicts,
  snapshots, execution, and invariants for one domain.
- **Feature**: a user-selectable agent capability such as workspace read, web,
  memory, or delegation. A feature may contribute tools, prompt sections,
  interceptors, and lifecycle resources.
- **Bundle**: the compile-time set of available plugin factories and built-in
  feature profiles.
- **Feature profile**: the immutable runtime selection and configuration of
  features mounted into one agent scope.
- **Agent scope**: a Nucleus scope containing one agent's feature plugins.
  Nucleus `ScopeId` is process-local and is never persisted.

## Core Decision

Nucleus is the control plane:

- service availability and dependency-driven activation;
- plugin/fiber ownership;
- reversible registration and cleanup;
- host and agent scopes;
- startup diagnostics.

Domain modules remain the data plane:

- Rig model streaming;
- tool execution;
- conversation event streaming;
- durable run and graph transitions;
- memory transactions;
- storage.

Nucleus `Context` must not escape plugin adapters. Domain modules receive
ordinary typed constructor dependencies.

## Target Architecture

```text
                    Compiled Bundle
                          |
                  Nucleus StaticSource
                          |
           +--------------+---------------+
           |                              |
       Host Scope                    Agent Scope
           |                              |
  +--------+---------+          +---------+----------+
  | domain registries |          | mounted features   |
  | stores and workers|          | scoped contributions|
  +--------+---------+          +---------+----------+
           |                              |
           +-----------+------------------+
                       |
                 Agent Factory
                       |
                Turn Coordinator
                       |
                Runtime Facade
                       |
              CLI / TUI / Daemon
```

The dependency direction is:

```text
core <- llm
core <- tools
core <- runtime
runtime <- mmdb
agent <- core + llm + tools + runtime
memory <- core + llm + runtime + mmdb
graph <- core + llm + tools + runtime + memory
app <- all domain crates + nucleus
transport <- app
```

No domain crate may depend on `miumiu-app` or Nucleus.

## Permission Model Replacement

### Delete

Remove these concepts completely:

- `House`
- `HousePolicy`
- `TicketRequest` and `TicketResult`
- `AgentKind`
- `Tool.required_tickets`
- `Tool.allowed_agent_types`
- `GraphNode.required_permissions`
- template/candidate `required_permissions`
- `house` configuration
- CLI and daemon `requiredPermissions` fields

Ticket identifiers are not durable authority and are never consumed after
issuance. Per-turn ticket counts are generic quotas expressed through a
permission abstraction; they belong in agent execution limits.

### Replace With Feature Visibility

An agent can only see and invoke contributions from features mounted in its
scope. There is no second authorization lookup at dispatch time.

First-party feature identifiers:

| Feature | Contributions |
|---|---|
| `workspace/read` | read, glob, grep tools |
| `workspace/write` | write and edit tools |
| `process/shell` | shell tool and process adapter |
| `network/web` | web search and fetch tools |
| `knowledge/memory` | recall context and memory operator tools |
| `extension/skills` | selected skill tools and prompt contribution |
| `extension/mcp` | selected MCP server tool projections |
| `orchestration/delegate` | child-agent tool and subagent view |
| `orchestration/workflow` | workflow tools and scoped workflow engine |

Feature IDs are validated, namespaced strings because external packages must be
representable. First-party code uses constants rather than string literals.

Feature visibility is not the operating-system security boundary:

- workspace modules still canonicalize paths and enforce size limits;
- shell execution still requires a fail-closed process sandbox;
- web clients still reject private/reserved destinations and unsafe redirects;
- effect contracts still govern retry, reconciliation, and compensation;
- graph approval nodes remain explicit workflow control.

Resource limits move to the module that understands them:

- `max_tool_calls_per_turn` and parallelism belong to Agent Loop;
- file limits belong to Workspace;
- process timeout belongs to Shell;
- network limits belong to Web;
- child depth and concurrency belong to Delegate.

### Scope Semantics

Each session creates one agent scope from a named feature profile.

- A profile is fully resolved before the agent is published.
- Required feature activation failure aborts and disposes the whole scope.
- A profile is immutable for the lifetime of the session.
- Profile edits affect new sessions only.
- A turn captures one immutable feature snapshot.
- A child agent receives an explicit subset of its parent's feature instance
  IDs, so the same feature name cannot be reintroduced with broader config.
- Preventing recursive delegation is expressed by omitting
  `orchestration/delegate` from the child profile, not by checking
  `AgentKind::Subagent`.
- Depth and concurrency limits still apply even when a child profile includes
  delegation deliberately.

The durable identity is `profile_id + profile_revision + feature_digest`.
Process-local Nucleus scope IDs are never written to storage.

## Domain Registries

### LLM Runtime

`LlmRuntime` owns provider routes, model metadata, routing, retry
interceptors, and immutable prepared calls.

Each provider plugin registers one adapter and receives a generation-aware
registration token. Replacing a provider is atomic. Dropping an old token
cannot unregister a newer adapter.

The current provider `match` dispatch is removed.

### Tool Runtime

`ToolRuntime` owns:

- scoped tool definitions;
- duplicate and shadowing rules;
- immutable per-turn snapshots;
- input/output schema validation;
- execution and panic containment;
- typed pre/around/post interceptors;
- result and topology events.

Execution requires a `ToolSetSnapshot`; there is no public global
`execute(name, context)` path. This prevents callers from selecting an
arbitrary scope or invoking a tool that was not exposed to the model.

Tool registration returns a generation-aware `ToolRegistration`. Unregistering
an old registration cannot remove a replacement.

`ToolEffectContract` and `MemoryExposureContract` remain because they describe
durability and data exposure, not permission.

### Prompt Runtime

`PromptRuntime` owns ordered, scoped prompt contributions. Persona, standing
orders, dynamic time/workspace context, skills, and recalled memory register
independent contributions.

Canonical user content stays outside this registry. A contribution can affect
provider input but cannot rewrite durable user evidence.

### Session and Agent Runtime

`AgentRuntime` publishes one `AgentFactory`. The Rig loop is the initial
factory implementation.

`SessionRuntime` owns session creation, restoration, lookup, eviction, and
scope disposal. A session contains an agent, a frozen feature profile, and its
turn serialization lock.

`TurnCoordinator` remains a deep module. Its durable ordering is not an
interceptor chain:

1. create durable run and conversation start;
2. begin memory transaction when the memory feature is mounted;
3. freeze prompt, model route, and tool snapshots;
4. run the model/tool loop;
5. commit conversation and tool outcomes;
6. complete or fail the run;
7. close the memory transaction and enqueue post-processing.

Plugins may observe committed metadata, but cannot reorder or veto these
steps.

### Graph Runtime

Graph schema v2 removes all permission fields.

A tool node pins:

- tool name;
- input/output schema hash;
- effect contract;
- tool registration generation.

A graph run also pins the feature profile digest. Resume fails closed with
`incompatible_feature_snapshot` if the required tool generation is no longer
available. Required features shown to operators are derived from pinned tools;
they are not a second source of authority.

## Plugin Inventory

### Host Plugins

- configuration and paths;
- runtime store;
- metrics;
- LLM runtime;
- LLM provider adapters;
- tool runtime;
- prompt runtime;
- session runtime;
- agent factory;
- evidence memory runtime and worker;
- graph runtime;
- workflow catalog;
- skill catalog;
- subagent registry;
- extension package catalog.

### Feature Plugins

- workspace read;
- workspace write;
- shell;
- web;
- memory context/tools;
- skills;
- each configured MCP source;
- delegate;
- workflow.

### Policy Plugins

- LLM retry and circuit breaking;
- tool timeout;
- repetitive-call detection;
- tool-result pruning;
- metrics and tracing observers.

Policy plugins register typed interceptors in their domain registry. They do
not use Nucleus JSON waterfall for model streams or large tool payloads.

### Outside the Plugin Kernel

CLI, TUI, and daemon remain outer adapters over `Runtime`. They select a
bundle, start it, and render or transport events. They do not own agent
semantics.

Portable Agent Plugin packages are renamed to extension packages in MiuMiu.
They remain restricted Skill/MCP inputs and never receive the native Nucleus
context.

## Nucleus Prerequisites

Before Nucleus owns durable MiuMiu resources, change `nucleus-core`:

1. Add typed `ServiceKey<T>` for native plugins while preserving string IDs for
   diagnostics and Wasm bridging.
2. On provider removal, mark its services unavailable, quiesce and dispose
   dependent fibers first, then dispose the provider.
3. Make async disposers fallible and return an aggregated shutdown report.
4. Add batch mount validation and rollback so failed startup never publishes a
   partially active application.
5. Add tests for dependency-ordered teardown, disposer failure aggregation,
   startup rollback, scoped shadowing, and concurrent provider replacement.

MiuMiu pins the resulting Nucleus commit. It does not depend on
`nucleus-loader` or `nucleus-wasm` in this refactor.

## Workspace Structure

Convert the repository into a Cargo workspace:

```text
crates/
  miumiu-core/
  miumiu-llm/
  miumiu-tools/
  miumiu-runtime/
  miumiu-agent/
  miumiu-memory/
  miumiu-graph/
  miumiu-app/
apps/
  miumiu/
```

Plugin is not synonymous with crate. Domain contracts get crate boundaries;
first-party plugin adapters live under `miumiu-app::plugins` and are gated by
Cargo features. A plugin moves to its own crate only when independently
published or when excluding it removes a substantial dependency.

## Bundle and Configuration

`Bundle` is a Rust type that supplies:

- the static plugin factory registry;
- required host plugin mounts;
- compiled feature factories;
- built-in feature profiles;
- startup validation rules.

Initial bundles:

| Bundle | Purpose |
|---|---|
| `StandardBundle` | Current full assistant behavior |
| `MinimalBundle` | Chat plus workspace read/write, no memory, MCP, graph, or delegation |
| `ResearchBundle` | Workspace read, web, skills, and memory; no write or shell |

Cargo features decide which implementations enter the binary. Runtime config
selects and configures only compiled implementations.

Configuration v2 replaces `house` with:

- a default profile ID;
- complete named feature profiles;
- per-feature configuration keyed by stable feature instance ID;
- model routes and credentials;
- transport settings;
- extension package paths.

Profiles do not inherit from each other and configuration does not execute
code. Unknown, unavailable, duplicate, or cyclic features fail validation
before activation.

## State and Interface Changes

This refactor intentionally breaks compatibility:

- runtime and memory data move under a new `state-v2` root;
- runtime store format and graph schema become v2;
- old state remains untouched for binary rollback;
- old config is rejected with an actionable v2-generation command;
- `ChatRuntime` and its public fields are removed;
- `Runtime::start<B: Bundle>` becomes the composition entry;
- transport accesses narrow runtime handles instead of concrete internals;
- graph CLI/HTTP permission fields disappear;
- `RunRecord` stores profile identity and feature digest instead of agent kind.

No automatic data or configuration migration is included.

## Implementation Phases

### Phase 1: Harden Nucleus

Implement the five Nucleus prerequisites and pin the tested commit from
MiuMiu. This phase is independently releasable in the Nucleus repository and
does not change MiuMiu.

### Phase 2: Establish Domain Crates

Create the workspace structure and move code along the dependency graph
without changing runtime behavior. Move effect, run identity, and neutral
event types into `miumiu-core` to eliminate current graph/tool/runtime cycles.
All crate interfaces receive contract tests.

MiuMiu remains usable through the existing startup path at the end of this
phase.

### Phase 3: Build Registries and Feature Scopes

Implement LLM, Tool, Prompt, Skill, and Subagent domain registries with
generation-aware registration tokens and immutable snapshots. Introduce
feature profiles and agent scopes.

Atomically remove House, tickets, agent kinds, and graph permissions. Switch to
state/config v2 and make direct tool execution require a scoped snapshot.

The existing manual startup constructs the new modules, so the application is
fully usable before Nucleus materialization.

### Phase 4: Materialize Nucleus Plugins

Create host, provider, feature, and policy plugin adapters. Move all
construction and lifecycle ownership out of the startup function. Background
workers, MCP connections, registrations, and agent scopes become Nucleus
effects.

Startup validates the complete static graph, mounts it transactionally, and
publishes `Runtime` only after every required host fiber is active.

### Phase 5: Move Agent and Session Ownership

Publish the Rig loop through `AgentRuntime`, make `SessionRuntime` own isolated
agent scopes, and route main agents, subagents, graph agents, CLI commands, and
workflows through the same scoped snapshot interfaces.

Delete direct registry access from transports and remove all remaining
construction logic from the runtime facade.

### Phase 6: Ship Bundles

Add Standard, Minimal, Research, and test bundles; gate provider and feature
implementations with Cargo features; add build-matrix CI and runtime inventory
commands. Remove transitional startup code and update architecture,
configuration, and operator documentation.

Every phase leaves the repository buildable and the default bundle runnable.

The change spans both repositories and more than 50 files. Implementation
requires write access to `/Users/bytedance/Workspace/nucleus` for Phase 1.

## Verification

### Nucleus

- dependent fibers dispose before provider resources;
- failed or timed-out disposers are aggregated and reported;
- failed batch activation leaves no live fibers or registrations;
- scoped services shadow global services deterministically;
- replacement tokens cannot unregister newer generations.

### Feature Scope

- absent features are neither advertised nor invokable;
- same-scope duplicate contributions fail;
- local contributions shadow global definitions deterministically;
- child profiles cannot exceed parent features;
- scope disposal removes every contribution and background task;
- profile changes cannot alter an in-flight turn.

### Agent and Tool Execution

- one turn uses frozen model, prompt, feature, and tool snapshots;
- direct CLI, graph, workflow, and model calls use the same scoped ToolRuntime;
- cancellation reaches provider streams, tools, and child runs;
- repetitive-call and call-count limits are independent of permissions;
- tool panic and schema failures preserve existing outcome classification.

### Durability

- canonical user content remains separate from ephemeral prompt context;
- terminal conversation and memory outbox commit atomically;
- `EffectUnknown`, idempotency, reconciliation, and compensation semantics are
  unchanged;
- graph resume fails closed on feature/tool generation mismatch;
- shutdown drains turns, graph drivers, memory work, and MCP before stores.

### Build Matrix

- default Standard bundle tests;
- no-default-features Minimal bundle check;
- Research bundle check;
- every LLM provider feature independently checks;
- unsupported feature references fail startup with exact diagnostics;
- no `House`, ticket, `AgentKind`, or `requiredPermissions` symbols remain.

Final verification commands:

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
cargo check -p miumiu --no-default-features --features bundle-minimal
cargo check -p miumiu --no-default-features --features bundle-research
rg 'House|TicketRequest|TicketResult|AgentKind|required_permissions|requiredPermissions' crates apps
```

## Acceptance Criteria

1. Adding a first-party feature requires one plugin factory, one feature
   descriptor, and inclusion in a bundle or profile; no central startup edit.
2. Adding an LLM adapter requires registration with `LlmRuntime`; no provider
   dispatch match changes.
3. Agent and child-agent capabilities are explainable from one feature profile.
4. Tool visibility and tool executability cannot disagree.
5. Nucleus owns all reversible runtime registrations and resources.
6. Domain modules contain no Nucleus `Context` references.
7. Runtime startup contains no direct subsystem construction.
8. All durable safety tests pass against state/config v2.

## Scope

Included:

- cross-crate architectural restructuring;
- Nucleus hardening;
- feature-scoped capabilities;
- deletion of the existing permission system;
- breaking config, state, Rust interface, CLI, and daemon schema changes;
- static compile-time bundles.

Excluded:

- old config or state migration;
- native dynamic library loading;
- runtime HMR of first-party Rust plugins;
- Nucleus Wasm plugins;
- a plugin marketplace;
- conversion of every helper or data type into a plugin;
- UI layout redesign.

No new API key, account, MCP server, or third-party CLI is required by the
refactor. Existing provider and configured MCP credentials retain their current
roles.

## Rejected Minimal Option

The minimal alternative is to keep the single crate, wrap the current
`ToolRegistry` with feature filtering, remove House, and mount only the agent
builder through Nucleus. It would reduce the immediate diff, but
`ChatRuntime::start`, provider dispatch, lifecycle ownership, and direct
registry access would remain coupled. It does not satisfy the requested
long-term composition model and is rejected.

## Risks and Failure Handling

- Nucleus is pre-release. Pin one commit and keep all required changes covered
  by cross-repository contract tests.
- Provider removal can race active work. Feature profiles are immutable per
  session, and registry snapshots stay alive until their turn/run completes.
- External MCP failure must degrade only its feature instance; it cannot remove
  unrelated tools or invalidate a running snapshot.
- The state reset is intentional. `state-v2` preserves old data so rollback to
  the old binary remains possible without conversion.
- At ten times the current session count, per-session feature fibers are the
  first likely pressure point. Global providers remain shared; scoped plugins
  must be lightweight and session eviction must dispose scopes.

## Premise

This plan assumes "compile-time composability" means the binary's plugin
factories and bundles are selected at compile time, while each bundle's
dependency graph is validated before startup. Nucleus v0.1 does not provide
Rust type-level proof that every named dependency exists.

If compiler rejection of an incomplete dependency graph is required, Nucleus
needs a separate procedural-macro or typelist design before Phase 4. That would
increase framework complexity without improving runtime safety for dynamic MCP
and extension features, so it is not part of the recommended design.

## Resolved Precondition

MiuMiu pins `mmdb` commit
`ee00c46b78d252bfcbebfbdbf00e282a6e230df9`, which supplies the required
native-memory and namespaced state-store interfaces. Verification no longer
depends on the revision of an arbitrary sibling checkout.
