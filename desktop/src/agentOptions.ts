import type { AgentOption, AgentOptionValue, Entry, Head } from "./watch";

export function latestAgentOptions(entries: readonly Entry[], head: Pick<Head, "forkedFrom">) {
  const fork = head.forkedFrom?.at ?? 0;
  for (let i = entries.length - 1; i >= 0; i--) {
    const entry = entries[i];
    if (entry.seq <= fork || entry.kind !== "external" || typeof entry.update === "string") continue;
    if ("configOptions" in entry.update) return { turn: entry.turn, options: entry.update.configOptions.options };
  }
  return null;
}

export function shownOptionValue(
  option: AgentOption, chosen: AgentOptionValue | undefined, labels: { on: string; off: string },
): string {
  const value = chosen ?? option.value;
  if ("toggle" in value) return value.toggle ? labels.on : labels.off;
  return option.choices.find(choice => choice.value === value.choice)?.name ?? value.choice;
}
