import type { ModelInfo, ReasoningEffort } from "./types";
import type { Mode, Session } from "./watch";

export const MAX_DEPTH = 3;
export interface LineageRow { session: Session; depth: number }
export type BranchChange =
  | { kind: "agent"; from: string; to: string }
  | { kind: "model"; from: string; to: string }
  | { kind: "effort"; from: ReasoningEffort | null; to: ReasoningEffort | null }
  | { kind: "memory"; from: boolean; to: boolean }
  | { kind: "mode"; from: Mode; to: Mode };
export interface BranchOrigin {
  source: Session | null;
  sourceRunning: boolean;
  changes: BranchChange[];
}

export function orderLineage(rows: Session[], maxDepth = MAX_DEPTH): LineageRow[] {
  const byId = new Map(rows.map(row => [row.head.id, row]));
  const children = new Map<string, Session[]>();
  function sourceOf({ head }: Session) {
    const id = head.forkedFrom?.session;
    return id !== undefined && id !== head.id ? byId.get(id) : undefined;
  }
  for (const row of rows) {
    const source = sourceOf(row);
    if (!source) continue;
    const id = source.head.id;
    const siblings = children.get(id) ?? [];
    siblings.push(row);
    children.set(id, siblings);
  }

  const result: LineageRow[] = [];
  const emitted = new Set<Session>();
  function emit(root: Session) {
    const stack = [{ session: root, depth: 0 }];
    while (stack.length) {
      const { session, depth } = stack.pop()!;
      if (emitted.has(session)) continue;
      emitted.add(session);
      result.push({ session, depth: Math.min(depth, maxDepth) });
      const branches = children.get(session.head.id) ?? [];
      for (let i = branches.length - 1; i >= 0; i--) {
        stack.push({ session: branches[i], depth: depth + 1 });
      }
    }
  }

  // The first member encountered determines the position of the whole family.
  for (const row of rows) {
    if (emitted.has(row)) continue;
    const seen = new Set<Session>();
    let ancestor = row;
    while (!seen.has(ancestor)) {
      seen.add(ancestor);
      const source = sourceOf(ancestor);
      if (!source) break;
      ancestor = source;
    }
    emit(ancestor);
  }
  return result;
}

export function branchOrigin(session: Session, all: Session[], models: ModelInfo[]): BranchOrigin | null {
  const { forkedFrom } = session.head;
  if (!forkedFrom) return null;
  const source = all.find(row => row.head.id === forkedFrom.session) ?? null;
  const changes: BranchChange[] = [];
  if (!source) return { source, sourceRunning: false, changes };

  const from = source.head;
  const to = session.head;
  if (from.agent !== to.agent) {
    changes.push({ kind: "agent", from: from.agent, to: to.agent });
  } else if (from.route && to.route) {
    const modelName = (id: string) => models.find(model => model.id === id)?.name ?? id;
    if (from.route.model !== to.route.model) {
      changes.push({ kind: "model", from: modelName(from.route.model), to: modelName(to.route.model) });
    }
    if (from.route.reasoningEffort !== to.route.reasoningEffort) {
      changes.push({ kind: "effort", from: from.route.reasoningEffort, to: to.route.reasoningEffort });
    }
  }
  if (from.ceiling.runtime !== to.ceiling.runtime || from.ceiling.interaction !== to.ceiling.interaction) {
    changes.push({ kind: "mode", from: from.ceiling, to: to.ceiling });
  }
  if (from.memory !== to.memory) {
    changes.push({ kind: "memory", from: from.memory, to: to.memory });
  }
  return { source, sourceRunning: source.state === "running" || source.state === "stopping", changes };
}
