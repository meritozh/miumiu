import { cleanup, type ViewRef } from "nsh";

const queue = new Set<ViewRef>();
const gateNodes = new Map<string, ViewRef>();
let pendingGateKey: string | null = null;

export function queueTarget() {
  return (node: ViewRef) => {
    queue.add(node);
    cleanup(() => queue.delete(node));
  };
}

export function revealQueue() {
  cancelGateReveal();
  queue.values().next().value?.reveal({ animated: false });
}

export function cancelGateReveal() {
  pendingGateKey = null;
}

export function gateTarget(key: string) {
  return (node: ViewRef) => {
    gateNodes.set(key, node);
    cleanup(() => {
      if (gateNodes.get(key) === node) gateNodes.delete(key);
    });
    if (pendingGateKey !== key) return;
    pendingGateKey = null;
    // Wait for layout when navigation mounts the requested card.
    setTimeout(() => {
      if (gateNodes.get(key) === node) node.reveal({ animated: false });
    }, 0);
  };
}

export function revealGate(key: string) {
  const node = gateNodes.get(key);
  pendingGateKey = node ? null : key;
  node?.reveal({ animated: false });
}
