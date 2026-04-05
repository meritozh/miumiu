import { existsSync } from 'node:fs';

import { createMemoryStore, type MemoryStore } from '@miumiu/memory';
import { runDreamBatch as defaultRunDreamBatch, type DreamBatchInput, type DreamBatchResult } from '@miumiu/memory/dream';
import { buildRuntimeProfile } from '@miumiu/runtime-core';

export interface DreamSchedulerTickInput {
  homeDir: string;
  isIdle: () => boolean;
  memoryStore?: MemoryStore;
  batchSize?: number;
  dreamRunId?: string;
  sessionId?: string | null;
  now?: () => number;
  createActionId?: () => string;
  runDreamBatch?: (input: DreamBatchInput) => Promise<DreamBatchResult>;
}

export async function runDreamSchedulerTick({
  homeDir,
  isIdle,
  memoryStore,
  batchSize = 5,
  dreamRunId,
  sessionId = 'daemon-dream',
  now,
  createActionId,
  runDreamBatch = defaultRunDreamBatch
}: DreamSchedulerTickInput): Promise<DreamBatchResult> {
  const sqlitePath = memoryStore ? null : buildRuntimeProfile(homeDir).sqlitePath;

  if (!memoryStore && (!sqlitePath || !existsSync(sqlitePath))) {
    return {
      started: false,
      processed: [],
      cancelled: false
    };
  }

  const normalizedBatchSize = Number.isFinite(batchSize) && batchSize > 0 ? Math.floor(batchSize) : 0;

  if (normalizedBatchSize === 0) {
    return {
      started: false,
      processed: [],
      cancelled: false
    };
  }

  const store = memoryStore ?? createMemoryStore(sqlitePath!);
  const candidates = collectDreamCandidates({
    actions: store.evolution.listDreamBacklogActions(),
    batchSize: normalizedBatchSize
  });

  if (candidates.length === 0) {
    return {
      started: false,
      processed: [],
      cancelled: false
    };
  }

  const idleNow = isIdle();

  return runDreamBatch({
    isIdle: idleNow,
    batchSize: normalizedBatchSize,
    candidates,
    dreamRunId,
    sessionId,
    memoryStore: store,
    evolutionStore: store.evolution,
    now,
    createActionId
  });
}

export function isDaemonIdle({
  actions,
  nowTs,
  idleWindowMs
}: {
  actions: Array<{ actionType: string; detailJson?: string; createdAtTs: number }>;
  nowTs: number;
  idleWindowMs: number;
}): boolean {
  const latestForegroundActionTs = actions.find((action) => isForegroundEvolutionAction(action.actionType, action.detailJson))?.createdAtTs;

  if (latestForegroundActionTs === undefined) {
    return true;
  }

  return nowTs - latestForegroundActionTs >= idleWindowMs;
}

function collectDreamCandidates({
  actions,
  batchSize
}: {
  actions: Array<{ actionType: string; memoryId: string | null; detailJson?: string; createdAtTs: number }>;
  batchSize: number;
}): string[] {
  const latestCandidateTsByMemoryId = new Map<string, number>();
  const latestDreamProcessedTsByMemoryId = new Map<string, number>();
  const latestEligibleTsByMemoryId = new Map<string, number>();

  for (const action of actions) {
    if (action.actionType === 'candidate_created' && action.memoryId) {
      const previousTs = latestCandidateTsByMemoryId.get(action.memoryId) ?? -1;

      if (action.createdAtTs > previousTs) {
        latestCandidateTsByMemoryId.set(action.memoryId, action.createdAtTs);
      }
    }

    if (action.actionType === 'dream_completed' || action.actionType === 'dream_failed') {
      for (const memoryId of parseProcessedMemoryIds(action.detailJson)) {
        const previousTs = latestDreamProcessedTsByMemoryId.get(memoryId) ?? -1;

        if (action.createdAtTs > previousTs) {
          latestDreamProcessedTsByMemoryId.set(memoryId, action.createdAtTs);
        }
      }
    }
  }

  for (const [memoryId, latestCandidateTs] of latestCandidateTsByMemoryId) {
    const previousTs = latestEligibleTsByMemoryId.get(memoryId) ?? -1;

    latestEligibleTsByMemoryId.set(memoryId, Math.max(previousTs, latestCandidateTs));
  }

  const candidates: string[] = [];
  const seen = new Set<string>();

  const orderedMemoryIds = [...latestEligibleTsByMemoryId.entries()]
    .sort((left, right) => right[1] - left[1] || left[0].localeCompare(right[0]))
    .map(([memoryId]) => memoryId);

  for (const memoryId of orderedMemoryIds) {
    if (seen.has(memoryId)) {
      continue;
    }

    const latestEligibleTs = latestEligibleTsByMemoryId.get(memoryId) ?? -1;
    const latestProcessedTs = latestDreamProcessedTsByMemoryId.get(memoryId) ?? -1;

    if (latestEligibleTs <= latestProcessedTs) {
      continue;
    }

    seen.add(memoryId);
    candidates.push(memoryId);

    if (candidates.length >= batchSize) {
      break;
    }
  }

  return candidates;
}

function isDreamLifecycleAction(actionType: string): boolean {
  return actionType === 'dream_started' || actionType === 'dream_failed' || actionType === 'dream_completed' || actionType === 'dream_cancelled';
}

function isForegroundEvolutionAction(actionType: string, detailJson?: string): boolean {
  if (isDreamLifecycleAction(actionType)) {
    return false;
  }

  return !isDreamOriginatedMutationAction(actionType, detailJson);
}

function parseProcessedMemoryIds(detailJson?: string): string[] {
  if (!detailJson) {
    return [];
  }

  try {
    const parsed = JSON.parse(detailJson) as { processed?: unknown };

    return Array.isArray(parsed.processed)
      ? parsed.processed.filter((value): value is string => typeof value === 'string')
      : [];
  } catch {
    return [];
  }
}

function isDreamOriginatedMutationAction(actionType: string, detailJson?: string): boolean {
  if (!actionType.startsWith('memory_') || !detailJson) {
    return false;
  }

  try {
    const parsed = JSON.parse(detailJson) as { dreamRunId?: unknown };

    return typeof parsed.dreamRunId === 'string' && parsed.dreamRunId.length > 0;
  } catch {
    return false;
  }
}
