import { cleanup, type ViewRef } from "nsh";

export type AttentionTarget = "approvals" | "queue" | "reconcile" | "projection";

// Chat can already be open, or mount during navigation. Keep only mounted
// targets and reveal the first waiting item after NSH applies the route.
const targets: Record<AttentionTarget, Set<ViewRef>> = {
  approvals: new Set(),
  queue: new Set(),
  reconcile: new Set(),
  projection: new Set(),
};

export function attentionTarget(kind: AttentionTarget) {
  return (node: ViewRef) => {
    targets[kind].add(node);
    cleanup(() => targets[kind].delete(node));
  };
}

export function revealAttention(kind: AttentionTarget) {
  targets[kind].values().next().value?.reveal({ animated: false });
}
