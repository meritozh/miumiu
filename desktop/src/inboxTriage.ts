import type { Gate, Session } from "./watch";
import type { ProjectRecord } from "./types";

export type GateLocator = {
  era: string;
  root: string;
  session: string;
  gateId: string;
  revision: number;
};
export type TriageKind = Gate["ask"]["kind"];
export interface TriageRow {
  locator: GateLocator;
  kind: TriageKind;
  title: string | null;
  childSession: string | null;
  projectName: string | null;
  preview: string;
}
export interface Triage {
  requests: TriageRow[];
  verify: TriageRow[];
}

export const gateKey = (g: { id: string; revision: number }): string => `${g.id}:${g.revision}`;

export function triage(era: string | null, gates: Gate[], sessions: Session[], projects: ProjectRecord[]): Triage {
  const result: Triage = { requests: [], verify: [] };
  if (era === null || !gates.length) return result;
  const roots = new Map(sessions.map(s => [s.head.id, s]));
  const names = new Map(projects.map(p => [p.id, p.name]));
  for (const { root, session, id, revision, ask } of gates) {
    const owner = roots.get(root);
    const project = owner?.head.projectId;
    const rows = ask.kind === "confirmEffect" ? result.verify : result.requests;
    rows.push({
      locator: { era, root, session, gateId: id, revision },
      kind: ask.kind,
      title: owner?.title || null,
      childSession: root === session ? null : session,
      projectName: project ? names.get(project) ?? null : null,
      preview: ask.kind === "approval" ? ask.description : ask.kind === "question" ? ask.text : ask.claim,
    });
  }
  return result;
}

export function resolveGate(era: string | null, gates: Gate[], loc: GateLocator): Gate | null {
  if (era === null || era !== loc.era) return null;
  return gates.find(g => g.id === loc.gateId && g.revision === loc.revision &&
    g.root === loc.root && g.session === loc.session) ?? null;
}

export function nextRequest(t: Triage, activeId: string | null): GateLocator | null {
  const rows = [...t.requests, ...t.verify];
  return (rows.find(row => row.locator.root !== activeId) ?? rows[0])?.locator ?? null;
}
