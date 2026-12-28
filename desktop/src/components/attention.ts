import { cleanup, type ViewRef } from "nsh";

export type AttentionTarget = "inbox" | "queue";

// Chat can already be open, or mount during navigation. Keep only mounted
// targets and reveal the first waiting item after NSH applies the route.
const targets: Record<AttentionTarget, Set<ViewRef>> = {
  inbox: new Set(),
  queue: new Set(),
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
