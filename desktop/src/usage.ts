import type { Entry, Usage } from "./watch";

function reported(turn: number, usage: Usage) {
  return Object.values(usage).some(value => value !== null) ? { turn, usage } : null;
}

export function turnUsage(entries: Entry[]) {
  for (let i = entries.length - 1; i >= 0; i--) {
    const entry = entries[i];
    if (entry.kind === "turnEnd") return reported(entry.turn, entry.usage);
  }
  return null;
}

function sum(a: number | null, b: number | null) {
  return a === null || b === null ? null : a + b;
}

export function liveUsage(entries: Entry[]) {
  const turn = entries.at(-1)?.turn;
  if (turn === undefined) return null;
  let total: Usage | null = null;
  for (let i = entries.length - 1; i >= 0 && entries[i].turn === turn; i--) {
    const entry = entries[i];
    if (entry.kind === "turnEnd") return null;
    if (entry.kind !== "model") continue;
    const step = entry.usage;
    total = total === null ? step : {
      inputTokens: sum(total.inputTokens, step.inputTokens),
      outputTokens: sum(total.outputTokens, step.outputTokens),
      totalTokens: sum(total.totalTokens, step.totalTokens),
      cachedInputTokens: sum(total.cachedInputTokens, step.cachedInputTokens),
      cacheWriteTokens: sum(total.cacheWriteTokens, step.cacheWriteTokens),
      reasoningTokens: sum(total.reasoningTokens, step.reasoningTokens),
    };
  }
  return total && reported(turn, total);
}

export function cacheHitRate({ inputTokens, cachedInputTokens }: Usage) {
  return inputTokens !== null && inputTokens > 0 && cachedInputTokens !== null
    ? cachedInputTokens / inputTokens : null;
}
