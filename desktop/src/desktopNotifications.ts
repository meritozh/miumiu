import type { Gate, Session } from "./watch";
import type { GateLocator } from "./inboxTriage";
import { endedNotice, settledTurn } from "./sessionAttention";

export type Notice = Gate["ask"]["kind"] | "turnFailed" | "replyReady";
export type PressTarget =
  | { kind: "gate"; locator: GateLocator }
  | { kind: "session"; root: string };
export interface NotifySnapshot {
  era: string | null;
  quiet: boolean;
  gates: Gate[];
  sessions: Session[];
  reading: string | null;
  active: boolean;
}
export interface NotifyLedger {
  era: string;
  gates: Record<string, number>;
  turns: Record<string, number>;
  shown: Record<string, PressTarget>;
}
export type NotifyAction =
  | { kind: "show"; root: string; notice: Notice; silent: boolean }
  | { kind: "close"; root: string };

const prefix = "session:";
export const noticeId = (root: string): string => prefix + root;
const has = (map: object, key: string) => Object.prototype.hasOwnProperty.call(map, key);
const closeAll = (shown: Record<string, PressTarget>): NotifyAction[] =>
  Object.keys(shown).map(root => ({ kind: "close", root }));

export function stepNotifications(prev: NotifyLedger | null, s: NotifySnapshot):
  { ledger: NotifyLedger | null; actions: NotifyAction[] } {
  const { era } = s;
  if (era === null) return { ledger: null, actions: prev ? closeAll(prev.shown) : [] };
  const gates = Object.fromEntries(s.gates.map(g => [g.id, g.revision]));
  const turns = Object.fromEntries(s.sessions.map(row => [row.head.id, settledTurn(row)]));
  const eraChanged = prev !== null && prev.era !== era;
  const shown = prev?.era === era ? { ...prev.shown } : {};
  const ledger = { era, gates, turns, shown };
  if (eraChanged) return { ledger, actions: closeAll(prev.shown) };
  if (s.quiet || prev === null) return { ledger, actions: [] };

  const actions: NotifyAction[] = [];
  const openGateByRoot = new Map<string, Gate>();
  const candidates = new Map<string, { notice: Notice; target: PressTarget }>();
  for (const gate of s.gates) {
    const { id, revision, root, session, ask } = gate;
    if (!openGateByRoot.has(root)) openGateByRoot.set(root, gate);
    const locator = { era, root, session, gateId: id, revision };
    if (!has(prev.gates, id) && !candidates.has(root)) {
      candidates.set(root, { notice: ask.kind, target: { kind: "gate", locator } });
    }
    const current = shown[root];
    if (current?.kind === "gate" && current.locator.gateId === id && current.locator.revision !== revision) {
      shown[root] = { kind: "gate", locator };
    }
  }
  for (const row of s.sessions) {
    const root = row.head.id;
    // Never overwrite a still-open gate notice on the same root with a turn result.
    if (candidates.has(root) || openGateByRoot.has(root) || !has(prev.turns, root) || turns[root] <= prev.turns[root]) continue;
    const outcome = endedNotice(row.state);
    if (!outcome) continue;
    const notice = outcome === "failed" ? "turnFailed" : "replyReady";
    candidates.set(root, { notice, target: { kind: "session", root } });
  }

  for (const [root, { notice, target }] of candidates) {
    if (s.active && s.reading === root) continue;
    actions.push({ kind: "show", root, notice, silent: notice === "replyReady" });
    shown[root] = target;
  }
  for (const [root, target] of Object.entries(shown)) {
    const readingActive = s.active && s.reading === root;
    const resolved = target.kind === "gate" && !has(gates, target.locator.gateId);
    if (!resolved && !readingActive) continue;
    if (resolved && !readingActive) {
      const remaining = openGateByRoot.get(root);
      if (remaining) {
        shown[root] = {
          kind: "gate",
          locator: {
            era,
            root: remaining.root,
            session: remaining.session,
            gateId: remaining.id,
            revision: remaining.revision,
          },
        };
        actions.push({ kind: "show", root, notice: remaining.ask.kind, silent: true });
        continue;
      }
    }
    actions.push({ kind: "close", root });
    delete shown[root];
  }
  return { ledger, actions };
}

export function pressTarget(ledger: NotifyLedger | null, id: string): PressTarget | null {
  if (!id.startsWith(prefix) || id.length === prefix.length) return null;
  const root = id.slice(prefix.length);
  return ledger && has(ledger.shown, root) ? ledger.shown[root] : { kind: "session", root };
}
