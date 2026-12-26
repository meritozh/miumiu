import type { DockAreaLayout, DockNode } from "nsh/base";
import { available, PANELS, type PanelKind } from "../panels/registry";

export const LAYOUT_FORMAT = "miumiu.desktop.layout.v1";
export type LayoutDoc = { dock: DockAreaLayout };
type Features = readonly string[];
type Tabs = Extract<DockNode, { type: "tabs" }>;
const edges = ["left", "right", "bottom"] as const;
const tabs = (kind: PanelKind): Tabs => ({ type: "tabs", panels: [kind], activeIndex: 0 });

export function defaultLayout(avail: Features): LayoutDoc {
  const dock: DockAreaLayout = {
    center: { type: "split", axis: "horizontal", children: [tabs("chat")] },
  };
  if (available("sessions", avail)) dock.left = { layout: tabs("sessions"), size: 250, open: true };
  if (available("inspector", avail)) dock.right = { layout: tabs("inspector"), size: 300, open: false };
  return { dock };
}

function record(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

function size(value: unknown) {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
}

// Rebuild only known geometry. Node ids are allocated by NSH when the document mounts.
export function sanitize(raw: unknown, avail: Features): LayoutDoc {
  if (!record(raw) || raw.format !== LAYOUT_FORMAT || !record(raw.value) || !record(raw.value.dock))
    return defaultLayout(avail);
  const input = raw.value.dock;
  const seen = new Set<string>();
  function clean(node: unknown, depth = 0): DockNode | null {
    if (!record(node) || depth > 16) return null;
    if (node.type === "tabs" && Array.isArray(node.panels)) {
      const active = node.panels[typeof node.activeIndex === "number" ? node.activeIndex : 0];
      const panels = node.panels.filter(id => {
        if (typeof id !== "string" || !Object.hasOwn(PANELS, id) || seen.has(id) ||
            !available(id as PanelKind, avail)) return false;
        seen.add(id);
        return true;
      });
      return panels.length ? { type: "tabs", panels, activeIndex: Math.max(0, panels.indexOf(active)) } : null;
    }
    if (node.type !== "split" || !Array.isArray(node.children)) return null;
    const axis = node.axis === "vertical" ? "vertical" : "horizontal";
    const children: DockNode[] = [];
    const sizes: (number | null)[] = [];
    for (const [index, child] of node.children.entries()) {
      const part = clean(child, depth + 1);
      if (!part) continue;
      children.push(part);
      sizes.push(Array.isArray(node.sizes) ? size(node.sizes[index]) : null);
    }
    return children.length ? { type: "split", axis, children, sizes } : null;
  }
  const center = clean(input.center);
  if (!center) return defaultLayout(avail);
  const dock: DockAreaLayout = {
    center: center.type === "split" ? center : { type: "split", axis: "horizontal", children: [center] },
  };
  for (const edge of edges) {
    const region = input[edge];
    if (!record(region)) continue;
    const layout = clean(region.layout);
    if (layout) dock[edge] = { layout, size: size(region.size), open: region.open !== false,
      collapsible: region.collapsible !== false };
  }
  if (!seen.has("chat")) firstGroup(dock.center).panels.push("chat");
  return { dock };
}

function firstGroup(node: DockNode): Tabs {
  if (node.type === "tabs") return node;
  if (!node.children.length) node.children.push({ type: "tabs", panels: [] });
  return firstGroup(node.children[0]);
}

function find(node: DockNode, kind: PanelKind): Tabs | undefined {
  if (node.type === "tabs") return node.panels.includes(kind) ? node : undefined;
  for (const child of node.children) {
    const group = find(child, kind);
    if (group) return group;
  }
}

function locate(dock: DockAreaLayout, kind: PanelKind) {
  for (const edge of edges) {
    const region = dock[edge];
    const group = region && find(region.layout, kind);
    if (group) return { group, region };
  }
  return { group: find(dock.center, kind), region: null };
}

export function visible(doc: LayoutDoc, kind: PanelKind) {
  const { group, region } = locate(doc.dock, kind);
  return region?.open !== false && group?.panels[group.activeIndex ?? 0] === kind;
}

export function openPanel(doc: LayoutDoc, kind: PanelKind, avail: Features): LayoutDoc {
  if (!available(kind, avail) || visible(doc, kind)) return doc;
  const dock: DockAreaLayout = JSON.parse(JSON.stringify(doc.dock));
  const { group, region } = locate(dock, kind);
  if (region) region.open = true;
  if (group) {
    group.activeIndex = group.panels.indexOf(kind);
    return { dock };
  }
  const home = PANELS[kind].home;
  if (home !== "center" && !dock[home]) {
    dock[home] = { layout: tabs(kind), open: true, size: defaultLayout(avail).dock[home]?.size };
    return { dock };
  }
  const target = home === "center" ? null : dock[home];
  if (target) target.open = true;
  const dest = firstGroup(target?.layout ?? dock.center);
  dest.activeIndex = dest.panels.push(kind) - 1;
  return { dock };
}

export function togglePanel(doc: LayoutDoc, kind: Exclude<PanelKind, "chat">, avail: Features): LayoutDoc {
  if (!visible(doc, kind)) return openPanel(doc, kind, avail);
  const copy: LayoutDoc = JSON.parse(JSON.stringify(doc));
  const { group, region } = locate(copy.dock, kind);
  if (region && region.layout === group && group.panels.length === 1) {
    region.open = false;
    return copy;
  }
  // A moved panel may share its dock with chat. Close only that tab.
  group?.panels.splice(group.panels.indexOf(kind), 1);
  return sanitize({ format: LAYOUT_FORMAT, value: copy }, avail);
}
