import type { StreamingToolEntry } from "./types";

// Decoding of the daemon's chat stream events into the live "working" rows. Pure: the
// store applies the result, and the message list words it. Field names follow src/daemon/presentation.rs (tool_start,
// tool_end) and the chat SSE `progress` event in src/daemon/server.rs.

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
  for (const key of ["path", "command", "pattern", "query", "url"]) {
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
