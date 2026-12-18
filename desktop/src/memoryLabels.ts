// What the memory and purge screens say about the daemon's records.
import type { MemoryClass, MemoryOrigin, MemorySourceView, PurgeBlocker } from "./types";

export const MEMORY_CLASS_LABELS: Record<MemoryClass, string> = {
  personal: "个人",
  knowledge: "知识",
};

export const MEMORY_ORIGIN_LABELS: Record<MemoryOrigin, string> = {
  distilled: "提炼",
  owner: "手写",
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

/** What is left of the record a memory came from. */
export function memorySourceText(source: MemorySourceView): string {
  switch (source.state) {
    case "available":
      return source.excerpt || "（原文太长，没有摘录）";
    case "expired":
      return "原文已过期";
    case "purged":
      return "已清除";
  }
}

function pad(n: number): string {
  return n < 10 ? `0${n}` : String(n);
}

/** A memory's revision time, in local time to the minute. */
export function formatMemoryTime(ms: number): string {
  const d = new Date(ms);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}
