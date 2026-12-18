// What the memory and purge screens say about the daemon's records.
import type { MemoryClass, PurgeBlocker } from "./types";

export const MEMORY_CLASS_LABELS: Record<MemoryClass, string> = {
  personal: "个人",
  knowledge: "知识",
};

/** Why a session cannot be purged yet. */
export function purgeBlockerText(blocker: PurgeBlocker): string {
  switch (blocker.kind) {
    case "open_turn":
      return "这个会话还有正在进行的回复，结束后再清除。";
    case "work":
      return `由这个会话授权的工作 ${blocker.work_id} 还没结束。`;
    case "graph_run":
      return `这个会话里的工作流 ${blocker.run_id} 还没结束。`;
  }
}
