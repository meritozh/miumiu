# MiuMiu Architecture

MiuMiu is a local personal AI agent service. Conversation state, durable runs,
workflow state, and semantic memory stay under the local MiuMiu data directory.
Remote LLM providers and configured MCP servers are external execution
dependencies.

Project-wide development principles: [Development Guidelines](DEVELOPMENT.md).
These govern architecture design, implementation, refactoring, testing, and
code review across the repository.

Product baseline: [Graph Context and Dynamic Workflow](FEATURES.md). Context
contract: [Continuous Context and Dynamic Workflows](CONTEXT-DESIGN.md). The
[2026-09-09 acceptance evidence](CONTEXT-ACCEPTANCE.md) describes the recorded
pre-integration run and is not a new acceptance claim for this merge.

Planned persistent-work behavior is described in the [work lifecycle plan](WORK-LIFECYCLE-PLAN.md),
with modules, execution contracts, and delivery batches in the
[implementation plan](WORK-LIFECYCLE-IMPLEMENTATION.md). A1 implements the work
domain and transaction foundation in `src/work`, with stable identities in
`miumiu-core` and source-validity protection in MMDB. Its [validation record](acceptance/2026-11-03/work-a1/README.md)
covers domain behavior and persistence. A2 ([validation record](acceptance/2026-11-04/work-a2/README.md)) connects a work-owned root execution
to the existing Session runtime. A3 adds explicit CLI admission, scoped research
tools, durable originals and artifact versions, report settlement, and a
daemon-owned driver. Its [validation record](acceptance/2026-11-04/work-a3/README.md) binds the tested
source and binary to a real Codex research, CLI acceptance, and cold reopen.
A4 originally shipped natural-language intake and follow-up in the gpui-kit 0.9.0 desktop.
Its independent protocol actor replaces the former ChatTuiApp wrapper; native
entities own drafts and focus, while the application owns cancellable subscriptions
and joins the connection thread on exit. The [A4 validation record](acceptance/2026-11-04/work-a4/README.md)
binds passing source checks and real desktop workflows to their actual builds;
native Chinese IME composition still needs manual verification in that batch.
A5 implements desktop work management, exact-version review and durable in-app
notifications. Its [validation record](acceptance/2026-11-05/work-a5/README.md)
binds passing automated checks and the main native workflows to their builds;
Chinese IME composition, divider dragging and minimum-width navigation were pending at the end of A5. A6 implements new-template activation and
early storage compatibility checks. Its [validation record](acceptance/2026-11-06/work-a6/README.md)
separates real model/API cases, fixed-old-binary experiments and automated
checks. After unlock, a desktop assignment reached human acceptance at spec 3,
delivery 2. A second work item created with the desktop form completed under its
on-delivery policy. The two earlier runs interrupted by provider stream failures
retain their unknown usage. The user verified Chinese IME candidate confirmation, divider resizing and
minimum-width navigation on build-7, completing local P1 acceptance. The [native validation record](acceptance/2026-11-06/work-a6/native/README.md) binds each observation to its build.
B1 binds each coding assignment to a detached checkout at a resolved Git revision.
The daemon records preparation before invoking Git and checks repository and directory identity on reuse.
The execution scope owns the checkout-specific file tools and optional host shell. The process owner drains both pipes, controls the process group and records physical outcomes separately from work cancellation.
Frozen code artifacts carry the patch, file fingerprints and applicable validation receipt. Delivery and acceptance recheck the version. Explicit cleanup preserves the independently stored delivery.
See the [B1 validation record](acceptance/2026-11-06/work-b1/README.md) for shutdown, crash, stale acceptance and old-reader experiments.
B2 stores the owning work, assignment, parent call, tool grant and checkout identity with a work-owned Graph. The WorkDriver issues a live child lease. The child uses the checkout-specific tools and charges model calls to the work budget. Standalone Graph recovery skips these runs. Approvals and observations of uncertain effects go through the owning work, tied to a plan revision and node attempt. A partial effect retains its own receipt, and the root owns delivery. See the [B2 validation record](acceptance/2026-11-07/work-b2/README.md).
B3 admits new work only after Run/context and configured Graph recovery finish. A new cycle may resume from an unclaimed reservation, a settled continuation report, or a proven ready node in the same work-owned Graph. The driver checks the current mandate, pinned sources, checkout and cumulative budget, then rotates the assignment generation once. The resumed root can drive only the proven child; a general shell command is not a substitute for that plan. Legacy cycles retain explicit resume. See the [B3 validation record](acceptance/2026-11-07/work-b3/README.md).
B4 verified the P2 delivery path against isolated data roots, including two concurrent checkouts, desktop acceptance of each frozen delivery, and rollback from a closed P1 backup. Conversation items now use the observed time of their persisted event for both live projection and historical reads. Legacy chat sources therefore retain their original times across repeated reads and daemon restarts. See the [fault matrix, rollback exercise and build records](acceptance/2026-11-07/work-b4/README.md).
TUI work interaction is outside the desktop scope.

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

The root package contains the daemon, transports and code that needs a live
Work authorization or coordinates several services. The following workspace
packages define the shared types and provide their implementations.

| Packages | Responsibility |
|---|---|
| [miumiu-core](../crates/miumiu-core/) | Run and Work identity, feature scopes and snapshots, tool effects and outcomes |
| [miumiu-contracts](../crates/miumiu-contracts/src/lib.rs) | Rust interfaces, scoped service keys and durable facts exchanged between plugins and the host |
| [miumiu-bundle](../crates/miumiu-bundle/) and [composition](../src/composition/) | A single daemon startup path, ordered plugin factories, product grants and typed service registration |
| [plugin-config](../crates/plugin-config/) and [plugin-store](../crates/plugin-store/) | Validate configuration, resolve paths and check database compatibility before recovery |
| [plugin-llm](../crates/plugin-llm/), the provider packages, [plugin-loop](../crates/plugin-loop/) and [plugin-trace](../crates/plugin-trace/) | Resolve models, implement provider requests, schedule authorized model and tool steps, and record dispatch outcomes |
| [plugin-tools](../crates/plugin-tools/), [plugin-sandbox](../crates/plugin-sandbox/), [plugin-workspace](../crates/plugin-workspace/), [plugin-shell](../crates/plugin-shell/) and [plugin-web](../crates/plugin-web/) | Contribute native tools, enforce rooted file access, own child process groups and validate HTTP redirects. The plugin-tools crate retains the former import path |
| [plugin-context](../crates/plugin-context/), [plugin-working-context](../crates/plugin-working-context/) and [plugin-memory](../crates/plugin-memory/) | Read and record MMDB originals, bound the model window, persist per-run references and control evidence disclosure |
| [plugin-runs](../crates/plugin-runs/), [plugin-graph](../crates/plugin-graph/) and [plugin-workflow](../crates/plugin-workflow/) | Own durable run records, graph revisions, validation, frontier changes and workflow compilation |
| [plugin-sessions](../crates/plugin-sessions/), [plugin-agents](../crates/plugin-agents/) and [plugin-prompts](../crates/plugin-prompts/) | Restore and evict sessions, project conversations, track subagents and assemble scoped prompts |
| [plugin-skills](../crates/plugin-skills/), [plugin-extensions](../crates/plugin-extensions/) and [plugin-mcp](../crates/plugin-mcp/) | Discover validated extensions, implement skill scripts and manage bounded MCP connections |
| [plugin-metrics](../crates/plugin-metrics/) and [plugin-tasks](../crates/plugin-tasks/) | Publish runtime counters and background-task progress |
| [Work](../src/work/) and [runtime](../src/runtime/) | Issue execution leases, validate inputs, commit work-owned child graphs with the work format fence and settle effects |
| [daemon](../src/daemon/) and [transport](../src/transport/) | Expose authenticated commands and state to desktop, CLI and TUI clients |

## Native desktop

Build with `cargo run --locked --features desktop --bin miumiu-desktop`, or
start the same window from `miumiu desktop` in a desktop-enabled build.
The Rust root mounts in the NSH native backend for the target OS. The
`desktop` feature selects the backend and UI dependencies.

The [desktop client](../src/transport/desktop/) owns navigation, form state and
subscriptions to the daemon. Its connection actor submits versioned commands,
persists unresolved requests and publishes snapshots. The window can switch
between chat and work while a draft or a reviewed delivery stays bound to its
original session or version. Quitting joins the local connection actor. The
daemon owns the lifetime of accepted work.

Styled elements live in [miumiu-ui](../crates/miumiu-ui/). Use the Rust
`nsh-base` element for its input, keyboard and accessibility behavior and
apply the product's styles in that crate. Consult Noop's implementation for
a missing or unsuitable element. The UI crate takes values and callbacks
from the desktop client. [NSH Rust guide](https://nsh.dev/docs/rust/) ·
[Noop controls](https://github.com/huacnlee/noop/tree/7b24e7e6d3c35be7455025c0c7d9c0a35619f9b4/app/ui)

The [NSH desktop validation](acceptance/2026-11-11/nsh-desktop/README.md) records the macOS build, native interactions and workspace tests.

## Bundles

Exactly one default Bundle is selected by Cargo features. If several Bundle
features are enabled, `bundle-standard` has precedence so `--all-features`
remains a valid verification target.

| Bundle | Agent capabilities |
|---|---|
| `StandardBundle` | Full local assistant; persistent work in the A6 candidate |
| `MinimalBundle` | Chat plus workspace read/write |
| `ResearchBundle` | Workspace read, web, memory, skills; persistent work in the A6 candidate |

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
feature-work  # included by standard/research in the A6 implementation
```

`Bundle` supplies the static plugin source, mount list, built-in profile,
compiled feature IDs, and compiled provider IDs. Startup mounts Config first,
validates every configured profile and route, and only then atomically mounts
the remaining plugins. A failed activation shuts down the partial App before
returning.

## Feature Scope

Feature profiles are the only source of Agent capabilities. This existing
revision 1 profile remains valid and does not gain work permission merely by
loading it in A6; new standard/research templates use revision 2.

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

## Personal Agent and execution harnesses

A conversation belongs to MiuMiu. Each new chat turn or claimed Work round enters the daemon's `AttemptCoordinator`. The coordinator records the eligible profiles, their capabilities, the selected revision, the input sources and the workspace before starting the driver. The Work engine retains its existing claim, budget and delivery authority. MMDB records the attempt, fence, control revision, artifact versions and event cursor. Old turns and Work deliveries remain readable through their existing projections.

| Profile | Execution and scope |
| --- | --- |
| `builtin` and saved local profiles | Use the installed model, frozen tool definitions and the host's permission checks. A profile can restrict the model, tools, calls and tokens. The host binds approval of a write to its exact attempt and target. |
| `codex` | Uses Codex 0.167.2 over app-server stdio. A private native session receives host-brokered listings and UTF-8 blobs from an authorized Git revision. |
| `claude-code` | Uses the Claude Agent SDK 0.3.322 adapter over stdio. Its read tools use the same Git broker. Set `MIUMIU_CLAUDE_SDK_DIR` to the absolute directory containing the pinned Node dependencies and configure the daemon's Anthropic credential. The adapter manifest is in [claude-sdk/package.json](../src/harness/drivers/claude-sdk/package.json). |

`miumiu harness candidates --checkout PATH` inspects the local profiles. Use `miumiu harness submit SESSION TEXT --checkout PATH --profile codex --request-id ID` for a fixed read-only review. A repeat with the same request ID and payload returns the original receipt. `harness receipt`, `show`, `events` and `artifact` retrieve the run, events and frozen evidence. The builtin `review_evidence` tool lets a later turn inspect the report and Git excerpts while its sources remain visible in that session.

Automatic routing uses the session preference, eligible agent suggestion, recent success and builtin default in that order. Enable the bounded model suggestion with `harnessAdvisor` in the daemon configuration. `disabledHarnesses` can remove individual external adapters. `harness save-profile FILE` validates a builtin profile against installed components and its expected revision. `harness profiles` lists saved definitions. External adapters are admitted for read-only reviews. A request that requires a hard budget the adapter cannot enforce records a blocked decision.

Queued follow-ups start a subsequent turn. Steering can enter the next eligible native step, and injected input waits for a step. Durable receipts identify the step that consumed each input. A handoff closes the prior attempt, carries verified effects and artifact references forward, and binds a new fence to the same run. After a restart, `harness observe` can check a native receipt. A still-unknown effect holds its lease until reconciliation.

A session goal names a Work and a pinned plan. The Work engine applies user review, a finite round limit, todo state and any schedule when admitting each round. Scheduled inputs have stable occurrence IDs. The usual Work controls and report settlement apply from every client.

## LLM Runtime

The host adapter registry maps each compiled `ProviderId` to its model factory.
Provider packages implement the shared `ProviderModel` trait. The host adapts the
returned Rig model to single completions and streaming agent turns. See the
[provider registry](../src/llm/providers/mod.rs).

A custom Bundle overrides `agent_loop()` to select an `AgentLoop`. The Loop can
request one model step or execute the tool batch frozen for that response.
The host controls budget reservation, routing changes, cancellation, and
durable receipts. A Loop that returns before the host reaches a terminal
phase produces an error. The built-in Loop requests a checkpoint after 32
model steps in the same window.

The router owns route selection, retries, fallback, and circuit breaking.
Provider modules are compiled only when their Cargo feature is enabled.

To add a provider, implement `ProviderModel` in its package, register the
adapter in the host provider table under its Cargo feature, and include its
`ProviderId` in the intended Bundle. The [OpenAI provider](../crates/plugin-provider-openai/src/lib.rs)
shows the factory boundary.

The standard bundle includes a Custom Responses adapter. Configure its
`baseUrl`, API key and model ID explicitly. The adapter uses the Responses
stream on that endpoint. Reported cache hits and cache writes are optional
usage fields; a provider that omits a counter leaves its value unknown.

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

Work-owned root execution uses the same Session turn, model loop, checkpoint,
and terminal persistence paths. `WorkEngine` reserves a `RunKind::Work` run in
the work transaction, then `RunEngine` grants its unique start claim. A durable
work binding alone grants no execution rights: a process-local `ExecutionScope`
owns tool registrations, the exact input manifest, and dispatch authority.
A tool grant records its operation role. Child grants, recovery authorization
and dispatch use that role; older receipts are decoded conservatively. Goal-based
work graphs save the original goal and authorized source pins with the first
plan and carry them into later revisions. Standalone graphs can select
knowledge using their own scope.

Work commands and model/tool admission share the work control gate; already
admitted results can settle after a pause. Model calls and checkpoints share
the cumulative work ledger, which retains unknown usage and interrupted active
intervals for reconciliation.

Chat and work claim one durable session owner before writing. Ordinary chat
creation now returns `Result`, and chat clear/undo cannot mutate a work session.
Work inputs persist as versioned system Notices with source references, remain
Notices through recovery and conversation projection, and cannot authorize user
commands. Work execution stays crate-private; the transport-facing `WorkRuntime`
coordinates original text, idempotent requests and domain commands.

The `feature-work` build capability exposes `orchestration/work` only when the
selected profile grants it. A6 includes the capability in standard/research
builds and revision 2 templates for newly created configurations; existing
explicit profiles retain their original grants. Existing configurations without
`agents` receive frozen revision 1 grants during loose loading or model setup,
while strict runtime loading still requires valid profiles. Minimal and generic
worker profiles remain revision 1. The daemon negotiates API version 2 and retains `/v1` resource URLs;
`miumiu work` and the desktop use these authenticated work resources.
Mutation commands carry an operation ID and expected revision; observation and
export do not schedule execution. Front chat exposes `work_query` and `work_intake`
only through a leased root human turn. The handle binds the durable canonical input,
message, Run, context era and feature scope; worker, Graph, sub-agent and nested
execution do not receive it. `WorkIntake` freezes one bounded proposal per message,
uses server-derived operation identities, and repairs durable Notice receipts.
Incremental amendments preserve omitted fields. Accept/Answer use the exact
versions presented before that human turn; a fresh lookup cannot upgrade consent.
Desktop work views retain drafts, focus and the exact work/question/delivery
versions being reviewed. Their application-owned actor shares the desktop engine's
runtime, survives chat navigation, and keeps bounded list/detail/body caches. A
frozen local operation journal records request identity, body, versions and store
binding before submission. Reopening only queries unresolved receipts; explicit
retry uses the original request, and store replacement or cursor rollback
quarantines old operations. Read-only reconciliation maps an intake identity to
its exact domain command receipt without replaying the intake.

`WorkInbox` owns notification identity, pending/resolved status, read state,
unread counts and its independent projection revision. Work changes and their
notifications share one StateStore transaction. Read acknowledgements do not
advance work or authorize execution. First initialization backfills only current
pending questions, deliveries and recovery facts. Global work SSE uses durable
change and inbox counters, with a periodic O(1) repair check; it creates no chat
session and stays quiet while counters are unchanged. The desktop uses bounded
change pages after invalidation and retains reviewed versions during refresh.

Presentation reads distinguish structured note text from verbatim history.
Raw export retains the immutable pin's original bytes, length and SHA-256;
a temporary file is published only after integrity verification. Execution
inspection checks the work/run binding and paginates run steps. Explicit internal
session purposes are claimed before writes, and ordinary chat listings exclude
those durable owners. Legacy backfill uses actual content receipts and history
sessions, preserving existing human claims and unknown sessions. Composition
prepares those owners before ordinary-chat recovery, including when work
execution is disabled. Chat recovery and chat admission use the same complete
ownership predicate, so internal content cannot be reclassified as conversation.

Before publishing the opened runtime store to recovery plugins, composition
calls the work module's read-only work/inbox format check, even if work execution
is disabled. Offline memory reset uses the same check. Unknown versions and
missing or malformed metadata are rejected without initializing work indices
or notifications. Opening the underlying store can still change physical
storage files; this check promises no work-level recovery writes.

Downgrade is unsupported for every directory containing work data. The fixed
pre-work binary rejects a stored `RunKind::Work`, but can start against a queued
work with no run and perform ordinary recovery writes. Use a consistent
pre-upgrade backup in a separate directory; retain the newer work history.

`WorkContext` saves bounded original text and immutable artifact versions in
MMDB through recoverable write intents. Ownership and source checks apply again
on reads and reports. The research tool set grants read-only source directories
and exact web origins, including every redirect. Work context access is limited
to records owned by that work; saved notes retain provenance. `work_save_artifact`,
`work_report` and `work_request_input` have explicit operation grants.

One `WorkDriver`, owned by Nucleus, holds 1–4 execution slots. Each owns one
work's root, child executions and outstanding blocking jobs. A slot is released
after those resources drain; waiting for one checkout's shell does not block
other slots. When both queues have candidates, an answered work alternates
with the oldest ordinary work. Both queues preserve their admission order. A
worker receives current control status only after execution admission succeeds;
old pause wording is historical input, while each dispatch remains guarded. A
successful report seals business dispatch, records later same-response tools as
not dispatched, and ends the run without a further model call. The driver only
settles delivery after matching durable report-tool and Run terminal receipts.
Startup never replays an interrupted model request. A proven continuation starts a new Run from durable facts; without such a checkpoint, the work remains held. Explicit resume only clears the shutdown-related recovery reasons. Shutdown closes
admission, persists recovery requirements, drains tasks and tracked work/context storage
writes, then releases the owner. Blocking write leases outlive cancelled async
callers; context history and checkpoint jobs participate in the same drain
contract. A timeout or failed recovery write still joins
local tasks and returns an error; unknown remote usage/effects remain recorded.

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

Ordinary chat requests ranked previews from MMDB. The entire recall prefix,
including its instructions and JSON envelope, fits in 8 KiB. A large note can
contribute its exact pin and a short excerpt; the context tool can read the full
record by that pin. Recall previews are evidence, not additional instructions.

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

The working-context service keeps up to eight revisions per run. A snapshot
records original MMDB pins for the run input, authorized goal and constraints,
selected sources, checkpoint and recent events. Reads recheck ownership and
source availability. The ordinary-chat endpoint
`GET /v1/sessions/{session}/runs/{run}/working-context` returns an authorized
view for that session. Internal work sessions use the Work interface.
`shadowPlannerEnabled` enables a comparison of the candidate context with the
actual request. The model receives the original request. Only bounded dispatch
metadata and digests are recorded for comparison.

The desktop inspector reads the selected run through the authenticated daemon.
Its context, memory, tools and model-route panels refresh independently.
Changing a session invalidates outstanding results belonging to the earlier
selection. The route displayed for a run describes that run. A newly selected
model applies to the next request.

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

To grant work explicitly to an existing profile, add
`{"id":"orchestration/work","feature":"orchestration/work","config":null}`
to that profile's `features`, increment its `revision`, preserve all other
configuration, and explicitly restart the daemon. The desktop distinguishes a
missing build capability from a missing profile grant and shows the configuration
path. Existing mandates and execution snapshots do not gain permissions; pre-B3 cycles still require explicit continuation after restart. This upgrade changes
only the configuration selected by its owner, never all existing profiles.

`work.maxActiveWork` is a daemon-wide integer from 1 to 4 (default 1).
It takes effect at startup; values outside the range and non-integer values
fail configuration validation. Each work retains its own cumulative budget.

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
`POST /chat/{session_id}/cancel` explicitly cancels the matching active request;
SSE disconnect alone does not. `/chat` accepts a stable `messageId` with separate
canonical and model inputs. First admission streams SSE; an identical retry returns
the original Run and durable receipt as JSON, and a changed payload conflicts.
The desktop persists unresolved submissions before sending, restores them for
explicit receipt retrieval, and never restarts an interrupted model automatically.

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

MiuMiu builds against two sibling checkouts, `../mmdb` and `../nucleus`.
The Cargo workspace resolves both libraries from a single path declaration.
The product uses Rust 1.99.1 and the independent library suites use 1.97.1.
Run `bash tools/verify-architecture.sh` for the recorded build, or run
`cargo test --locked --offline --workspace --features desktop` to test
changes to the current checkout. The minimal and research boot tests run
with their own feature selections. See the [plugin and desktop validation](acceptance/2026-11-10/plugin-desktop/README.md).

The November 8 review can be reproduced by checking out MiuMiu `d4eca65`,
MMDB `8af0fbb` and Nucleus `3045f6c` and running the verification script
from that MiuMiu checkout. The [architecture review](reviews/2026-11-07-three-repository-architecture-review.html#remediation)
preserves the build inputs and failures from that stage.
