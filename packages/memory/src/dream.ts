import { randomUUID } from 'node:crypto';

import type { MemoryAuditDetail } from './audit.js';
import {
  createMemoryMergeDecisionDetail,
  createMemorySplitDecisionDetail,
  type MemorySplitDecisionDetail
} from './evolution-types.js';
import { decideDreamEvolutionAction } from './evolution-policy.js';
import { computeEvolutionSignals } from './evolution-scoring.js';
import { classifyDreamNearDuplicatePair } from './internal/dream-near-duplicate.js';
import type { MemoryRecordRow, MemoryStore } from './store.js';

export interface DreamBatchInput {
  isIdle: boolean;
  batchSize: number;
  candidates: string[];
  dreamRunId?: string;
  sessionId?: string | null;
  memoryStore?: Pick<MemoryStore, 'transaction' | 'records' | 'links' | 'audit' | 'evolution'>;
  evolutionStore?: Pick<MemoryStore['evolution'], 'appendAction' | 'appendDreamRun'>;
  lifecycle?: DreamLifecycleCallbacks;
  now?: () => number;
  createActionId?: () => string;
  createMemoryId?: () => string;
}

export interface DreamBatchResult {
  started: boolean;
  processed: string[];
  cancelled: boolean;
}

export interface DreamLifecycleEvent {
  dreamRunId: string;
  sessionId: string | null;
  batchSize: number;
  candidateCount: number;
  processed: string[];
  startedAtTs: number;
  completedAtTs: number | null;
}

export interface DreamLifecycleCallbacks {
  onStarted?: (event: DreamLifecycleEvent) => void | Promise<void>;
  onCompleted?: (event: DreamLifecycleEvent) => void | Promise<void>;
  onCancelled?: (event: DreamLifecycleEvent) => void | Promise<void>;
}

interface DreamSplitPlan {
  decision: MemorySplitDecisionDetail['decision'];
  splitClauses: string[];
  retainedClauses: string[];
  allowContentFallback?: boolean;
}

const DREAM_IDENTITY_HEAVY_EQUIVALENCE_THRESHOLD = 0.7;

type DreamEquivalenceDecision =
  | {
      decision: 'equivalent_merge';
      duplicateMemoryId: string;
      canonicalMemoryId: string;
      sourceNormalizedContent: string;
      targetNormalizedContent: string;
      reasonCodes: string[];
      overlapScore: number;
      sharedTokenCount: number;
    }
  | {
      decision: 'no_match';
    };

export async function runDreamBatch(input: DreamBatchInput): Promise<DreamBatchResult> {
  const now = input.now ?? Date.now;
  const createActionId = input.createActionId ?? randomUUID;
  const createMemoryId = input.createMemoryId ?? randomUUID;
  const dreamRunId = input.dreamRunId ?? randomUUID();
  const sessionId = input.sessionId ?? null;
  const batchSize = Number.isFinite(input.batchSize) && input.batchSize > 0 ? input.batchSize : 0;

  if (!input.isIdle) {
    const cancelledAtTs = now();
    const cancelledEvent: DreamLifecycleEvent = {
      dreamRunId,
      sessionId,
      batchSize,
      candidateCount: input.candidates.length,
      processed: [],
      startedAtTs: cancelledAtTs,
      completedAtTs: cancelledAtTs
    };

    await persistDreamLifecycle({
      input,
      actionId: createActionId(),
      actionType: 'dream_cancelled',
      dreamStatus: 'cancelled',
      event: cancelledEvent,
      callback: input.lifecycle?.onCancelled
    });

    return {
      started: false,
      processed: [],
      cancelled: true
    };
  }

  const startedAtTs = now();
  const startedEvent: DreamLifecycleEvent = {
    dreamRunId,
    sessionId,
    batchSize,
    candidateCount: input.candidates.length,
    processed: [],
    startedAtTs,
    completedAtTs: null
  };

  await persistDreamLifecycle({
    input,
    actionId: createActionId(),
    actionType: 'dream_started',
    dreamStatus: 'started',
    event: startedEvent,
    callback: input.lifecycle?.onStarted
  });

  const processed = input.candidates.slice(0, batchSize);

  let appliedMemoryIds: string[] = [];

  try {
    await applyDreamDecisions({
      input,
      processed,
      dreamRunId,
      sessionId,
      nowTs: startedAtTs,
      createActionId,
      createMemoryId,
      appliedMemoryIds
    });
    const completedAtTs = now();
    const completedEvent: DreamLifecycleEvent = {
      ...startedEvent,
      processed,
      completedAtTs
    };

    await persistDreamLifecycle({
      input,
      actionId: createActionId(),
      actionType: 'dream_completed',
      dreamStatus: 'completed',
      event: completedEvent,
      callback: input.lifecycle?.onCompleted
    });
  } catch (error) {
    const failedAtTs = now();
    const failedEvent: DreamLifecycleEvent = {
      ...startedEvent,
      processed: appliedMemoryIds,
      completedAtTs: failedAtTs
    };

    await persistDreamLifecycle({
      input,
      actionId: createActionId(),
      actionType: 'dream_failed',
      dreamStatus: 'failed',
      event: failedEvent
    });

    throw error;
  }

  return {
    started: true,
    processed,
    cancelled: false
  };
}

async function applyDreamDecisions({
  input,
  processed,
  dreamRunId,
  sessionId,
  nowTs,
  createActionId,
  createMemoryId,
  appliedMemoryIds
}: {
  input: DreamBatchInput;
  processed: string[];
  dreamRunId: string;
  sessionId: string | null;
  nowTs: number;
  createActionId: () => string;
  createMemoryId: () => string;
  appliedMemoryIds: string[];
}): Promise<void> {
  const memoryStore = input.memoryStore;

  if (!memoryStore || processed.length === 0) {
    return;
  }

  const activeRecordsById = new Map(memoryStore.records.listActive().map((record) => [record.memoryId, record]));
  const structurallyHandledMemoryIds = mergeExactDuplicateRecords({
    memoryStore,
    processed,
    activeRecordsById,
    appliedMemoryIds,
    dreamRunId,
    sessionId,
    nowTs,
    createActionId
  });
  const equivalenceMergedMemoryIds = mergeEquivalentRecords({
    memoryStore,
    processed,
    excludedMemoryIds: structurallyHandledMemoryIds,
    activeRecordsById,
    appliedMemoryIds,
    dreamRunId,
    sessionId,
    nowTs,
    createActionId
  });
  const supersededMemoryIds = supersedeNearDuplicateRecords({
    memoryStore,
    processed,
    excludedMemoryIds: new Set([...structurallyHandledMemoryIds, ...equivalenceMergedMemoryIds]),
    activeRecordsById,
    appliedMemoryIds,
    dreamRunId,
    sessionId,
    nowTs,
    createActionId
  });
  const splitMemoryIds = splitCompoundRecords({
    memoryStore,
    processed,
    excludedMemoryIds: new Set([...structurallyHandledMemoryIds, ...equivalenceMergedMemoryIds, ...supersededMemoryIds]),
    activeRecordsById,
    appliedMemoryIds,
    dreamRunId,
    sessionId,
    nowTs,
    createActionId,
    createMemoryId
  });

  for (const memoryId of processed) {
    if (structurallyHandledMemoryIds.has(memoryId)
      || equivalenceMergedMemoryIds.has(memoryId)
      || supersededMemoryIds.has(memoryId)
      || splitMemoryIds.has(memoryId)) {
      continue;
    }

    const record = activeRecordsById.get(memoryId);

    if (!record) {
      continue;
    }

    const signals = computeEvolutionSignals({
      mentionCount: record.mentionCount,
      reuseCount: record.reuseCount,
      correctedCount: 0,
      contradictionCount: record.contradictionRisk >= 0.5 ? 1 : 0,
      lastUsedAtTs: record.lastUsedAtTs,
      nowTs
    });
    const decision = decideDreamEvolutionAction({
      isIdentityCritical: record.coreIdentityScore >= 0.8,
      staleness: signals.staleness,
      mentionStrength: signals.mentionStrength,
      reuseStrength: signals.reuseStrength,
      contradictionPressure: signals.contradictionPressure
    });

    if (!isDreamMutationDecisionType(decision.type)) {
      continue;
    }

    const mutation = buildDreamMutation(record, decision.type, decision.reason);

    if (!mutation) {
      continue;
    }

    const actionId = createActionId();

    memoryStore.transaction(() => {
      memoryStore.records.upsert({
        ...record,
        tier: mutation.nextTier,
        status: mutation.nextStatus
      });
      memoryStore.audit.append({
        auditId: `dream-audit:${actionId}`,
        sessionId: sessionId ?? 'dream',
        turnId: dreamRunId,
        auditType: mutation.auditType,
        memoryId: record.memoryId,
        detail: mutation.auditDetail,
        createdAtTs: nowTs
      });
      memoryStore.evolution.appendAction({
        actionId,
        actionType: mutation.actionType,
        memoryId: record.memoryId,
        sessionId,
        detailJson: JSON.stringify({
          dreamRunId,
          reason: decision.reason,
          fromTier: record.tier,
          toTier: mutation.nextTier,
          nextStatus: mutation.nextStatus
        }),
        createdAtTs: nowTs
      });
    });

    appliedMemoryIds.push(record.memoryId);
  }
}

async function persistDreamLifecycle({
  input,
  actionId,
  actionType,
  dreamStatus,
  event,
  callback
}: {
  input: DreamBatchInput;
  actionId: string;
  actionType: 'dream_started' | 'dream_failed' | 'dream_completed' | 'dream_cancelled';
  dreamStatus: 'started' | 'failed' | 'completed' | 'cancelled';
  event: DreamLifecycleEvent;
  callback?: (event: DreamLifecycleEvent) => void | Promise<void>;
}): Promise<void> {
  input.evolutionStore?.appendAction({
    actionId,
    actionType,
    memoryId: null,
    sessionId: event.sessionId,
    detailJson: JSON.stringify({
      dreamRunId: event.dreamRunId,
      batchSize: event.batchSize,
      candidateCount: event.candidateCount,
      processed: event.processed,
      startedAtTs: event.startedAtTs,
      completedAtTs: event.completedAtTs
    }),
    createdAtTs: event.completedAtTs ?? event.startedAtTs
  });
  input.evolutionStore?.appendDreamRun({
    dreamRunId: event.dreamRunId,
    status: dreamStatus,
    batchSize: event.batchSize,
    startedAtTs: event.startedAtTs,
    completedAtTs: event.completedAtTs
  });

  await callback?.(event);
}

function buildDreamMutation(
  record: MemoryRecordRow,
  actionType: 'memory_promoted' | 'memory_downgraded' | 'memory_pruned' | 'memory_conflicted',
  reason: string
): {
  actionType: 'memory_promoted' | 'memory_downgraded' | 'memory_conflicted' | 'memory_pruned';
  auditType: 'memory_promoted' | 'memory_downgraded' | 'memory_conflicted' | 'memory_pruned';
  nextTier: 'short' | 'middle' | 'long';
  nextStatus: string;
  auditDetail: MemoryAuditDetail;
} | null {
  const recordForDetail = { memoryId: record.memoryId };

  if (actionType === 'memory_promoted') {
    const nextTier = promoteTier(record.tier);

    if (nextTier === record.tier) {
      return null;
    }

    return {
      actionType: 'memory_promoted',
      auditType: 'memory_promoted',
      nextTier,
      nextStatus: 'active',
      auditDetail: {
        auditType: 'memory_promoted',
        ...recordForDetail,
        fromTier: record.tier,
        toTier: nextTier,
        reason
      }
    };
  }

  if (actionType === 'memory_downgraded') {
    const nextTier = downgradeTier(record.tier);

    if (nextTier === record.tier) {
      return null;
    }

    return {
      actionType: 'memory_downgraded',
      auditType: 'memory_downgraded',
      nextTier,
      nextStatus: 'active',
      auditDetail: {
        auditType: 'memory_downgraded',
        ...recordForDetail,
        fromTier: record.tier,
        toTier: nextTier,
        reason
      }
    };
  }

  if (actionType === 'memory_conflicted') {
    return {
      actionType: 'memory_conflicted',
      auditType: 'memory_conflicted',
      nextTier: record.tier,
      nextStatus: 'conflicted',
      auditDetail: {
        auditType: 'memory_conflicted',
        ...recordForDetail,
        tier: record.tier,
        reason
      }
    };
  }

  if (actionType === 'memory_pruned') {
    return {
      actionType: 'memory_pruned',
      auditType: 'memory_pruned',
      nextTier: record.tier,
      nextStatus: 'pruned',
      auditDetail: {
        auditType: 'memory_pruned',
        ...recordForDetail,
        tier: record.tier,
        reason
      }
    };
  }

  return null;
}

function isDreamMutationDecisionType(
  actionType: string
): actionType is 'memory_promoted' | 'memory_downgraded' | 'memory_pruned' | 'memory_conflicted' {
  return actionType === 'memory_promoted'
    || actionType === 'memory_downgraded'
    || actionType === 'memory_pruned'
    || actionType === 'memory_conflicted';
}

function mergeExactDuplicateRecords({
  memoryStore,
  processed,
  activeRecordsById,
  appliedMemoryIds,
  dreamRunId,
  sessionId,
  nowTs,
  createActionId
}: {
  memoryStore: Pick<MemoryStore, 'transaction' | 'records' | 'links' | 'audit' | 'evolution'>;
  processed: string[];
  activeRecordsById: Map<string, MemoryRecordRow>;
  appliedMemoryIds: string[];
  dreamRunId: string;
  sessionId: string | null;
  nowTs: number;
  createActionId: () => string;
}): Set<string> {
  const processedRecords = processed
    .map((memoryId) => activeRecordsById.get(memoryId))
    .filter((record): record is MemoryRecordRow => record !== undefined);
  const handledMemoryIds = new Set<string>();
  const handledMergeKeys = new Set<string>();

  for (const record of processedRecords) {
    const key = buildDreamMergeKey(record);

    if (!key || handledMergeKeys.has(key)) {
      continue;
    }

    const groupedRecords = [...activeRecordsById.values()].filter((candidate) => buildDreamMergeKey(candidate) === key);

    if (groupedRecords.length < 2) {
      continue;
    }

    handledMergeKeys.add(key);

    const canonicalRecord = chooseCanonicalDreamRecord(groupedRecords);
    let mergedCanonical = canonicalRecord;
    const canonicalWasProcessed = processed.includes(canonicalRecord.memoryId);

    handledMemoryIds.add(canonicalRecord.memoryId);

    for (const duplicateRecord of groupedRecords) {
      if (duplicateRecord.memoryId === canonicalRecord.memoryId) {
        continue;
      }

      const actionId = createActionId();
      const mergedRecord = mergeDreamRecords(mergedCanonical, duplicateRecord);
      const mergeDetail = createMemoryMergeDecisionDetail({
        mergedIntoMemoryId: canonicalRecord.memoryId,
        mergedIntoSummary: mergedRecord.summary,
        reason: 'dream merged exact duplicate memories',
        matchCategory: 'exact_duplicate_merge',
        sourceNormalizedContent: normalizeDreamContent(duplicateRecord.content),
        targetNormalizedContent: normalizeDreamContent(mergedCanonical.content),
        reasonCodes: ['exact_content_match']
      });

      memoryStore.transaction(() => {
        memoryStore.records.upsert(mergedRecord);
        memoryStore.records.upsert({
          ...duplicateRecord,
          status: 'merged'
        });
        memoryStore.links.append({
          linkId: `dream-link:${actionId}`,
          fromMemoryId: duplicateRecord.memoryId,
          toMemoryId: canonicalRecord.memoryId,
          linkType: 'merged_into',
          strength: 1,
          createdAtTs: nowTs
        });
        memoryStore.audit.append({
          auditId: `dream-audit:${actionId}`,
          sessionId: sessionId ?? 'dream',
          turnId: dreamRunId,
          auditType: 'memory_merged',
          memoryId: duplicateRecord.memoryId,
          detail: {
            auditType: 'memory_merged',
            memoryId: duplicateRecord.memoryId,
            ...mergeDetail
          },
          createdAtTs: nowTs
        });
        memoryStore.evolution.appendAction({
          actionId,
          actionType: 'memory_merged',
          memoryId: duplicateRecord.memoryId,
          sessionId,
          detailJson: JSON.stringify({
            dreamRunId,
            ...mergeDetail
          }),
          createdAtTs: nowTs
        });
      });

      mergedCanonical = mergedRecord;
      activeRecordsById.set(canonicalRecord.memoryId, mergedRecord);
      activeRecordsById.set(duplicateRecord.memoryId, {
        ...duplicateRecord,
        status: 'merged'
      });

      if (canonicalWasProcessed) {
        pushUnique(appliedMemoryIds, canonicalRecord.memoryId);
      }

      handledMemoryIds.add(duplicateRecord.memoryId);
      pushUnique(appliedMemoryIds, duplicateRecord.memoryId);
    }
  }

  return handledMemoryIds;
}

function mergeEquivalentRecords({
  memoryStore,
  processed,
  excludedMemoryIds,
  activeRecordsById,
  appliedMemoryIds,
  dreamRunId,
  sessionId,
  nowTs,
  createActionId
}: {
  memoryStore: Pick<MemoryStore, 'transaction' | 'records' | 'links' | 'audit' | 'evolution'>;
  processed: string[];
  excludedMemoryIds: Set<string>;
  activeRecordsById: Map<string, MemoryRecordRow>;
  appliedMemoryIds: string[];
  dreamRunId: string;
  sessionId: string | null;
  nowTs: number;
  createActionId: () => string;
}): Set<string> {
  const handledMemoryIds = new Set<string>();
  const laterStageExcludedMemoryIds = new Set<string>();

  for (const processedMemoryId of processed) {
    if (excludedMemoryIds.has(processedMemoryId) || handledMemoryIds.has(processedMemoryId)) {
      continue;
    }

    const processedRecord = activeRecordsById.get(processedMemoryId);

    if (!processedRecord || processedRecord.status !== 'active') {
      continue;
    }

    let matchDecision: DreamEquivalenceDecision = { decision: 'no_match' };

    for (const candidate of activeRecordsById.values()) {
      if (candidate.memoryId === processedRecord.memoryId
        || candidate.status !== 'active'
        || excludedMemoryIds.has(candidate.memoryId)
        || handledMemoryIds.has(candidate.memoryId)) {
        continue;
      }

      const decision = decideDreamEquivalenceAction(processedRecord, candidate);

      if (decision.decision === 'equivalent_merge' && isBetterDreamEquivalenceMatch(decision, matchDecision)) {
        matchDecision = decision;
      }
    }

    if (matchDecision.decision !== 'equivalent_merge') {
      continue;
    }

    const duplicateRecord = activeRecordsById.get(matchDecision.duplicateMemoryId);
    const canonicalRecord = activeRecordsById.get(matchDecision.canonicalMemoryId);

    if (!duplicateRecord || !canonicalRecord || duplicateRecord.status !== 'active' || canonicalRecord.status !== 'active') {
      continue;
    }

    const actionId = createActionId();
    const mergedRecord = mergeDreamRecords(canonicalRecord, duplicateRecord);
    const mergeDetail = createMemoryMergeDecisionDetail({
      mergedIntoMemoryId: canonicalRecord.memoryId,
      mergedIntoSummary: mergedRecord.summary,
      reason: 'dream merged equivalent near-duplicate memories',
      matchCategory: 'near_duplicate_merge',
      sourceNormalizedContent: matchDecision.sourceNormalizedContent,
      targetNormalizedContent: matchDecision.targetNormalizedContent,
      reasonCodes: matchDecision.reasonCodes
    });

    memoryStore.transaction(() => {
      memoryStore.records.upsert(mergedRecord);
      memoryStore.records.upsert({
        ...duplicateRecord,
        status: 'merged'
      });
      memoryStore.links.append({
        linkId: `dream-link:${actionId}`,
        fromMemoryId: duplicateRecord.memoryId,
        toMemoryId: canonicalRecord.memoryId,
        linkType: 'merged_into',
        strength: 1,
        createdAtTs: nowTs
      });
      memoryStore.audit.append({
        auditId: `dream-audit:${actionId}`,
        sessionId: sessionId ?? 'dream',
        turnId: dreamRunId,
        auditType: 'memory_merged',
        memoryId: duplicateRecord.memoryId,
        detail: {
          auditType: 'memory_merged',
          memoryId: duplicateRecord.memoryId,
          ...mergeDetail
        },
        createdAtTs: nowTs
      });
      memoryStore.evolution.appendAction({
        actionId,
        actionType: 'memory_merged',
        memoryId: duplicateRecord.memoryId,
        sessionId,
        detailJson: JSON.stringify({
          dreamRunId,
          ...mergeDetail
        }),
        createdAtTs: nowTs
      });
    });

    activeRecordsById.set(canonicalRecord.memoryId, mergedRecord);
    activeRecordsById.set(duplicateRecord.memoryId, {
      ...duplicateRecord,
      status: 'merged'
    });

    handledMemoryIds.add(duplicateRecord.memoryId);
    laterStageExcludedMemoryIds.add(duplicateRecord.memoryId);
    laterStageExcludedMemoryIds.add(canonicalRecord.memoryId);
    pushUnique(appliedMemoryIds, duplicateRecord.memoryId);

    if (processed.includes(canonicalRecord.memoryId)) {
      pushUnique(appliedMemoryIds, canonicalRecord.memoryId);
    }
  }

  return laterStageExcludedMemoryIds;
}

function supersedeNearDuplicateRecords({
  memoryStore,
  processed,
  excludedMemoryIds,
  activeRecordsById,
  appliedMemoryIds,
  dreamRunId,
  sessionId,
  nowTs,
  createActionId
}: {
  memoryStore: Pick<MemoryStore, 'transaction' | 'records' | 'links' | 'audit' | 'evolution'>;
  processed: string[];
  excludedMemoryIds: Set<string>;
  activeRecordsById: Map<string, MemoryRecordRow>;
  appliedMemoryIds: string[];
  dreamRunId: string;
  sessionId: string | null;
  nowTs: number;
  createActionId: () => string;
}): Set<string> {
  const handledMemoryIds = new Set<string>();

  for (const processedMemoryId of processed) {
    if (excludedMemoryIds.has(processedMemoryId) || handledMemoryIds.has(processedMemoryId)) {
      continue;
    }

    const processedRecord = activeRecordsById.get(processedMemoryId);

    if (!processedRecord || processedRecord.status !== 'active') {
      continue;
    }

    const richerRecord = [...activeRecordsById.values()].find((candidate) => {
      if (candidate.memoryId === processedRecord.memoryId
        || candidate.status !== 'active'
        || handledMemoryIds.has(candidate.memoryId)) {
        return false;
      }

      return canDreamSupersede({ olderRecord: processedRecord, richerRecord: candidate });
    });

    if (!richerRecord) {
      continue;
    }

    const actionId = createActionId();
    const supersededReason = 'dream superseded lower-fidelity near-duplicate memory';
    const mergedRicherRecord = mergeSupersededRecord(richerRecord, processedRecord);

    memoryStore.transaction(() => {
      memoryStore.records.upsert(mergedRicherRecord);
      memoryStore.records.upsert({
        ...processedRecord,
        status: 'superseded'
      });
      memoryStore.links.append({
        linkId: `dream-link:${actionId}`,
        fromMemoryId: processedRecord.memoryId,
        toMemoryId: richerRecord.memoryId,
        linkType: 'superseded_by',
        strength: 1,
        createdAtTs: nowTs
      });
      memoryStore.audit.append({
        auditId: `dream-audit:${actionId}`,
        sessionId: sessionId ?? 'dream',
        turnId: dreamRunId,
        auditType: 'memory_superseded',
        memoryId: processedRecord.memoryId,
        detail: {
          auditType: 'memory_superseded',
          memoryId: processedRecord.memoryId,
          supersededByMemoryId: richerRecord.memoryId,
          supersededBySummary: mergedRicherRecord.summary,
          reason: supersededReason
        },
        createdAtTs: nowTs
      });
      memoryStore.evolution.appendAction({
        actionId,
        actionType: 'memory_superseded',
        memoryId: processedRecord.memoryId,
        sessionId,
        detailJson: JSON.stringify({
          dreamRunId,
          supersededByMemoryId: richerRecord.memoryId,
          supersededBySummary: mergedRicherRecord.summary,
          reason: supersededReason
        }),
        createdAtTs: nowTs
      });
    });

    activeRecordsById.set(richerRecord.memoryId, mergedRicherRecord);
    activeRecordsById.set(processedRecord.memoryId, {
      ...processedRecord,
      status: 'superseded'
    });
    handledMemoryIds.add(processedRecord.memoryId);
    handledMemoryIds.add(richerRecord.memoryId);
    pushUnique(appliedMemoryIds, processedRecord.memoryId);

    if (processed.includes(richerRecord.memoryId)) {
      pushUnique(appliedMemoryIds, richerRecord.memoryId);
    }
  }

  return handledMemoryIds;
}

function splitCompoundRecords({
  memoryStore,
  processed,
  excludedMemoryIds,
  activeRecordsById,
  appliedMemoryIds,
  dreamRunId,
  sessionId,
  nowTs,
  createActionId,
  createMemoryId
}: {
  memoryStore: Pick<MemoryStore, 'transaction' | 'records' | 'links' | 'audit' | 'evolution'>;
  processed: string[];
  excludedMemoryIds: Set<string>;
  activeRecordsById: Map<string, MemoryRecordRow>;
  appliedMemoryIds: string[];
  dreamRunId: string;
  sessionId: string | null;
  nowTs: number;
  createActionId: () => string;
  createMemoryId: () => string;
}): Set<string> {
  const handledMemoryIds = new Set<string>();

  for (const processedMemoryId of processed) {
    if (excludedMemoryIds.has(processedMemoryId)) {
      continue;
    }

    const record = activeRecordsById.get(processedMemoryId);

    if (!record || record.status !== 'active' || record.coreIdentityScore >= 0.8) {
      continue;
    }

    const splitPlan = planDreamSplit(record);

    if (splitPlan.decision === 'keep_whole' || splitPlan.splitClauses.length === 0) {
      continue;
    }

    const actionId = createActionId();
    const splitReason = 'dream split compound memory into focused parts';
    const splitMemoryIds = splitPlan.splitClauses.map(() => createMemoryId());
    const splitDetail: MemorySplitDecisionDetail = createMemorySplitDecisionDetail({
      splitMemoryIds,
      splitClauses: splitPlan.splitClauses,
      retainedClauses: splitPlan.retainedClauses,
      decision: splitPlan.decision,
      reason: splitReason
    });
    const partialMentionDistribution = splitPlan.decision === 'split_partial'
      ? distributeDreamCount(record.mentionCount, splitPlan.splitClauses.length + 1)
      : null;
    const partialReuseDistribution = splitPlan.decision === 'split_partial'
      ? distributeDreamCount(record.reuseCount, splitPlan.splitClauses.length + 1)
      : null;
    const splitAllMentionDistribution = splitPlan.decision === 'split_all'
      ? distributeDreamCount(record.mentionCount, splitPlan.splitClauses.length)
      : null;
    const splitAllReuseDistribution = splitPlan.decision === 'split_all'
      ? distributeDreamCount(record.reuseCount, splitPlan.splitClauses.length)
      : null;
    const mentionCountsPerSplit = splitPlan.decision === 'split_partial'
      ? partialMentionDistribution?.slice(1) ?? []
      : splitAllMentionDistribution ?? [];
    const reuseCountsPerSplit = splitPlan.decision === 'split_partial'
      ? partialReuseDistribution?.slice(1) ?? []
      : splitAllReuseDistribution ?? [];
    const splitRecords = splitPlan.splitClauses.map((summary, index) => ({
      memoryId: splitMemoryIds[index]!,
      kind: record.kind,
      content: summary,
      summary,
      tier: 'short' as const,
      status: 'active',
      sourceType: record.sourceType,
      importanceScore: record.importanceScore,
      coreIdentityScore: record.coreIdentityScore,
      mentionCount: mentionCountsPerSplit[index] ?? 0,
      reuseCount: reuseCountsPerSplit[index] ?? 0,
      confidence: record.confidence,
      stabilityScore: record.stabilityScore,
      contradictionRisk: record.contradictionRisk,
      firstSeenAtTs: record.firstSeenAtTs,
      lastSeenAtTs: record.lastSeenAtTs,
      lastUsedAtTs: record.lastUsedAtTs,
      originEventId: record.originEventId
    }));
    const retainedContent = splitPlan.retainedClauses.join(' / ');
    const [retainedMentionCount = record.mentionCount] = splitPlan.decision === 'split_partial'
      ? partialMentionDistribution ?? []
      : [record.mentionCount];
    const [retainedReuseCount = record.reuseCount] = splitPlan.decision === 'split_partial'
      ? partialReuseDistribution ?? []
      : [record.reuseCount];
    const nextParentRecord = splitPlan.decision === 'split_partial'
      ? {
          ...record,
          content: retainedContent,
          summary: retainedContent,
          mentionCount: retainedMentionCount,
          reuseCount: retainedReuseCount,
          status: 'active' as const
        }
      : {
          ...record,
          status: 'split' as const
        };

    memoryStore.transaction(() => {
      memoryStore.records.upsert(nextParentRecord);

      for (const splitRecord of splitRecords) {
        memoryStore.records.upsert(splitRecord);
        memoryStore.links.append({
          linkId: `dream-link:${actionId}:${splitRecord.memoryId}`,
          fromMemoryId: splitRecord.memoryId,
          toMemoryId: record.memoryId,
          linkType: 'split_from',
          strength: 1,
          createdAtTs: nowTs
        });
      }

      memoryStore.audit.append({
        auditId: `dream-audit:${actionId}`,
        sessionId: sessionId ?? 'dream',
        turnId: dreamRunId,
        auditType: 'memory_split',
        memoryId: record.memoryId,
        detail: {
          auditType: 'memory_split',
          memoryId: record.memoryId,
          ...splitDetail
        },
        createdAtTs: nowTs
      });
      memoryStore.evolution.appendAction({
        actionId,
        actionType: 'memory_split',
        memoryId: record.memoryId,
        sessionId,
        detailJson: JSON.stringify({
          dreamRunId,
          ...splitDetail
        }),
        createdAtTs: nowTs
      });
    });

    activeRecordsById.set(record.memoryId, nextParentRecord);
    for (const splitRecord of splitRecords) {
      activeRecordsById.set(splitRecord.memoryId, splitRecord);
    }

    handledMemoryIds.add(record.memoryId);
    pushUnique(appliedMemoryIds, record.memoryId);
  }

  return handledMemoryIds;
}

function planDreamSplit(record: MemoryRecordRow): DreamSplitPlan {
  const summaryParts = splitDreamSummary(record.summary);

  if (summaryParts.length >= 2) {
    const summaryPlan = planDreamSummarySplit(summaryParts);

    if (summaryPlan.decision !== 'keep_whole'
      || !looksCompoundForDreamSplit(record.content)
      || summaryPlan.allowContentFallback === false) {
      return summaryPlan;
    }
  }

  if (!looksCompoundForDreamSplit(record.content)) {
    return {
      decision: 'keep_whole',
      splitClauses: [],
      retainedClauses: []
    };
  }

  const contentParts = deriveDreamSplitPartsFromContent(record.content);

  if (contentParts.length < 2) {
    return {
      decision: 'keep_whole',
      splitClauses: [],
      retainedClauses: []
    };
  }

  return {
    decision: 'split_all',
    splitClauses: contentParts,
    retainedClauses: []
  };
}

function normalizeDreamContent(content: string): string {
  return content
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9\s]/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
}

function buildDreamMergeKey(record: MemoryRecordRow): string {
  const normalizedContent = normalizeDreamContent(record.content);

  if (!normalizedContent) {
    return '';
  }

  return [record.kind, record.sourceType, normalizedContent].join('\u0000');
}

function canDreamSupersede({
  olderRecord,
  richerRecord
}: {
  olderRecord: MemoryRecordRow;
  richerRecord: MemoryRecordRow;
}): boolean {
  if (olderRecord.kind !== richerRecord.kind || olderRecord.sourceType !== richerRecord.sourceType) {
    return false;
  }

  if (olderRecord.coreIdentityScore >= 0.8 || richerRecord.coreIdentityScore >= 0.8) {
    return false;
  }

  const olderContent = normalizeDreamContent(olderRecord.content);
  const richerContent = normalizeDreamContent(richerRecord.content);

  if (!olderContent || !richerContent || olderContent === richerContent) {
    return false;
  }

  return richerContent.includes(olderContent)
    && richerContent.length > olderContent.length
    && isRicherSupersedingRecord(richerRecord, olderRecord);
}

function decideDreamEquivalenceAction(leftRecord: MemoryRecordRow, rightRecord: MemoryRecordRow): DreamEquivalenceDecision {
  if (leftRecord.kind !== rightRecord.kind || leftRecord.sourceType !== rightRecord.sourceType) {
    return { decision: 'no_match' };
  }

  if (isIdentityHeavyDreamEquivalenceRecord(leftRecord) || isIdentityHeavyDreamEquivalenceRecord(rightRecord)) {
    return { decision: 'no_match' };
  }

  const classification = classifyDreamNearDuplicatePair(leftRecord, rightRecord);

  if (classification.isNearDuplicate && classification.canonicalMemoryId) {
    if (classification.canonicalMemoryId === leftRecord.memoryId) {
      return {
        decision: 'equivalent_merge',
        duplicateMemoryId: rightRecord.memoryId,
        canonicalMemoryId: leftRecord.memoryId,
        sourceNormalizedContent: classification.targetNormalizedContent,
        targetNormalizedContent: classification.sourceNormalizedContent,
        reasonCodes: buildDreamNearDuplicateReasonCodes({
          sourceNormalizedContent: classification.targetNormalizedContent,
          targetNormalizedContent: classification.sourceNormalizedContent,
          reasonCodes: classification.reasonCodes
        }),
        overlapScore: classification.overlapScore,
        sharedTokenCount: classification.sharedTokenCount
      };
    }

    if (classification.canonicalMemoryId === rightRecord.memoryId) {
      return {
        decision: 'equivalent_merge',
        duplicateMemoryId: leftRecord.memoryId,
        canonicalMemoryId: rightRecord.memoryId,
        sourceNormalizedContent: classification.sourceNormalizedContent,
        targetNormalizedContent: classification.targetNormalizedContent,
        reasonCodes: buildDreamNearDuplicateReasonCodes({
          sourceNormalizedContent: classification.sourceNormalizedContent,
          targetNormalizedContent: classification.targetNormalizedContent,
          reasonCodes: classification.reasonCodes
        }),
        overlapScore: classification.overlapScore,
        sharedTokenCount: classification.sharedTokenCount
      };
    }
  }

  const factualEquivalence = classifyShortFactualDreamEquivalence(leftRecord, rightRecord);

  if (factualEquivalence) {
    const canonicalRecord = factualEquivalence.canonicalMemoryId === leftRecord.memoryId ? leftRecord : rightRecord;
    const duplicateRecord = canonicalRecord.memoryId === leftRecord.memoryId ? rightRecord : leftRecord;

    return {
      decision: 'equivalent_merge',
      duplicateMemoryId: duplicateRecord.memoryId,
      canonicalMemoryId: canonicalRecord.memoryId,
      sourceNormalizedContent: factualEquivalence.sourceNormalizedContent,
      targetNormalizedContent: factualEquivalence.targetNormalizedContent,
      reasonCodes: buildDreamNearDuplicateReasonCodes({
        sourceNormalizedContent: factualEquivalence.sourceNormalizedContent,
        targetNormalizedContent: factualEquivalence.targetNormalizedContent,
        reasonCodes: factualEquivalence.reasonCodes
      }),
      overlapScore: factualEquivalence.overlapScore,
      sharedTokenCount: factualEquivalence.sharedTokenCount
    };
  }

  return { decision: 'no_match' };
}

function isIdentityHeavyDreamEquivalenceRecord(record: MemoryRecordRow): boolean {
  return record.coreIdentityScore >= DREAM_IDENTITY_HEAVY_EQUIVALENCE_THRESHOLD;
}

function classifyShortFactualDreamEquivalence(
  leftRecord: MemoryRecordRow,
  rightRecord: MemoryRecordRow
): {
  canonicalMemoryId: string;
  sourceNormalizedContent: string;
  targetNormalizedContent: string;
  reasonCodes: string[];
  overlapScore: number;
  sharedTokenCount: number;
} | null {
  const leftNormalizedContent = normalizeShortFactualDreamContent(leftRecord.content);
  const rightNormalizedContent = normalizeShortFactualDreamContent(rightRecord.content);

  if (!leftNormalizedContent || !rightNormalizedContent || leftNormalizedContent !== rightNormalizedContent) {
    return null;
  }

  const leftTokens = leftNormalizedContent.split(' ').filter((token) => token.length > 0);
  const rightTokens = rightNormalizedContent.split(' ').filter((token) => token.length > 0);

  if (leftTokens.length === 0 || rightTokens.length === 0 || leftTokens.length > 3 || rightTokens.length > 3) {
    return null;
  }

  const canonicalRecord = chooseCanonicalDreamRecord([leftRecord, rightRecord]);
  const duplicateRecord = canonicalRecord.memoryId === leftRecord.memoryId ? rightRecord : leftRecord;

  return {
    canonicalMemoryId: canonicalRecord.memoryId,
    sourceNormalizedContent: duplicateRecord.memoryId === leftRecord.memoryId ? leftNormalizedContent : rightNormalizedContent,
    targetNormalizedContent: canonicalRecord.memoryId === leftRecord.memoryId ? leftNormalizedContent : rightNormalizedContent,
    reasonCodes: ['semantic_overlap', 'short_factual_equivalence'],
    overlapScore: 1,
    sharedTokenCount: new Set(leftTokens).size
  };
}

function normalizeShortFactualDreamContent(content: string): string {
  const normalizedContent = normalizeDreamContent(content)
    .replace(/\b(?:is\s+)?based in\b/g, 'located')
    .replace(/\blives in\b/g, 'located')
    .replace(/\blocated in\b/g, 'located');

  if (/\b(?:prefer|like|want|need|value|enjoy|avoid|dislike|hate)\b/.test(normalizedContent)) {
    return '';
  }

  return normalizedContent
    .replace(/^the user\s+/g, '')
    .replace(/^user\s+/g, '')
    .replace(/\bis\b/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
}

function isBetterDreamEquivalenceMatch(nextDecision: DreamEquivalenceDecision, currentDecision: DreamEquivalenceDecision): boolean {
  if (nextDecision.decision !== 'equivalent_merge') {
    return false;
  }

  if (currentDecision.decision !== 'equivalent_merge') {
    return true;
  }

  if (nextDecision.sharedTokenCount !== currentDecision.sharedTokenCount) {
    return nextDecision.sharedTokenCount > currentDecision.sharedTokenCount;
  }

  if (nextDecision.overlapScore !== currentDecision.overlapScore) {
    return nextDecision.overlapScore > currentDecision.overlapScore;
  }

  return nextDecision.targetNormalizedContent.length > currentDecision.targetNormalizedContent.length;
}

function buildDreamNearDuplicateReasonCodes({
  sourceNormalizedContent,
  targetNormalizedContent,
  reasonCodes
}: {
  sourceNormalizedContent: string;
  targetNormalizedContent: string;
  reasonCodes: string[];
}): string[] {
  const detailReasonCodes = [...reasonCodes];

  if (targetNormalizedContent.includes(sourceNormalizedContent)) {
    detailReasonCodes.push('target_contains_source');
  }

  if (sourceNormalizedContent.includes(targetNormalizedContent)) {
    detailReasonCodes.push('source_contains_target');
  }

  return detailReasonCodes.filter((reasonCode, index) => detailReasonCodes.indexOf(reasonCode) === index);
}

function looksCompoundForDreamSplit(content: string): boolean {
  const normalizedContent = normalizeDreamContent(content);

  return normalizedContent.includes(' and ')
    || /;\s*also\b/i.test(content);
}

function isRicherSupersedingRecord(candidate: MemoryRecordRow, baseline: MemoryRecordRow): boolean {
  return tierRank(candidate.tier) > tierRank(baseline.tier)
    || candidate.importanceScore > baseline.importanceScore
    || candidate.mentionCount > baseline.mentionCount
    || candidate.reuseCount > baseline.reuseCount
    || candidate.content.length > baseline.content.length;
}

function chooseCanonicalDreamRecord(records: MemoryRecordRow[]): MemoryRecordRow {
  return [...records].sort((left, right) => {
    const tierDifference = tierRank(right.tier) - tierRank(left.tier);

    if (tierDifference !== 0) {
      return tierDifference;
    }

    if (right.importanceScore !== left.importanceScore) {
      return right.importanceScore - left.importanceScore;
    }

    if (right.mentionCount !== left.mentionCount) {
      return right.mentionCount - left.mentionCount;
    }

    return left.memoryId.localeCompare(right.memoryId);
  })[0];
}

function mergeDreamRecords(canonicalRecord: MemoryRecordRow, duplicateRecord: MemoryRecordRow): MemoryRecordRow {
  return {
    ...canonicalRecord,
    summary: mergeDreamSummaries(canonicalRecord.summary, duplicateRecord.summary),
    tier: tierRank(canonicalRecord.tier) >= tierRank(duplicateRecord.tier) ? canonicalRecord.tier : duplicateRecord.tier,
    importanceScore: Math.max(canonicalRecord.importanceScore, duplicateRecord.importanceScore),
    coreIdentityScore: Math.max(canonicalRecord.coreIdentityScore, duplicateRecord.coreIdentityScore),
    mentionCount: canonicalRecord.mentionCount + duplicateRecord.mentionCount,
    reuseCount: canonicalRecord.reuseCount + duplicateRecord.reuseCount,
    confidence: Math.max(canonicalRecord.confidence, duplicateRecord.confidence),
    stabilityScore: Math.max(canonicalRecord.stabilityScore, duplicateRecord.stabilityScore),
    contradictionRisk: Math.max(canonicalRecord.contradictionRisk, duplicateRecord.contradictionRisk),
    firstSeenAtTs: Math.min(canonicalRecord.firstSeenAtTs, duplicateRecord.firstSeenAtTs),
    lastSeenAtTs: Math.max(canonicalRecord.lastSeenAtTs, duplicateRecord.lastSeenAtTs),
    lastUsedAtTs: maxNullableTimestamp(canonicalRecord.lastUsedAtTs, duplicateRecord.lastUsedAtTs)
  };
}

function mergeSupersededRecord(richerRecord: MemoryRecordRow, supersededRecord: MemoryRecordRow): MemoryRecordRow {
  return {
    ...richerRecord,
    summary: richerRecord.summary ?? supersededRecord.summary,
    tier: tierRank(richerRecord.tier) >= tierRank(supersededRecord.tier) ? richerRecord.tier : supersededRecord.tier,
    importanceScore: Math.max(richerRecord.importanceScore, supersededRecord.importanceScore),
    coreIdentityScore: Math.max(richerRecord.coreIdentityScore, supersededRecord.coreIdentityScore),
    mentionCount: richerRecord.mentionCount + supersededRecord.mentionCount,
    reuseCount: richerRecord.reuseCount + supersededRecord.reuseCount,
    confidence: Math.max(richerRecord.confidence, supersededRecord.confidence),
    stabilityScore: Math.max(richerRecord.stabilityScore, supersededRecord.stabilityScore),
    contradictionRisk: Math.max(richerRecord.contradictionRisk, supersededRecord.contradictionRisk),
    firstSeenAtTs: Math.min(richerRecord.firstSeenAtTs, supersededRecord.firstSeenAtTs),
    lastSeenAtTs: Math.max(richerRecord.lastSeenAtTs, supersededRecord.lastSeenAtTs),
    lastUsedAtTs: maxNullableTimestamp(richerRecord.lastUsedAtTs, supersededRecord.lastUsedAtTs)
  };
}

function mergeDreamSummaries(left: string | null, right: string | null): string | null {
  const parts = [left, right]
    .flatMap((summary) => splitDreamSummary(summary))
    .filter((part, index, values) => values.findIndex((candidate) => normalizeDreamContent(candidate) === normalizeDreamContent(part)) === index);

  return parts.length > 0 ? parts.join(' / ') : null;
}

function deriveDreamSplitParts(record: MemoryRecordRow): string[] {
  return planDreamSplit(record).splitClauses;
}

function planDreamSummarySplit(summaryParts: string[]): DreamSplitPlan {
  if (summaryParts.some(hasDependentDreamPronounContext)) {
    return {
      decision: 'keep_whole',
      splitClauses: [],
      retainedClauses: summaryParts,
      allowContentFallback: false
    };
  }

  const splitClauses = summaryParts.filter(isStandaloneDreamSplitClause);
  const retainedClauses = summaryParts.filter((part) => !isStandaloneDreamSplitClause(part));

  if (splitClauses.length === 0) {
    return {
      decision: 'keep_whole',
      splitClauses: [],
      retainedClauses: summaryParts,
      allowContentFallback: true
    };
  }

  if (retainedClauses.length === 0) {
    return {
      decision: 'split_all',
      splitClauses,
      retainedClauses: []
    };
  }

  return {
    decision: 'split_partial',
    splitClauses,
    retainedClauses
  };
}

function deriveDreamSplitPartsFromContent(content: string): string[] {
  const trimmedContent = content.trim().replace(/[.?!]+$/g, '');
  const repeatedVerbMatch = trimmedContent.match(/^(?:the user\s+)?(prefers|likes|wants|needs|values|enjoys)\s+(.+?);\s*also\s+\1\s+(.+)$/i);

  if (repeatedVerbMatch) {
    const repeatedVerb = capitalizeDreamVerb(repeatedVerbMatch[1]);
    const repeatedVerbParts = [repeatedVerbMatch[2], repeatedVerbMatch[3]]
      .map((part) => part.trim())
      .filter((part) => part.length > 0);

    if (shouldKeepWholeDreamContent(repeatedVerbParts)) {
      return [];
    }

    return repeatedVerbParts
      .map((part) => `${repeatedVerb} ${part}`)
      .filter((part, index, parts) => part.length > 0 && parts.indexOf(part) === index);
  }

  const preferenceMatch = trimmedContent.match(/^(?:the user\s+)?(prefers|likes|wants|needs|values|enjoys)\s+(.+?)\s+and\s+(.+)$/i);

  if (preferenceMatch) {
    const verb = capitalizeDreamVerb(preferenceMatch[1]);
    const candidateParts = splitCompoundPreferenceList(`${preferenceMatch[2]}, ${preferenceMatch[3]}`);

    if (shouldKeepWholeDreamContent(candidateParts)) {
      return [];
    }

    return candidateParts
      .map((part) => `${verb} ${part.trim()}`)
      .filter((part, index, parts) => part.length > 0 && parts.indexOf(part) === index);
  }

  return [];
}

function splitCompoundPreferenceList(preferences: string): string[] {
  return preferences
    .split(/\band\b|,/i)
    .map((part) => part.trim())
    .filter((part) => part.length > 0);
}

function shouldKeepWholeDreamContent(parts: string[]): boolean {
  return parts.some((part) => hasDependentDreamPronounContext(part));
}

function hasDependentDreamPronounContext(part: string): boolean {
  return /\b(it|its|they|them|their|theirs|this|that|these|those|he|him|his|she|her|hers)\b/i.test(part);
}

function isStandaloneDreamSplitClause(clause: string): boolean {
  return /^Prefers\b/.test(clause.trim());
}

function capitalizeDreamVerb(verb: string): string {
  return verb.slice(0, 1).toUpperCase() + verb.slice(1).toLowerCase();
}

function splitDreamSummary(summary: string | null): string[] {
  if (!summary) {
    return [];
  }

  return summary
    .split('/')
    .map((part) => part.trim())
    .filter((part) => part.length > 0);
}

function tierRank(tier: 'short' | 'middle' | 'long'): number {
  if (tier === 'long') {
    return 3;
  }

  if (tier === 'middle') {
    return 2;
  }

  return 1;
}

function maxNullableTimestamp(left: number | null, right: number | null): number | null {
  if (left === null) {
    return right;
  }

  if (right === null) {
    return left;
  }

  return Math.max(left, right);
}

function distributeDreamCount(total: number, bucketCount: number): number[] {
  if (bucketCount <= 0) {
    return [];
  }

  if (total <= 0) {
    return Array.from({ length: bucketCount }, () => 0);
  }

  const baseCount = Math.floor(total / bucketCount);
  let remainder = total % bucketCount;

  return Array.from({ length: bucketCount }, () => {
    const nextCount = baseCount + (remainder > 0 ? 1 : 0);

    if (remainder > 0) {
      remainder -= 1;
    }

    return nextCount;
  });
}

function pushUnique(values: string[], nextValue: string): void {
  if (!values.includes(nextValue)) {
    values.push(nextValue);
  }
}

function promoteTier(tier: 'short' | 'middle' | 'long'): 'short' | 'middle' | 'long' {
  if (tier === 'short') {
    return 'middle';
  }

  if (tier === 'middle') {
    return 'long';
  }

  return 'long';
}

function downgradeTier(tier: 'short' | 'middle' | 'long'): 'short' | 'middle' | 'long' {
  if (tier === 'long') {
    return 'middle';
  }

  if (tier === 'middle') {
    return 'short';
  }

  return 'short';
}
