import type { ArtifactRef, ConversationItemRecord, EnrichedTurn, ReasoningEffort, SessionImage } from "./types";

export type RuntimeMode = "approval-required" | "auto" | "auto-accept-edits" | "full-access";
export interface Mode {
  runtime: RuntimeMode;
  interaction: "plan" | "default";
}
export type RouteBinding = "default" | "pinned";
export interface SessionRoute {
  binding: RouteBinding;
  model: string;
  reasoningEffort: ReasoningEffort | null;
}
export interface Fork {
  session: string;
  at: number;
}
export interface Head {
  forkedFrom: Fork | null;
  route: SessionRoute | null;
  id: string;
  parent: string | null;
  projectId: string | null;
  workspaceRoot: string;
  agent: string;
  memory: boolean;
  ceiling: Mode;
  visibleFrom: number;
}

export type AgentOptionValue = { choice: string } | { toggle: boolean };
export type AgentOptionCategory = "model" | "thoughtLevel" | "other";
export interface AgentOptionChoice {
  value: string;
  name: string;
}
export interface AgentOption {
  id: string;
  name: string;
  category: AgentOptionCategory;
  value: AgentOptionValue;
  choices: AgentOptionChoice[];
}

export interface Session {
  agentOptions?: Record<string, AgentOptionValue>;
  head: Head;
  title: string | null;
  mode: Mode & { requested?: RuntimeMode | null; fallback: boolean };
  lastTurn: number;
  state: "running" | "stopping" | { ended: Outcome } | null;
  pending?: string[];
  lastActivityMs: number;
  expiredAtMs: number | null;
}

export type ApprovalRequestKind = "command" | "fileChange" | "permission";
export type ApprovalBody = { kind: "command" | "input"; text: string };
export type ApprovalReason = "policy" | "reapproval" | "agentRequest";
export interface ApprovalRequest {
  kind: ApprovalRequestKind;
  action: string;
  body: ApprovalBody | null;
  paths: string[];
  reason: ApprovalReason;
}

export type ApprovalDecision = "accept" | "acceptForSession" | "decline" | "cancel";
export type GateAnswer = ApprovalDecision | { text: string } | { declineWithReason: string };
export type Resolution = "applied" | "absent" | "abandonedWithRisk";
export type GateCommand =
  | { kind: "answer"; revision: number; answer: GateAnswer }
  | { kind: "resolve"; evidence: string; resolution: Resolution };

export interface Gate {
  id: string;
  session: string;
  root: string;
  revision: number;
  closed: boolean;
  ask:
    | { kind: "approval"; description: string; request: ApprovalRequest | null; sessionGrant: boolean }
    | { kind: "question"; text: string }
    | { kind: "confirmEffect"; claim: string; call: string };
}

export type Outcome = "completed" | "interrupted" | "cancelled" | { failed: string } | { faulted: string };
type Part = { kind: "text"; text: string } | ({ kind: "media" } & SessionImage);
type ModelItem =
  | { kind: "text"; text: string }
  | { kind: "reasoning"; summary: string[] }
  | { kind: "toolCall"; call: string; name: string };

export interface Usage {
  inputTokens: number | null;
  outputTokens: number | null;
  totalTokens: number | null;
  cachedInputTokens: number | null;
  cacheWriteTokens: number | null;
  reasoningTokens: number | null;
}

export type Entry = { seq: number; turn: number; atMs: number } & (
  | { kind: "input"; receiptId: string; parts: Part[] }
  | { kind: "model"; items: ModelItem[]; usage: Usage }
  | { kind: "intent"; call: string; tool: string; target: string }
  | { kind: "outcome"; call: string; status: string; text: string; blob: string | null }
  | { kind: "turnEnd"; outcome: Outcome; usage: Usage }
  | { kind: "child"; brief: string }
  | { kind: "childEnd"; summary: string; artifacts: string[] }
  | { kind: "compaction"; summary: string }
  | { kind: "external"; update: { configOptions: { options: AgentOption[] } } | { activity?: { title: string; status: string } } | string }
  | { kind: "context"; category: string; text: string }
  | {
      kind: "verdict"; gate: string; byOwner: boolean;
      verdict: { answer: GateAnswer } | { resolved: { evidence: string; resolution: Resolution } } | "interrupted";
    }
  | { kind: "gate" | "externalPrompt" | "withdrawnOnRestart" }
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
    case "verdict": {
      const verdict = entry.verdict;
      if (!entry.byOwner || verdict === "interrupted" || !("answer" in verdict)) return "";
      const answer = verdict.answer;
      return typeof answer === "object" && "declineWithReason" in answer ? answer.declineWithReason : "";
    }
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
        const attachments = e.parts.filter(p => p.kind === "media");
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
        if (typeof e.update !== "string" && "activity" in e.update && e.update.activity)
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
