import { join } from "node:path";
import type { MemoryRecord } from "../memory/types.ts";
import type { RuntimePaths } from "../memory/paths.ts";
import { writeKnowledge } from "../memory/knowledge.ts";

const TITLE_MAX_LEN = 60;

function truncateForTitle(text: string): string {
  const trimmed = text.trim();
  if (trimmed.length <= TITLE_MAX_LEN) return trimmed;
  return trimmed.slice(0, TITLE_MAX_LEN - 1) + "…";
}

function toIso(ts: number): string {
  return new Date(ts).toISOString();
}

function toIsoOrNull(ts: number | null): string {
  return ts === null ? "null" : toIso(ts);
}

/**
 * Render a long-tier memory record to its markdown knowledge file.
 *
 * Filename: <memoryId>.md under paths.knowledgeDir.
 * Idempotent: re-promoting the same record with the same `nowTs` produces
 * identical bytes (important for tests and for re-promotion after no-op
 * signal shifts). The production caller (dream cycle) passes the cycle's
 * nowTs so all promotions in one cycle share a timestamp.
 *
 * The SQLite memory_records.tier is the source of truth. This markdown file
 * is a human-readable mirror and is NOT deleted on demotion or pruning in
 * this phase — cleanup is a follow-up task.
 */
export function promoteToKnowledge(
  paths: RuntimePaths,
  record: MemoryRecord,
  nowTs: number = Date.now(),
): void {
  const title = truncateForTitle(record.summary ?? record.content);
  const frontmatter = [
    "---",
    `memoryId: ${record.memoryId}`,
    `kind: ${record.kind}`,
    `tier: ${record.tier}`,
    `promotedAt: ${toIso(nowTs)}`,
    `firstSeen: ${toIso(record.firstSeenAtTs)}`,
    `lastSeen: ${toIso(record.lastSeenAtTs)}`,
    `lastUsed: ${toIsoOrNull(record.lastUsedAtTs)}`,
    `mentionCount: ${record.mentionCount}`,
    `reuseCount: ${record.reuseCount}`,
    `importanceScore: ${record.importanceScore}`,
    `coreIdentityScore: ${record.coreIdentityScore}`,
    "---",
    "",
    `# ${title}`,
    "",
    record.content,
    "",
  ].join("\n");

  writeKnowledge(paths.knowledgeDir, `${record.memoryId}.md`, frontmatter);
}

/**
 * Remove the markdown knowledge file for a memory record.
 * Called when a record is pruned or demoted from tier="long".
 * Swallows errors — the file may not exist if the record was
 * never promoted, or was already cleaned up.
 */
export function removeKnowledgeFile(
  paths: RuntimePaths,
  memoryId: string,
): void {
  try {
    Deno.removeSync(join(paths.knowledgeDir, `${memoryId}.md`));
  } catch { /* file may not exist */ }
}
