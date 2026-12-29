import type { Session } from "./watch";

export type SessionAttention =
  | { kind: "needsOwner"; gates: number }
  | { kind: "expired" }
  | { kind: "working" }
  | { kind: "failedUnseen" }
  | { kind: "finishedUnseen" }
  | { kind: "idle" };

export type SeenTurns = Readonly<Record<string, number>>;
export const SECTION_KINDS = ["needsOwner", "working", "failedUnseen", "finishedUnseen"] as const;
export interface AttentionSection {
  kind: typeof SECTION_KINDS[number];
  sessions: Session[];
}

// lastTurn counts starts. Seeing a running turn doesn't acknowledge its result.
export function settledTurn(s: Session): number {
  return s.state === "running" || s.state === "stopping" ? Math.max(0, s.lastTurn - 1) : s.lastTurn;
}

export function endedNotice(state: Session["state"]): "completed" | "failed" | null {
  if (!state || state === "running" || state === "stopping" || state.ended === "cancelled") return null;
  return state.ended === "completed" ? "completed" : "failed";
}

export function attentionOf(s: Session, gates: number, seen: number | undefined): SessionAttention {
  if (gates > 0) return { kind: "needsOwner", gates };
  if (s.expiredAtMs) return { kind: "expired" };
  if (s.state === "running" || s.state === "stopping") return { kind: "working" };
  const outcome = endedNotice(s.state);
  if (!outcome || s.lastTurn <= (seen ?? settledTurn(s))) return { kind: "idle" };
  return { kind: outcome === "completed" ? "finishedUnseen" : "failedUnseen" };
}

export function reconcileSeen(prev: SeenTurns, rows: Session[], reading: string | null): SeenTurns {
  const next: Record<string, number> = {};
  for (const row of rows) {
    const id = row.head.id;
    const settled = settledTurn(row);
    // Adopt inherited history silently, but retain known baselines across reconnects.
    const baseline = Object.prototype.hasOwnProperty.call(prev, id) ? prev[id] : settled;
    next[id] = id === reading ? Math.max(baseline, settled) : baseline;
  }
  return next;
}

export function markSeen(prev: SeenTurns, s: Session): SeenTurns {
  const id = s.head.id;
  const settled = settledTurn(s);
  if (prev[id] >= settled) return prev;
  return { ...prev, [id]: settled };
}

export function attentionSections(rows: Session[], gatesByRoot: Record<string, number>, seen: SeenTurns): AttentionSection[] {
  const sections: AttentionSection[] = SECTION_KINDS.map(kind => ({ kind, sessions: [] }));
  for (const row of rows) {
    const id = row.head.id;
    const { kind } = attentionOf(row, gatesByRoot[id] ?? 0, seen[id]);
    sections.find(section => section.kind === kind)?.sessions.push(row);
  }
  return sections.filter(section => section.sessions.length > 0);
}
