import { retrieveMemories } from "../memory/retriever.ts";
import type { MemoryStore } from "../memory/store.ts";
import type { MemoryRecord } from "../memory/types.ts";

const MAX_ENTRIES = 5;
const MAX_CONTENT_LEN = 200;

function summarize(record: MemoryRecord): string {
  const text = record.summary ?? record.content;
  if (text.length <= MAX_CONTENT_LEN) return text;
  return text.slice(0, MAX_CONTENT_LEN - 1) + "…";
}

export function buildMemoryPrefix(
  store: MemoryStore,
  query: string,
): string {
  let records: MemoryRecord[];
  try {
    records = retrieveMemories(store, query, { limit: MAX_ENTRIES });
  } catch {
    // The chat loop must never fail because memory retrieval failed.
    // Any store error (bad FTS query, corrupted DB, etc.) returns no prefix.
    return "";
  }
  if (records.length === 0) return "";

  const top = records.slice(0, MAX_ENTRIES);
  const lines = top.map((r) => `- ${summarize(r)}`);
  return "Relevant things you know about the user:\n" + lines.join("\n");
}
