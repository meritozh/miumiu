# Max-Turn and Long-Running Safety in Established Agent Harnesses

Research date: 2026-08-25.

## Scope and terminology

This report uses only first-party documentation and source code. Open-source
claims are pinned to these repository snapshots:

- DeepSeek Harness: [`b150a551`](https://github.com/deepseek-ai/deepseek-harness/tree/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e)
- OpenAI Codex CLI: [`d52478c5`](https://github.com/openai/codex/tree/d52478c52ef09f001142a4b82339467c3880877f)
- LangGraph: [`38031739`](https://github.com/langchain-ai/langgraph/tree/38031739e551638e373fb553453256c23feeb41f)
- Microsoft AutoGen: [`027ecf0a`](https://github.com/microsoft/autogen/tree/027ecf0a379bcc1d09956d46d12d44a3ad9cee14)
- Hugging Face smolagents: [`30bb1161`](https://github.com/huggingface/smolagents/tree/30bb1161095dbae2271e6bc3cc4c219cc3897a57)

The projects do not use "turn" consistently:

- A **model/tool iteration** is one model response plus any requested tool
  execution before the next model request.
- A **conversation turn** begins with user work and can contain multiple
  model/tool iterations.
- A LangGraph **step** is a Pregel superstep and may execute multiple nodes.
- An AutoGen group-chat **turn** is one selected speaker's response, while an
  `AssistantAgent` has a separate per-run tool-iteration limit.

These are not interchangeable budgets.

## Comparison

| Harness | Agent-loop cap | Exact default and limit behavior | Context management | Timeout, budget, cancellation | Checkpoint / resume | Loop-stall detection |
|---|---|---|---|---|---|---|
| **DeepSeek Harness** | **No built-in cap in the core loop.** A separate goal driver has configurable `maxGoalRounds`. | Core docs explicitly say there is no built-in turn budget. Goal rounds default to **256**, but they are autonomous goal prompts, not inner model/tool steps. | Configurable compaction at **80%** of routed context by default; retains **16%**; overflow recovery is separately bounded. | Per-turn `AbortSignal`; cancellation is checked around model streaming and tool dispatch. No core wall-clock or cost budget found. | Event-sourced sessions can resume. A checkpoint policy flushes before model requests, top-level side effects, and the next step. | No general repeated-action detector found in the core loop. Goal-round exhaustion prevents endless autonomous re-prompting. |
| **Claude Code** | **Configurable in print mode only:** `--max-turns N`; **no limit by default**. No documented interactive-session turn cap. | Reaching `--max-turns` exits with an error. The official docs do not publish a hidden default cap because the documented default is unlimited. | Automatic compaction near context capacity; threshold is configurable. `/compact` and rewind summarization are explicit controls. | `--max-budget-usd` in print mode; Ctrl-C/Esc, SIGINT, SIGTERM, and SDK interruption are documented. Background-agent waiting in print mode defaults to 10 minutes, configurable or disableable. | Sessions persist and support `--continue` / `--resume`; checkpoints capture code before every user prompt and keep the 100 most recent session checkpoints. | No general loop-stall detector is documented. |
| **OpenAI Codex CLI** | **No hard model/tool-turn cap found.** The main turn loop continues while the model or queued input requires follow-up. | No `max_turns`, `max_steps`, or equivalent user-facing cap exists in the inspected core/CLI source. This is a source observation, not a claim about undocumented hosted policy. | Automatic mid-turn compaction/context-window rollover when token limits are reached, then continuation. | A turn-scoped cancellation token propagates through sampling and tool work; `interrupt_task` aborts active tasks. Provider request retries are bounded separately. | Canonical rollout history is persisted and the CLI exposes `codex resume`; resumed sessions reconstruct history. | No general repeated-tool or no-progress detector found. A specialized guardian review circuit breaker handles repeated review denials, not arbitrary agent loops. |
| **LangGraph** | **Recursion/superstep guard**, configurable as `recursion_limit`. | Current source default is **10,007**, overridable by `LANGGRAPH_DEFAULT_RECURSION_LIMIT`; exhaustion raises `GraphRecursionError`. This is a graph safety guard, not an agent-turn contract. | No automatic token compaction in the graph runtime. Applications/prebuilt agents must manage messages/context. | Optional `step_timeout`; source default is `None`. Runs support interrupt/drain control, but no built-in token or cost budget. | Checkpointers save state at every superstep; thread/checkpoint IDs support resuming from the latest or a selected checkpoint, including pending-write recovery. | Cycles are bounded only by the recursion guard unless application logic detects lack of progress. |
| **AutoGen AgentChat** | **Configurable at two levels.** Group chats use optional `max_turns`; `AssistantAgent` uses `max_tool_iterations`. | Most group-chat classes default `max_turns` to **`None` (unlimited)**. `AssistantAgent.max_tool_iterations` defaults to **1**. `MagenticOneGroupChat` is an exception with default `max_turns=20`. | Context views are configurable (`BufferedChatCompletionContext`, token-limited, head-and-tail); no universal automatic summarization policy found. | Composable termination conditions include elapsed time and reported token usage; cancellation tokens are propagated. Limits are opt-in except component-specific defaults. | Teams and agents expose `save_state` / `load_state`; pause/resume is distinct from serialization. | No generic semantic stall detector found. Users can compose custom termination conditions; cyclic graph chat requires a termination condition or `max_turns`. |
| **smolagents** | **Hard, configurable `max_steps`.** | Default **20** action steps. On exhaustion it makes an additional final-answer model call, records `AgentMaxStepsError`, and reports `max_steps_error` in a full result rather than merely returning no answer. | Memory is replayed into model messages; users can mutate/prune it with step callbacks. No built-in token-triggered compaction policy found. | `interrupt()` is checked between steps. Local Python execution defaults to a **30 s** timeout and **10,000,000** AST operations; these guard tool code, not the whole agent run. | `run(..., reset=False)` continues with in-memory history. No durable agent checkpoint/resume facility found in the inspected core. | No agent-level semantic stall detector; the local Python evaluator separately detects runaway code by operation count. |

## Findings by harness

### DeepSeek Harness

The core `ReactLoopAgent` is deliberately open-ended. Its driver repeatedly
opens turns while inbox work remains, and each turn repeatedly executes steps
until the model stops requesting tools and no steering is queued
([agent loop](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/agent-loop/src/agent.ts#L207-L328)).
The package documentation is unambiguous: "**No built-in turn budget**";
deployments that need one must cancel through a lifecycle extension point
([known limitation](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/agent-loop/README.md#L128-L134)).

DeepSeek puts a bounded policy one layer above the raw loop. Goals have a
positive-integer `maxGoalRounds`, defaulting to 256
([validation](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/goal/goal/src/index.ts#L138-L163),
[default configuration](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/goal/goal/src/index.ts#L180-L198),
[default assertion](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/goal/goal/tests/goal.spec.ts#L120-L129)).
That budget counts goal rounds only; the official module docs explicitly say it
does not meter tokens, money, wall time, or provider quota
([goal semantics](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/goal/goal/README.md#L49-L56)).

Long context is handled independently. Basic compaction defaults to an 80%
pressure threshold, 16% retained tail, one extra convergence attempt, one
overflow retry, and automatic operation
([configuration](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/compaction/compaction-basic/README.md#L28-L42)).
Cancellation uses a turn-owned `AbortController`, is checked before and during
model/tool work, and records structured aborted outcomes
([turn implementation](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/agent-loop/src/agent.ts#L244-L328),
[tool scheduling](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/agent-loop/src/tool-calls.ts#L116-L245)).

Persistence is semantic rather than periodic only: the shipped checkpoint
policy flushes before model dispatch, before a top-level side-effecting tool,
and before the next step
([checkpoint policy](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/session/session-checkpoint-policy/README.md#L5-L23)).
Persisted sessions can be resumed with turn numbering and history reconstructed
from the log
([resume contract](https://github.com/deepseek-ai/deepseek-harness/blob/b150a551b8d465e31e418e1b2eaf5e79bbb7d28e/packages/core/agent-loop/README.md#L19-L26)).

### Claude Code

Anthropic documents `--max-turns` only for non-interactive print mode. It
limits agentic turns, exits with an error at the limit, and has **no limit by
default**
([CLI reference](https://code.claude.com/docs/en/cli-reference#cli-flags)).
The same reference documents an independent `--max-budget-usd` cap. No
first-party documentation exposes a corresponding hard limit for interactive
Claude Code, so this report does not assign one.

Claude Code automatically compacts according to a model-dependent context
window. Current docs say the general default is the model's context limit and
list model/deployment-specific exceptions; `/autocompact`, `--autocompact`, and
`CLAUDE_CODE_AUTO_COMPACT_WINDOW` accept an explicit 100K-1M window
([model configuration](https://code.claude.com/docs/en/model-config#context-window-and-auto-compaction)).
`/compact` also allows manual summarization. This is context management, not a
work limit.

Sessions can be continued or resumed
([CLI reference](https://code.claude.com/docs/en/cli-reference#cli-commands)).
Separately, checkpointing captures code state before each user prompt, retains
the 100 most recent checkpoints, saves them with the conversation, and supports
rewind or summary
([checkpointing](https://code.claude.com/docs/en/checkpointing#automatic-tracking)).
Interactive Esc/Ctrl-C interruption and programmatic interruption are
documented, while SIGTERM leaves an unfinished turn resumable
([interactive controls](https://code.claude.com/docs/en/interactive-mode#general-controls),
[headless termination](https://code.claude.com/docs/en/headless#stop-a-run-with-sigterm)).

### OpenAI Codex CLI

Codex's `run_turn` has an unconditional loop. After each sampling request it
continues when the model needs follow-up (normally because tools ran) or when
queued user input remains, and exits when neither condition holds
([turn loop](https://github.com/openai/codex/blob/d52478c52ef09f001142a4b82339467c3880877f/codex-rs/core/src/session/turn.rs#L285-L505)).
The inspected CLI and core source expose no model/tool turn-count field or
default. Provider stream retries are separately bounded and should not be
mistaken for an agent-step cap
([retry loop](https://github.com/openai/codex/blob/d52478c52ef09f001142a4b82339467c3880877f/codex-rs/core/src/session/turn.rs#L1349-L1415)).

When continued work reaches a context threshold, Codex performs inline
auto-compaction and resumes the same turn. The source explicitly accepts the
possibility of repeated continuation provided compaction reduces context
pressure
([mid-turn rollover](https://github.com/openai/codex/blob/d52478c52ef09f001142a4b82339467c3880877f/codex-rs/core/src/session/turn.rs#L423-L496)).
The full context window remains a hard token boundary independent of the
configured auto-compact scope
([token status](https://github.com/openai/codex/blob/d52478c52ef09f001142a4b82339467c3880877f/codex-rs/core/src/session/context_window.rs#L23-L88)).

A turn-scoped cancellation token flows into sampling, and
`interrupt_task()` aborts current tasks
([turn signature](https://github.com/openai/codex/blob/d52478c52ef09f001142a4b82339467c3880877f/codex-rs/core/src/session/turn.rs#L153-L172),
[interrupt](https://github.com/openai/codex/blob/d52478c52ef09f001142a4b82339467c3880877f/codex-rs/core/src/session/mod.rs#L4213-L4221)).
The CLI's `resume` command reloads persisted rollout history; source types
explicitly represent resumed initial history and rollout paths
([CLI resume](https://github.com/openai/codex/blob/d52478c52ef09f001142a4b82339467c3880877f/codex-rs/cli/src/main.rs#L2735-L2752),
[session reconstruction](https://github.com/openai/codex/blob/d52478c52ef09f001142a4b82339467c3880877f/codex-rs/core/src/session/session.rs#L885-L920)).

### LangGraph

LangGraph's `recursion_limit` bounds Pregel supersteps, not semantic agent
turns. At this snapshot the source default is 10,007 and can be changed through
`LANGGRAPH_DEFAULT_RECURSION_LIMIT`
([default](https://github.com/langchain-ai/langgraph/blob/38031739e551638e373fb553453256c23feeb41f/libs/langgraph/langgraph/_internal/_config.py#L29-L35)).
Each invocation computes a stop superstep from the checkpoint's current step
plus that limit
([loop setup](https://github.com/langchain-ai/langgraph/blob/38031739e551638e373fb553453256c23feeb41f/libs/langgraph/langgraph/pregel/_loop.py#L1692-L1703)).
Exhaustion raises `GraphRecursionError`
([sync execution](https://github.com/langchain-ai/langgraph/blob/38031739e551638e373fb553453256c23feeb41f/libs/langgraph/langgraph/pregel/main.py#L2997-L3011)).

The prebuilt ReAct agent adapts this low-level guard into friendlier behavior:
when fewer than two steps remain and the model still requests tools, it returns
an apology message rather than surfacing `GraphRecursionError`
([prebuilt semantics](https://github.com/langchain-ai/langgraph/blob/38031739e551638e373fb553453256c23feeb41f/libs/prebuilt/langgraph/prebuilt/chat_agent_executor.py#L428-L441),
[check](https://github.com/langchain-ai/langgraph/blob/38031739e551638e373fb553453256c23feeb41f/libs/prebuilt/langgraph/prebuilt/chat_agent_executor.py#L622-L636)).

`step_timeout` is optional and defaults to `None`
([Pregel fields](https://github.com/langchain-ai/langgraph/blob/38031739e551638e373fb553453256c23feeb41f/libs/langgraph/langgraph/pregel/main.py#L715-L777)).
Checkpointers save graph state at every superstep; a thread can resume from its
latest or a selected checkpoint, and completed writes within a failed
superstep need not be rerun
([checkpoint contract](https://github.com/langchain-ai/langgraph/blob/38031739e551638e373fb553453256c23feeb41f/libs/checkpoint/README.md#L19-L54)).

### AutoGen

For ordinary `RoundRobinGroupChat`, `SelectorGroupChat`, and `Swarm`,
`max_turns=None` means no limit
([RoundRobin API](https://github.com/microsoft/autogen/blob/027ecf0a379bcc1d09956d46d12d44a3ad9cee14/python/packages/autogen-agentchat/src/autogen_agentchat/teams/_group_chat/_round_robin_group_chat.py#L109-L122)).
The manager increments the count after an agent response and emits a
`StopMessage` once `current_turn >= max_turns`, then resets its counter and
termination condition
([manager semantics](https://github.com/microsoft/autogen/blob/027ecf0a379bcc1d09956d46d12d44a3ad9cee14/python/packages/autogen-agentchat/src/autogen_agentchat/teams/_group_chat/_base_group_chat_manager.py#L193-L228)).
`MagenticOneGroupChat` instead defaults to 20
([constructor](https://github.com/microsoft/autogen/blob/027ecf0a379bcc1d09956d46d12d44a3ad9cee14/python/packages/autogen-agentchat/src/autogen_agentchat/teams/_group_chat/_magentic_one/_magentic_one_group_chat.py#L108-L122)).

Within one `AssistantAgent` run, `max_tool_iterations` defaults to 1 and bounds
sequential tool/model cycles; plain model text ends the loop earlier
([API semantics](https://github.com/microsoft/autogen/blob/027ecf0a379bcc1d09956d46d12d44a3ad9cee14/python/packages/autogen-agentchat/src/autogen_agentchat/agents/_assistant_agent.py#L139-L147),
[implementation](https://github.com/microsoft/autogen/blob/027ecf0a379bcc1d09956d46d12d44a3ad9cee14/python/packages/autogen-agentchat/src/autogen_agentchat/agents/_assistant_agent.py#L1134-L1260)).

Termination conditions are composable and include elapsed wall time and
provider-reported token use
([timeout](https://github.com/microsoft/autogen/blob/027ecf0a379bcc1d09956d46d12d44a3ad9cee14/python/packages/autogen-agentchat/src/autogen_agentchat/conditions/_terminations.py#L354-L398),
[token usage](https://github.com/microsoft/autogen/blob/027ecf0a379bcc1d09956d46d12d44a3ad9cee14/python/packages/autogen-agentchat/src/autogen_agentchat/conditions/_terminations.py#L229-L307)).
Teams serialize every participant and manager through `save_state` /
`load_state`
([state persistence](https://github.com/microsoft/autogen/blob/027ecf0a379bcc1d09956d46d12d44a3ad9cee14/python/packages/autogen-agentchat/src/autogen_agentchat/teams/_group_chat/_base_group_chat.py#L748-L824)).

### smolagents

`MultiStepAgent.max_steps` defaults to 20 and can be overridden per run
([constructor](https://github.com/huggingface/smolagents/blob/30bb1161095dbae2271e6bc3cc4c219cc3897a57/src/smolagents/agents.py#L272-L310),
[run override](https://github.com/huggingface/smolagents/blob/30bb1161095dbae2271e6bc3cc4c219cc3897a57/src/smolagents/agents.py#L440-L469)).
The loop executes action steps while `step_number <= max_steps`. If no final
answer arrives, the harness performs one extra model call asking for a final
answer and records `AgentMaxStepsError`
([loop and exhaustion](https://github.com/huggingface/smolagents/blob/30bb1161095dbae2271e6bc3cc4c219cc3897a57/src/smolagents/agents.py#L541-L636)).

`interrupt()` sets a switch checked between steps, so it is cooperative rather
than guaranteed mid-tool cancellation
([interrupt](https://github.com/huggingface/smolagents/blob/30bb1161095dbae2271e6bc3cc4c219cc3897a57/src/smolagents/agents.py#L541-L548),
[API](https://github.com/huggingface/smolagents/blob/30bb1161095dbae2271e6bc3cc4c219cc3897a57/src/smolagents/agents.py#L750-L757)).
The local Python executor separately defaults to 30 seconds and ten million
interpreted AST operations
([constants](https://github.com/huggingface/smolagents/blob/30bb1161095dbae2271e6bc3cc4c219cc3897a57/src/smolagents/local_python_executor.py#L52-L61),
[operation guard](https://github.com/huggingface/smolagents/blob/30bb1161095dbae2271e6bc3cc4c219cc3897a57/src/smolagents/local_python_executor.py#L1438-L1451)).
`reset=False` preserves in-memory history for another run, but this is not a
durable crash-recovery checkpoint
([guided tour](https://github.com/huggingface/smolagents/blob/30bb1161095dbae2271e6bc3cc4c219cc3897a57/docs/source/en/guided_tour.md#L619-L632)).

## Implications for MiuMiu's Rig loop

Before this change, MiuMiu mapped `AgentConfig.max_iterations` directly to Rig
`multi_turn(max_turns)`, with a default of 10
and therefore treated a library loop bound as a task-completion policy. It
already had two useful independent controls:

- cooperative abort checks before model calls, tool calls, and text deltas;
- repeated identical `(tool, arguments)` detection, terminating on the fourth
  occurrence within a rolling 16-call window
  ([hook](../../src/llm/providers/agent_loop.rs#L41-L97)).

That design was safer than the uncapped DeepSeek/Codex inner loops, but a
single fixed default of 10 conflates policy and safety:

1. **Keep a hard emergency guard, but do not make it the primary task budget.**
   Ten model/tool iterations is low for repository-wide work. Follow the
   DeepSeek/Claude pattern: allow a higher or unlimited inner loop for trusted
   interactive work, while scripted/goal execution supplies an explicit
   bounded budget.
2. **Introduce a durable high-level work budget.** Count user-visible or
   scheduler-owned rounds separately from Rig model/tool iterations. Persist
   consumed rounds with the run so restart cannot reset the allowance. A
   DeepSeek-style default around hundreds is appropriate only for autonomous
   goal rounds with checkpointing; it should not become Rig's inner-loop
   default.
3. **Make limit exhaustion a typed outcome.** Do not silently accept Rig's last
   partial text as success. Distinguish `completed`, `iteration_limit`,
   `context_exhausted`, `budget_exhausted`, `timed_out`, `cancelled`, and
   `stalled`. LangGraph's exception, AutoGen's stop message, and smolagents'
   `max_steps_error` all make exhaustion observable.
4. **Retain stall detection as an orthogonal guard and broaden it carefully.**
   Exact repeated calls catch one failure mode. Add bounded detection for
   alternating call cycles and repeated failures/no state change, but key it to
   normalized calls plus outcome/state progress to avoid stopping legitimate
   polling or pagination.
5. **Do not equate compaction with progress.** MiuMiu's message/token trimming
   controls context size; it does not bound requests, cost, wall time, or side
   effects. Track these budgets independently, as AutoGen's composable
   termination conditions do.
6. **Add deadline and usage budgets at the run boundary.** Propagate one
   cancellation token through model streaming and tools, and enforce optional
   wall-clock, token, and cost ceilings there. Tool-local timeouts remain a
   second line of defense.
7. **Checkpoint before side effects and between autonomous rounds.** MiuMiu's
   graph runtime already has durable checkpoints, but the Rig conversation loop
   should record enough state to resume with the same budget counters and avoid
   blindly replaying an uncertain side effect. DeepSeek's semantic checkpoint
   locations are the strongest model in this set.

### Recommended policy shape

```text
Rig safety guard (per prompt)
  max_model_iterations: configurable, high enough for normal tool work
  stall_detector: exact repeats + no-progress cycle detector

Run budget (across prompts/restarts)
  max_rounds | deadline | max_tokens | max_cost
  persisted counters and typed exhaustion reason

Context policy
  compact/trim threshold and retention
  independent of both limits above

Control and durability
  one propagated cancellation token
  checkpoint before external side effects and after each completed round
  resume without resetting budgets
```

### Implementation status

MiuMiu now follows this policy:

- Agent runs have no model-iteration, token, or wall-clock budget by default.
- Rig's 32-turn limit is an internal epoch. `MaxTurnsError` history is
  checkpointed, older context is compacted, and execution resumes with the same
  immutable tool snapshot.
- `maxModelIterations`, `maxTotalTokens`, and `maxDurationSecs` are optional
  run budgets with typed `iteration_limit`, `token_budget`, and `deadline`
  outcomes.
- Epoch, iteration, compaction, and token counters are emitted as progress and
  persisted independently from terminal run state.
- Cooperative cancellation and repeated-call stall detection remain active.
- SSE disconnect only stops event delivery. The tracked turn continues until
  completion or explicit `POST /chat/{session_id}/cancel`.

The persisted Agent progress is currently inspectable recovery metadata, not a
full restartable Rig checkpoint. Process restart still marks an in-flight chat
run interrupted. Work that must resume safely across process failure should use
the durable graph runtime, which checkpoints effect boundaries and preserves
unknown write outcomes for operator resolution.

Token budgets are enforced at safe hook boundaries using usage exposed by Rig.
Providers that do not expose usage on tool-only intermediate responses may
cross the configured token ceiling before the next observable usage update.
