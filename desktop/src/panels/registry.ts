export type PanelKind = "sessions" | "chat" | "inspector" | "memories";

interface Panel {
  kind: PanelKind;
  titleKey: "sidebar.chats" | "panel.chat" | "inspector.title" | "memories.title";
  requires?: readonly string[];
  instance: "single";
  closable: boolean;
  home: "left" | "center" | "right";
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
  { kind: "sessions", titleKey: "sidebar.chats", instance: "single", closable: true, home: "left" },
  { kind: "chat", titleKey: "panel.chat", instance: "single", closable: false, home: "center" },
  { kind: "inspector", titleKey: "inspector.title", instance: "single", closable: true, home: "right" },
  { kind: "memories", titleKey: "memories.title", requires: ["knowledge/memory"],
    instance: "single", closable: true, home: "center" },
]);

export function available(kind: PanelKind, features: readonly string[]): boolean {
  return PANELS[kind].requires?.every((feature) => features.includes(feature)) ?? true;
}
