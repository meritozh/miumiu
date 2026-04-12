import type { MemoryStore } from "../memory/store.ts";
import type { RuntimePaths } from "../memory/paths.ts";
import type { EvolutionActionType, MemoryRecord } from "../memory/types.ts";
import { runDreamBatch } from "../memory/dream.ts";
import {
  computeEvolutionSignals,
  decideDreamAction,
  decideTierAction,
} from "../memory/evolution.ts";
import { selectCandidates } from "./candidate_selector.ts";
import { promoteToKnowledge, removeKnowledgeFile } from "./knowledge_writer.ts";

export interface DreamCycleResult {
  runId: string;
  selected: number;
  merged: number;
  promoted: number;
  demoted: number;
  pruned: number;
  conflicted: number;
  durationMs: number;
}

export interface DreamCycleOptions {
  stalenessThresholdMs: number;
  /**
   * Optional logger for per-record warnings during the cycle. Defaults to
   * a no-op so unit tests don't emit noise. Production caller (the daemon
   * loop) passes a file-backed logger.
   */
  log?: (message: string) => void;
}

/**
 * Run one full dream cycle:
 *   1. Create a DreamRun row (status=started)
 *   2. Select candidates via the hybrid selector
 *   3. Run the merge batch (exact + near-duplicate merges)
 *   4. For each surviving active candidate, compute signals, apply the
 *      dream decision + tier decision, promote to knowledge on tier=long,
 *      record an evolution action per applied decision
 *   5. Complete the DreamRun row
 *
 * On any uncaught error, marks the DreamRun row as 'failed' before
 * rethrowing so the outer loop can log and continue.
 */
export function runDreamCycle(
  store: MemoryStore,
  paths: RuntimePaths,
  nowTs: number,
  opts: DreamCycleOptions,
): DreamCycleResult {
  const log = opts.log ?? (() => {});
  const runId = crypto.randomUUID();
  store.createDreamRun(runId, nowTs);

  let merged = 0;
  let promoted = 0;
  let demoted = 0;
  let pruned = 0;
  let conflicted = 0;
  let candidateIds: string[] = [];

  try {
    candidateIds = selectCandidates(store, nowTs, opts.stalenessThresholdMs);

    const batchResult = runDreamBatch(store, candidateIds);
    merged = batchResult.mergedCount;

    for (const id of candidateIds) {
      const record = store.getRecord(id);
      if (record === null || record.status !== "active") continue;

      const signals = computeEvolutionSignals({
        mentionCount: record.mentionCount,
        reuseCount: record.reuseCount,
        correctedCount: 0,
        contradictionCount: 0,
        lastUsedAtTs: record.lastUsedAtTs,
        nowTs,
      });

      const dreamDecision = decideDreamAction({
        isIdentityCritical: record.coreIdentityScore >= 0.9,
        mentionStrength: signals.mentionStrength,
        reuseStrength: signals.reuseStrength,
        staleness: signals.staleness,
        contradictionPressure: signals.contradictionPressure,
      });

      const tierDecision = decideTierAction({
        importanceScore: record.importanceScore,
        coreIdentityScore: record.coreIdentityScore,
        mentionCount: record.mentionCount,
        reuseCount: record.reuseCount,
        contradictionRisk: record.contradictionRisk,
      });

      // Note: decideDreamAction can return "memory_promoted" (reuseStrength >= 3).
      // No explicit branch is needed because decideTierAction guarantees at least
      // "promote_to_middle" when reuseCount >= 2, and reuseStrength === reuseCount
      // via computeEvolutionSignals. The tier branch fires correctly.
      let appliedActionType: EvolutionActionType | null = null;
      const appliedReason = dreamDecision.reason;

      if (dreamDecision.type === "memory_pruned") {
        try {
          store.updateStatus(record.memoryId, "pruned");
          pruned++;
          appliedActionType = "memory_pruned";
          try {
            removeKnowledgeFile(paths, record.memoryId);
          } catch { /* best-effort cleanup */ }
        } catch (err) {
          log(
            `[cycle-warn] updateStatus pruned ${record.memoryId}: ${
              err instanceof Error ? err.message : String(err)
            }`,
          );
        }
      } else if (
        dreamDecision.type === "memory_conflicted" ||
        tierDecision === "mark_conflicted"
      ) {
        try {
          store.updateStatus(record.memoryId, "conflicted");
          conflicted++;
          appliedActionType = "memory_conflicted";
        } catch (err) {
          log(
            `[cycle-warn] updateStatus conflicted ${record.memoryId}: ${
              err instanceof Error ? err.message : String(err)
            }`,
          );
        }
      } else if (
        tierDecision === "promote_to_long" && record.tier !== "long"
      ) {
        const updated: MemoryRecord = {
          ...record,
          tier: "long",
          lastSeenAtTs: nowTs,
        };
        try {
          store.upsertRecord(updated);
          try {
            promoteToKnowledge(paths, updated, nowTs);
          } catch (err) {
            log(
              `[cycle-warn] promoteToKnowledge ${record.memoryId}: ${
                err instanceof Error ? err.message : String(err)
              }`,
            );
          }
          promoted++;
          appliedActionType = "memory_promoted";
        } catch (err) {
          log(
            `[cycle-warn] upsertRecord promote ${record.memoryId}: ${
              err instanceof Error ? err.message : String(err)
            }`,
          );
        }
      } else if (
        tierDecision === "promote_to_middle" && record.tier === "short"
      ) {
        try {
          store.upsertRecord({
            ...record,
            tier: "middle",
            lastSeenAtTs: nowTs,
          });
          promoted++;
          appliedActionType = "memory_promoted";
        } catch (err) {
          log(
            `[cycle-warn] upsertRecord promote-middle ${record.memoryId}: ${
              err instanceof Error ? err.message : String(err)
            }`,
          );
        }
      } else if (dreamDecision.type === "memory_downgraded") {
        if (record.tier === "long") {
          try {
            store.upsertRecord({
              ...record,
              tier: "middle",
              lastSeenAtTs: nowTs,
            });
            demoted++;
            appliedActionType = "memory_downgraded";
            try {
              removeKnowledgeFile(paths, record.memoryId);
            } catch { /* best-effort cleanup */ }
          } catch (err) {
            log(
              `[cycle-warn] upsertRecord demote-long ${record.memoryId}: ${
                err instanceof Error ? err.message : String(err)
              }`,
            );
          }
        } else if (record.tier === "middle") {
          try {
            store.upsertRecord({
              ...record,
              tier: "short",
              lastSeenAtTs: nowTs,
            });
            demoted++;
            appliedActionType = "memory_downgraded";
          } catch (err) {
            log(
              `[cycle-warn] upsertRecord demote-middle ${record.memoryId}: ${
                err instanceof Error ? err.message : String(err)
              }`,
            );
          }
        }
        // already short: no-op
      }

      if (appliedActionType !== null) {
        try {
          store.recordEvolutionAction({
            actionId: crypto.randomUUID(),
            actionType: appliedActionType,
            memoryId: record.memoryId,
            sessionId: null,
            detailJson: JSON.stringify({
              reason: appliedReason,
              tier: tierDecision,
            }),
            createdAtTs: nowTs,
          });
        } catch (err) {
          log(
            `[cycle-warn] recordEvolutionAction ${record.memoryId}: ${
              err instanceof Error ? err.message : String(err)
            }`,
          );
        }
      }
    }
  } catch (err) {
    store.completeDreamRun({
      runId,
      status: "failed",
      completedAtTs: Date.now(),
      batchSize: candidateIds.length,
    });
    throw err;
  }

  const completedAtTs = Date.now();
  store.completeDreamRun({
    runId,
    status: "completed",
    completedAtTs,
    batchSize: candidateIds.length,
  });

  return {
    runId,
    selected: candidateIds.length,
    merged,
    promoted,
    demoted,
    pruned,
    conflicted,
    durationMs: completedAtTs - nowTs,
  };
}
