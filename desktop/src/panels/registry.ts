import type { JSX } from "nsh";
import type { PanelContext } from "./context";
import { chat, inspector, memories, sessions } from "./adapters";

export type PanelKind = "sessions" | "chat" | "inspector" | "memories";

interface Panel {
  kind: PanelKind;
  titleKey: "sidebar.chats" | "session.untitled" | "inspector.title" | "memories.title";
  requires?: readonly string[];
  instance: "single";
  closable: boolean;
  home: "left" | "center" | "right";
  render: (cx: PanelContext) => JSX.Element;
}

export function registerPanels(entries: readonly Panel[]): Readonly<Record<PanelKind, Panel>> {
  const panels: Partial<Record<PanelKind, Panel>> = {};
  for (const panel of entries) {
    if (panels[panel.kind]) throw new Error(`Duplicate panel: ${panel.kind}`);
    panels[panel.kind] = panel;
  }
  const { sessions, chat, inspector, memories } = panels;
  if (!sessions || !chat || !inspector || !memories) throw new Error("Incomplete panel registry");
  return { sessions, chat, inspector, memories };
}

export const PANELS = registerPanels([
  { kind: "sessions", titleKey: "sidebar.chats", instance: "single", closable: true, home: "left", render: sessions },
  { kind: "chat", titleKey: "session.untitled", instance: "single", closable: false, home: "center", render: chat },
  { kind: "inspector", titleKey: "inspector.title", instance: "single", closable: true, home: "right", render: inspector },
  { kind: "memories", titleKey: "memories.title", requires: ["knowledge/memory"],
    instance: "single", closable: true, home: "center", render: memories },
]);

export function available(kind: PanelKind, features: readonly string[]): boolean {
  return PANELS[kind].requires?.every((feature) => features.includes(feature)) ?? true;
}
