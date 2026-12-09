# Execution harnesses and model routing

Status: shipped

A conversation belongs to MiuMiu. Each new chat turn or claimed Work round enters the daemon's `AttemptCoordinator`. The coordinator records the eligible profiles, their capabilities, the selected revision, the input sources and the workspace before starting the driver. The Work engine retains its existing claim, budget and delivery authority. MMDB records the attempt, fence, control revision, artifact versions and event cursor. Turns and Work deliveries remain readable through their session and work projections.

| Profile | Execution and scope |
| --- | --- |
| `builtin` and saved local profiles | Use the installed model, frozen tool definitions and the host's permission checks. A profile can restrict the model, tools, calls and tokens. The host binds approval of a write to its exact attempt and target. |
| `codex` | Uses Codex 0.167.2 over app-server stdio. A private native session receives host-brokered listings and UTF-8 blobs from an authorized Git revision. |
| `claude-code` | Uses the Claude Agent SDK 0.3.322 adapter over stdio. Its read tools use the same Git broker. Set `MIUMIU_CLAUDE_SDK_DIR` to the absolute directory containing the pinned Node dependencies and configure the daemon's Anthropic credential. The adapter manifest is in [claude-sdk/package.json](../../src/harness/drivers/claude-sdk/package.json). |

`miumiu harness candidates --checkout PATH` inspects the local profiles. Use `miumiu harness submit SESSION TEXT --checkout PATH --profile codex --request-id ID` for a fixed read-only review. A repeat with the same request ID and payload returns the original receipt. `harness receipt`, `show`, `events` and `artifact` retrieve the run, events and frozen evidence. The builtin `review_evidence` tool lets a later turn inspect the report and Git excerpts while its sources remain visible in that session.

Automatic routing uses the session preference, eligible agent suggestion, recent success and builtin default in that order. Enable the bounded model suggestion with `harnessAdvisor` in the daemon configuration. `disabledHarnesses` can remove individual external adapters. `harness save-profile FILE` validates a builtin profile against installed components and its expected revision. `harness profiles` lists saved definitions. External adapters are admitted for read-only reviews. A request that requires a hard budget the adapter cannot enforce records a blocked decision.

Queued follow-ups start a subsequent turn. Steering can enter the next eligible native step, and injected input waits for a step. Durable receipts identify the step that consumed each input. A handoff closes the prior attempt, carries verified effects and artifact references forward, and binds a new fence to the same run. After a restart, `harness observe` can check a native receipt. A still-unknown effect holds its lease until reconciliation.

A session goal names a Work and a pinned plan. The Work engine applies user review, a finite round limit, todo state and any schedule when admitting each round. Scheduled inputs have stable occurrence IDs. The usual Work controls and report settlement apply from every client.

## LLM Runtime

The host adapter registry maps each compiled `ProviderId` to its native model
factory. Built-in adapters implement `ProviderModel` to construct an
`Arc<dyn ModelClient>` backed by MiuMiu's native HTTP/SSE wire clients:
`AnthropicModel` (Anthropic Messages API) and `OpenAiResponsesModel` (OpenAI
Responses API and ChatGPT Codex subscription Responses). The host adapts that
`ModelClient` to single completions and streaming agent turns over canonical
`ModelMessage` / `ModelRequest` / `ModelStreamEvent` types. See the
[provider registry](../../src/llm/providers/mod.rs).

A custom Bundle overrides `agent_loop()` to select an `AgentLoop`. The Loop can
request one model step or execute the tool batch frozen for that response.
The host controls budget reservation, routing changes, cancellation, and
durable receipts. A Loop that returns before the host reaches a terminal
phase produces an error. The built-in Loop requests a checkpoint after 32
model steps in the same window.

The router owns route selection, retries, fallback, and circuit breaking.
Provider adapters are compiled only when their Cargo feature (`provider-codex`,
`provider-anthropic`, `provider-openai`) is enabled.

To add a provider, implement `ModelClient` and `ProviderModel`, register the
adapter in the host provider table under its Cargo feature, and include its
`ProviderId` in the intended Bundle. Reported cache hits, cache writes, and
reasoning tokens are optional usage fields; a provider or endpoint that omits
a counter leaves its value unknown.

## Run budgets

Agent runs are completion-driven and have no model-iteration, token, or
wall-clock limit by default. At 32 model steps in one window the built-in loop
requests a checkpoint. The host persists progress and continues the same run.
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
