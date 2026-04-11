import type { MemoryStore } from "../memory/store.ts";

/**
 * Select memory IDs eligible for dream-cycle processing.
 *
 * Hybrid policy:
 *   (a) memoryIds from `candidate_created` evolution actions written
 *       since the last completed DreamRun (cursor = max completed_at_ts
 *       of status='completed' dream runs, or 0 if none)
 *   (b) currently-active short-tier records whose lastSeenAtTs is older
 *       than `stalenessThresholdMs` — so un-mentioned old records still
 *       reach decideDreamAction's staleness branch and can be pruned
 *
 * The two sets are unioned and deduped. Order is not significant.
 */
export function selectCandidates(
  store: MemoryStore,
  nowTs: number,
  stalenessThresholdMs: number,
): string[] {
  const cursor = store.getLastCompletedDreamRunTs() ?? 0;

  const recentIds = store
    .getEvolutionActionsByTypeSince("candidate_created", cursor)
    .map((action) => action.memoryId)
    .filter((id): id is string => id !== null);

  const staleIds = store
    .listRecords({ tier: "short", status: "active" })
    .filter((record) => nowTs - record.lastSeenAtTs >= stalenessThresholdMs)
    .map((record) => record.memoryId);

  return Array.from(new Set([...recentIds, ...staleIds]));
}
