import { expect, test } from "nsh/test";
import {
  approvalRequested,
  approvalResolved,
  harnessView,
  progressed,
  queuedInputs,
  sameSettings,
  toolEnded,
  toolStarted,
  waitingForProjection,
  waitingForReconciliation,
  waitOfSent,
} from "./streamEvents";
import type { ApprovalView, SessionHarnessView } from "./types";

// Payload shapes as the daemon sends them (src/daemon/presentation.rs, chat SSE).
const start = (id: string, name: string, args: Record<string, unknown>) => ({
  tool_name: name,
  tool_call_id: id,
  arguments: args,
  effect_contract: {},
});
const end = (id: string, success: boolean, error: string | null) => ({
  tool_name: "read",
  tool_call_id: id,
  result: "",
  success,
  outcome: success ? "succeeded" : "failed_no_effect",
  error,
});

test("tool rows follow the daemon's tool_start and tool_end payloads", () => {
  let rows = toolStarted([], start("call-1", "read", { path: "src/main.rs" }));
  rows = toolStarted(rows, start("call-2", "shell", { command: "cargo test" }));
  rows = toolStarted(rows, start("call-3", "delegate", { task: "look it up", plan: true }));
  expect(rows.map((r) => [r.id, r.name, r.summary, r.done])).toEqual([
    ["call-1", "read", "src/main.rs", false],
    ["call-2", "shell", "cargo test", false],
    ["call-3", "delegate", "look it up", false],
  ]);

  rows = toolEnded(rows, end("call-2", false, "exit status 101"));
  rows = toolEnded(rows, end("call-1", true, null));
  expect(rows.map((r) => [r.id, r.done, r.failed, r.summary])).toEqual([
    ["call-1", true, false, "src/main.rs"],
    ["call-2", true, true, "exit status 101"],
    ["call-3", false, false, "look it up"],
  ]);
});

test("progress shows the model step and replaces its own previous row", () => {
  let rows = progressed([], { epoch: 0, modelIterations: 1, compactedMessages: 0, usage: {} });
  rows = progressed(rows, { epoch: 0, modelIterations: 2, compactedMessages: 0, usage: {} });
  expect(rows.map((r) => [r.id, r.step])).toEqual([["progress", 2]]);
  expect(progressed(rows, "not an object")).toEqual(rows);
});

// Requests as miumiu-contracts' `ApprovalView` serializes them (approval.rs), and as both
// `/chat` (`approval_requested` data) and `/v1/events` (the payload's `value`) carry them.
const command = {
  id: "1a2b3c4d5e6f",
  root_session_id: "chat-1",
  session_id: "chat-1",
  description: "shell · cargo test",
  source: "attempt",
  key: { run_id: "run-1", attempt_id: "a-1", fence: 1 },
  approval_id: "call-1",
  kind: "command",
  expires_at_ms: 9,
};
const step = {
  id: "3c4d5e6f7a8b",
  root_session_id: "chat-1",
  session_id: "chat-1",
  description: "Ship it?",
  source: "graph",
  run_id: "g-1",
  node_id: "ask",
};

test("a request is listed once by its id, however many streams announce it", () => {
  let list = approvalRequested([], command);
  list = approvalRequested(list, step);
  list = approvalRequested(list, command);
  expect(list.map((a) => a.id)).toEqual(["1a2b3c4d5e6f", "3c4d5e6f7a8b"]);
  const unchanged: ApprovalView[] = list;
  for (const bad of [null, "x", { ...command, id: "" }, { ...command, source: "chat" }, { ...step, node_id: 3 }]) {
    expect(approvalRequested(list, bad)).toBe(unchanged);
  }
});

test("a resolution takes its request off the list, and one not listed changes nothing", () => {
  const list = approvalRequested(approvalRequested([], command), step);
  const resolved = approvalResolved(list, { id: "1a2b3c4d5e6f", root_session_id: "chat-1", session_id: "chat-1", decision: "accept" });
  expect(resolved.map((a) => a.id)).toEqual(["3c4d5e6f7a8b"]);
  // An expired request resolves without a decision.
  expect(approvalResolved(resolved, { id: "3c4d5e6f7a8b", root_session_id: "chat-1", session_id: "chat-1" })).toEqual([]);
  expect(approvalResolved(list, { id: "unknown" })).toBe(list);
  expect(approvalResolved(list, "not an object")).toBe(list);
});

// The session harness view as src/daemon/harness.rs serializes it (`harness_changed`).
test("a harness view is read when it carries the session's settings", () => {
  const settings = { preference: null, runtime_mode: "auto", interaction_mode: null };
  const view = { draft: null, settings, latest: { run_id: "run-1", phase: "running" }, queued: [], awaiting_projection: null };
  expect(harnessView(view)?.settings).toEqual(settings);
  expect(harnessView({ latest: null })).toBe(null);
  expect(harnessView("x")).toBe(null);
});

test("two readings of a session's settings agree when every setting does, unset or null alike", () => {
  const unset = { preference: null, runtime_mode: null, interaction_mode: null };
  expect(sameSettings(unset, { ...unset })).toBe(true);
  expect(sameSettings(null, unset)).toBe(true);
  expect(sameSettings(unset, { ...unset, interaction_mode: "plan" })).toBe(false);
  expect(sameSettings({ ...unset, preference: "codex" }, { ...unset, preference: "builtin" })).toBe(false);
});

test("a session waits for reconciliation on the attempt its view names, whichever turn is latest", () => {
  const settings = { preference: null, runtime_mode: null, interaction_mode: null };
  const own = { key: { run_id: "run-1", attempt_id: "a-1", fence: 2 }, child: false };
  // The owner's next message became the latest turn, refused while the session waits.
  const waiting = { settings, latest: { run_id: "run-2", phase: "blocked" }, awaiting_reconciliation: own };
  expect(waitingForReconciliation(waiting)).toEqual(own);
  // A delegated sub-agent's attempt, named ahead of the turn that delegated it.
  const child = { key: { run_id: "child-run-1", attempt_id: "a-1", fence: 1 }, child: true };
  expect(waitingForReconciliation({ ...waiting, awaiting_reconciliation: child })).toEqual(child);
  expect(waitingForReconciliation({ ...waiting, awaiting_reconciliation: null })).toBe(null);
  for (const malformed of [{ key: { run_id: "run-1" }, child: false }, { key: own.key }, own.key]) {
    expect(waitingForReconciliation({ settings, awaiting_reconciliation: malformed } as unknown as SessionHarnessView)).toBe(null);
  }
  expect(waitingForReconciliation({ settings })).toBe(null);
  expect(waitingForReconciliation(null)).toBe(null);
});

// As src/daemon/harness.rs serializes `awaiting_projection` and `queued` (a receipt in camelCase,
// what it waits for tagged by `kind`, a projection's fields beside the tag).
const hold = {
  key: { run_id: "run-held", attempt_id: "a-1", fence: 1 },
  failed: 3,
  allowed: 12,
  next_try_at_ms: 1_766_000_000_000,
  tried_at_ms: 1_765_999_990_000,
  abandoning: false,
  last_error: "harness run record missing at <path>",
};
const receipt = (messageId: string) => ({
  sessionId: "s1",
  messageId,
  requestId: `req-${messageId}`,
  sequence: 2,
  kind: "followup",
  delivery: { phase: "pending" },
});

test("a session's view names the previous turn whose reply waits to be saved", () => {
  const settings = { preference: null, runtime_mode: null, interaction_mode: null };
  expect(waitingForProjection({ settings, awaiting_projection: hold } as unknown as SessionHarnessView)).toEqual(hold);
  expect(waitingForProjection({ settings, awaiting_projection: null })).toBe(null);
  expect(waitingForProjection({ settings })).toBe(null);
  expect(waitingForProjection(null)).toBe(null);
  for (const malformed of [{ ...hold, key: { run_id: "run-held" } }, { ...hold, failed: "3" }, { ...hold, abandoning: undefined }, hold.key]) {
    expect(waitingForProjection({ settings, awaiting_projection: malformed } as unknown as SessionHarnessView)).toBe(null);
  }
});

test("a session's queued messages are read in queue order, each with what it waits for", () => {
  const settings = { preference: null, runtime_mode: null, interaction_mode: null };
  const queued = [
    { receipt: receipt("msg-next"), waits_for: { kind: "projection", ...hold } },
    { receipt: receipt("msg-after"), waits_for: { kind: "earlier_input" } },
    { receipt: receipt("msg-slot"), waits_for: { kind: "turn_slot" } },
  ];
  const view = { settings, queued } as unknown as SessionHarnessView;
  expect(queuedInputs(view).map((q) => [q.receipt.messageId, q.waits_for.kind])).toEqual([
    ["msg-next", "projection"],
    ["msg-after", "earlier_input"],
    ["msg-slot", "turn_slot"],
  ]);
  // One it cannot read is left out: no message id, a kind it does not know, a projection without its fields.
  const malformed = [
    { receipt: { ...receipt("x"), messageId: "" }, waits_for: { kind: "earlier_input" } },
    { receipt: receipt("msg-later"), waits_for: { kind: "a_later_reason" } },
    { receipt: receipt("msg-bare"), waits_for: { kind: "projection" } },
    "not an input",
  ];
  expect(queuedInputs({ settings, queued: [...malformed, queued[1]] } as unknown as SessionHarnessView).map((q) => q.receipt.messageId)).toEqual(["msg-after"]);
  expect(queuedInputs({ settings })).toEqual([]);
  expect(queuedInputs(null)).toEqual([]);
});

test("the message a window streams waits for what its queue entry, named by the id it was sent with, says", () => {
  const settings = { preference: null, runtime_mode: null, interaction_mode: null };
  const queued = [
    { receipt: receipt("msg-earlier"), waits_for: { kind: "projection", ...hold } },
    { receipt: receipt("msg-sent"), waits_for: { kind: "earlier_input" } },
  ];
  const queue = queuedInputs({ settings, queued } as unknown as SessionHarnessView);
  expect(waitOfSent(queue, "msg-sent")).toEqual({ kind: "earlier_input" });
  expect(waitOfSent(queue, "msg-earlier")?.kind).toBe("projection");
  // Its turn started: the queue lists it no more.
  expect(waitOfSent(queue, "msg-started")).toBe(null);
  expect(waitOfSent(queue, null)).toBe(null);
});
