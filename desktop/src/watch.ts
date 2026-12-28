import type { ArtifactRef, AttachmentRef, ConversationItemRecord, EnrichedTurn } from "./types";

/** Picker order, from the least to the most permission. The daemon enforces the grant. */
export const RUNTIME_MODES = ["approval-required", "auto-accept-edits", "auto", "full-access"] as const;
export type RuntimeMode = (typeof RUNTIME_MODES)[number];
export interface Mode {
  runtime: RuntimeMode;
  interaction: "plan" | "default";
}
export interface Head {
  id: string;
  parent: string | null;
  projectId: string | null;
  workspaceRoot: string;
  agent: string;
  ceiling: Mode;
  visibleFrom: number;
}

export interface Session {
  head: Head;
  title: string | null;
  mode: Mode & { requested?: RuntimeMode | null; fallback: boolean };
  lastTurn: number;
  state: "running" | "stopping" | { ended: Outcome } | null;
  pending?: string[];
  lastActivityMs: number;
  expiredAtMs: number | null;
}

export function needsBranch(ceiling: Mode, change: Partial<Mode>) {
  return (change.interaction === "default" && ceiling.interaction === "plan") ||
    (change.runtime !== undefined && RUNTIME_MODES.indexOf(change.runtime) > RUNTIME_MODES.indexOf(ceiling.runtime));
}

export type ApprovalDecision = "accept" | "acceptForSession" | "decline" | "cancel";
export type Resolution = "applied" | "absent" | "abandonedWithRisk";
export type GateCommand =
  | { kind: "answer"; revision: number; answer: ApprovalDecision | { text: string } }
  | { kind: "resolve"; evidence: string; resolution: Resolution };

export interface Gate {
  id: string;
  session: string;
  root: string;
  revision: number;
  closed: boolean;
  ask:
    | { kind: "approval"; description: string }
    | { kind: "question"; text: string }
    | { kind: "confirmEffect"; claim: string; call: string };
}

type Outcome = "completed" | "interrupted" | "cancelled" | { failed: string } | { faulted: string };
type Part = { kind: "text"; text: string } | { kind: "media"; mime: string; blob: string };
type ModelItem =
  | { kind: "text"; text: string }
  | { kind: "reasoning"; summary: string[] }
  | { kind: "toolCall"; call: string; name: string };

export type Entry = { seq: number; turn: number; atMs: number } & (
  | { kind: "input"; receiptId: string; parts: Part[] }
  | { kind: "model"; items: ModelItem[] }
  | { kind: "intent"; call: string; tool: string; target: string }
  | { kind: "outcome"; call: string; status: string; text: string; blob: string | null }
  | { kind: "turnEnd"; outcome: Outcome }
  | { kind: "child"; brief: string }
  | { kind: "childEnd"; summary: string; artifacts: string[] }
  | { kind: "compaction"; summary: string }
  | { kind: "external"; update: { activity?: { title: string; status: string } } | string }
  | { kind: "context"; category: string; text: string }
  | { kind: "gate" | "verdict" | "externalPrompt" | "withdrawnOnRestart" }
);

export interface Hints {
  sessions: number;
  projects: number;
  memory: number;
  settings: number;
  ui: number;
}

interface Frame<T> {
  era: string;
  cursor: number;
  previous: number | null;
  data: T;
}
export type InboxFrame = Frame<{ gates: Gate[]; hints: Hints }>;
export type SessionFrame = Frame<{
  head: Head | null;
  entries: Entry[];
  draft: { turn: number; text: string } | null;
}>;

export function openGates(current: Gate[], frame: InboxFrame): Gate[] {
  const byId = new Map((frame.previous === null ? [] : current).map(g => [g.id, g]));
  for (const gate of frame.data.gates) {
    if (gate.closed) byId.delete(gate.id);
    else byId.set(gate.id, gate);
  }
  return [...byId.values()];
}

export function excerpt(entry: Entry): string {
  switch (entry.kind) {
    case "input": return entry.parts.flatMap(p => p.kind === "text" ? [p.text] : []).join("\n");
    case "model": return entry.items.flatMap(p => p.kind === "text" ? [p.text] : []).join("\n");
    case "outcome": return entry.text;
    case "childEnd": case "compaction": return entry.summary;
    default: return "";
  }
}

function artifact(path: string): ArtifactRef {
  return { path, name: path.split("/").at(-1) || path, isImage: /\.(png|jpe?g|webp|gif)$/i.test(path) };
}

// Project only committed facts. Drafts live outside this view, and a fork
// always names the sequence of a TurnEnd, never a display row or turn number.
function displayTurn(entries: Entry[], before: number | null): EnrichedTurn {
  const items: ConversationItemRecord[] = [];
  const artifacts = new Map<string, ArtifactRef>();
  const calls = new Map<string, ConversationItemRecord>();
  const turn: EnrichedTurn = { runId: String(entries[0].turn), before, end: null, items, artifacts: [] };
  const add = (content: ConversationItemRecord["content"], status = "") => {
    const item = { itemId: String(items.length), content, status };
    items.push(item);
    return item;
  };
  for (const e of entries) {
    switch (e.kind) {
      case "input": {
        const attachments: AttachmentRef[] = e.parts.flatMap(p => p.kind === "media"
          ? [{ path: p.blob, name: p.mime, isImage: true, mimeType: p.mime }] : []);
        add({ type: "user_message", text: excerpt(e), attachments });
        break;
      }
      case "model":
        for (const item of e.items) {
          if (item.kind === "text") add({ type: "assistant_message", text: item.text });
          if (item.kind === "reasoning") add({ type: "reasoning", text: item.summary.join("\n") });
          if (item.kind === "toolCall") calls.set(item.call, add({ type: "tool_call", tool_name: item.name, summary: "" }));
        }
        break;
      case "intent":
        calls.set(e.call, calls.get(e.call) ?? add({ type: "tool_call", tool_name: e.tool, summary: "" }));
        calls.get(e.call)!.content = { type: "tool_call", tool_name: e.tool, summary: e.target };
        break;
      case "outcome": {
        const call = calls.get(e.call);
        if (call) call.status = e.status;
        if (e.status !== "ok" && e.text) add({ type: "notice", text: e.text });
        if (e.status === "ok" && call?.content.type === "tool_call" &&
            ["write", "edit"].includes(call.content.tool_name) && call.content.summary) {
          artifacts.set(call.content.summary, artifact(call.content.summary));
        }
        break;
      }
      case "external":
        if (typeof e.update !== "string" && e.update.activity)
          add({ type: "reasoning", text: e.update.activity.title });
        break;
      case "child":
        add({ type: "reasoning", text: e.brief });
        break;
      case "childEnd":
        add({ type: "reasoning", text: e.summary });
        for (const path of e.artifacts) artifacts.set(path, artifact(path));
        break;
      case "compaction":
        add({ type: "notice", text: e.summary });
        break;
      case "context":
        if (e.category === "budgetNotice") add({ type: "notice", text: e.text });
        break;
      case "turnEnd":
        turn.end = e.seq;
        turn.elapsedMs = e.atMs - entries[0].atMs;
        if (typeof e.outcome === "object") turn.error = "failed" in e.outcome ? e.outcome.failed : e.outcome.faulted;
        else if (e.outcome !== "completed") turn.interruption = e.outcome;
        break;
    }
  }
  turn.artifacts = [...artifacts.values()];
  return turn;
}

export function displayTurns(entries: Entry[]): EnrichedTurn[] {
  const groups = new Map<number, Entry[]>();
  for (const entry of entries) {
    const group = groups.get(entry.turn);
    if (group) group.push(entry);
    else groups.set(entry.turn, [entry]);
  }
  let before = entries[0]?.seq === 1 ? 0 : null;
  const turns = [];
  for (const group of groups.values()) {
    const turn = displayTurn(group, before);
    if (turn.items.length || turn.end !== null) turns.push(turn);
    if (turn.end !== null) before = turn.end;
  }
  return turns;
}
