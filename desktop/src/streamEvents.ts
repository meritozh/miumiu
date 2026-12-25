import type {
  ApprovalView,
  AttemptKey,
  AwaitingProjection,
  AwaitingReconciliation,
  QueuedInput,
  SessionHarness,
  SessionHarnessView,
  StreamingToolEntry,
  WaitsFor,
} from "./types";

// Decoding of the daemon's stream events into what the app shows: the live "working" rows
// and the requests that wait for the owner. Pure: the store applies the result, and the
// components word it. Field names follow src/daemon/presentation.rs (tool_start, tool_end),
// the chat SSE `progress` event in src/daemon/server.rs, and miumiu-contracts' approval.rs
// (`approval_requested`, `approval_resolved`, which both `/chat` and `/v1/events` carry), and
// the session harness view `harness_changed` carries (src/daemon/harness.rs).

function asRecord(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" ? (value as Record<string, unknown>) : null;
}

function text(obj: Record<string, unknown> | null, key: string): string | null {
  const value = obj?.[key];
  return typeof value === "string" && value.length > 0 ? value : null;
}

function argumentSummary(args: unknown): string {
  const obj = asRecord(args);
  if (!obj) return "";
  for (const key of ["path", "command", "pattern", "query", "url", "task"]) {
    const value = text(obj, key);
    if (value) return value;
  }
  return "";
}

/** A tool call started: `{tool_name, tool_call_id, arguments, effect_contract}`. */
export function toolStarted(rows: StreamingToolEntry[], data: unknown): StreamingToolEntry[] {
  const obj = asRecord(data);
  const id = text(obj, "tool_call_id") ?? `tool-${rows.length}`;
  const name = text(obj, "tool_name");
  return [...rows, { id, name, summary: argumentSummary(obj?.arguments), done: false, failed: false }];
}

/** A tool call ended: `{tool_name, tool_call_id, result, success, outcome, error}`. */
export function toolEnded(rows: StreamingToolEntry[], data: unknown): StreamingToolEntry[] {
  const obj = asRecord(data);
  const id = text(obj, "tool_call_id");
  const failed = obj?.success === false;
  const error = text(obj, "error");
  return rows.map((row) =>
    (id ? row.id === id : !row.done)
      ? { ...row, done: true, failed, summary: failed && error ? error : row.summary }
      : row,
  );
}

/** Loop progress: `{epoch, modelIterations, compactedMessages, usage}`. */
export function progressed(rows: StreamingToolEntry[], data: unknown): StreamingToolEntry[] {
  const obj = asRecord(data);
  const iterations = obj?.modelIterations;
  if (typeof iterations !== "number") return rows;
  const entry: StreamingToolEntry = {
    id: "progress",
    name: null,
    summary: "",
    step: iterations,
    done: true,
    failed: false,
  };
  return rows[rows.length - 1]?.id === "progress" ? [...rows.slice(0, -1), entry] : [...rows, entry];
}

/** The request an `approval_requested` event carries, when it has the shape `/v1/approvals` lists. */
function approvalView(data: unknown): ApprovalView | null {
  const obj = asRecord(data);
  if (!obj || !text(obj, "id") || !text(obj, "root_session_id") || !text(obj, "session_id")) return null;
  if (typeof obj.description !== "string") return null;
  const located =
    obj.source === "attempt"
      ? asRecord(obj.key) !== null && text(obj, "approval_id") !== null && text(obj, "kind") !== null &&
        typeof obj.expires_at_ms === "number"
      : obj.source === "graph" && text(obj, "run_id") !== null && text(obj, "node_id") !== null;
  return located ? (obj as unknown as ApprovalView) : null;
}

/**
 * A request began waiting (`approval_requested`): listed once by its id, so the same event
 * from both of the open session's streams lists it once. A malformed one changes nothing.
 */
export function approvalRequested(list: ApprovalView[], data: unknown): ApprovalView[] {
  const view = approvalView(data);
  if (!view) return list;
  const at = list.findIndex((waiting) => waiting.id === view.id);
  return at < 0 ? [...list, view] : list.map((waiting, i) => (i === at ? view : waiting));
}

/** A request no longer waits (`approval_resolved`, `{id, decision}`); one not listed changes nothing. */
export function approvalResolved(list: ApprovalView[], data: unknown): ApprovalView[] {
  const id = text(asRecord(data), "id");
  return id !== null && list.some((waiting) => waiting.id === id)
    ? list.filter((waiting) => waiting.id !== id)
    : list;
}

/** The session harness view a `harness_changed` event carries, when it has the session's settings. */
export function harnessView(data: unknown): SessionHarnessView | null {
  const obj = asRecord(data);
  return obj && asRecord(obj.settings) ? (obj as unknown as SessionHarnessView) : null;
}

/** Whether two readings of a session's settings say the same. */
export function sameSettings(a: SessionHarness | null | undefined, b: SessionHarness | null | undefined): boolean {
  return (
    (a?.preference ?? null) === (b?.preference ?? null) &&
    (a?.runtime_mode ?? null) === (b?.runtime_mode ?? null) &&
    (a?.interaction_mode ?? null) === (b?.interaction_mode ?? null)
  );
}

/** One string per attempt (`AttemptKey`'s three parts): two readings of the same key give the same. */
export function attemptId(key: AttemptKey): string {
  return `${key.run_id}/${key.attempt_id}/${key.fence}`;
}

/** The session's attempt that waits for the owner to say how it ended, whichever turn is latest. */
export function waitingForReconciliation(view: SessionHarnessView | null): AwaitingReconciliation | null {
  const waiting = asRecord(view?.awaiting_reconciliation);
  return waiting && text(asRecord(waiting.key), "attempt_id") !== null && typeof waiting.child === "boolean"
    ? (waiting as unknown as AwaitingReconciliation)
    : null;
}

/** The session's turn whose reply waits to be saved while a message waits behind it, when the view names one. */
export function waitingForProjection(view: SessionHarnessView | null): AwaitingProjection | null {
  return projectionHold(view?.awaiting_projection);
}

function projectionHold(data: unknown): AwaitingProjection | null {
  const hold = asRecord(data);
  return hold &&
    text(asRecord(hold.key), "attempt_id") !== null &&
    typeof hold.failed === "number" &&
    typeof hold.allowed === "number" &&
    typeof hold.next_try_at_ms === "number" &&
    typeof hold.abandoning === "boolean"
    ? (hold as unknown as AwaitingProjection)
    : null;
}

const WAIT_KINDS: readonly string[] = ["earlier_input", "reconciliation", "projection", "running_turn", "open_turn", "turn_slot"];

/** The session's queued messages the view lists, in queue order; one it cannot read is left out. */
export function queuedInputs(view: SessionHarnessView | null): QueuedInput[] {
  const listed = Array.isArray(view?.queued) ? (view.queued as unknown[]) : [];
  return listed.filter((entry): entry is QueuedInput => {
    const queued = asRecord(entry);
    const receipt = asRecord(queued?.receipt);
    const waits = asRecord(queued?.waits_for);
    const kind = text(waits, "kind");
    return (
      text(receipt, "messageId") !== null &&
      text(receipt, "requestId") !== null &&
      kind !== null &&
      WAIT_KINDS.includes(kind) &&
      (kind !== "projection" || projectionHold(waits) !== null)
    );
  });
}

/** What the message sent with `messageId` waits for while its session's queue holds it; `null` once it is not queued. */
export function waitOfSent(queue: QueuedInput[], messageId: string | null): WaitsFor | null {
  return messageId === null ? null : queue.find((queued) => queued.receipt.messageId === messageId)?.waits_for ?? null;
}
