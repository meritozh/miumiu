export type EvolutionActionType =
  | 'candidate_created'
  | 'foreground_failed'
  | 'memory_promoted'
  | 'memory_downgraded'
  | 'memory_merged'
  | 'memory_superseded'
  | 'memory_split'
  | 'memory_conflicted'
  | 'memory_pruned'
  | 'dream_started'
  | 'dream_failed'
  | 'dream_completed'
  | 'dream_cancelled';

export type DreamRunStatus = 'started' | 'completed' | 'failed' | 'cancelled';

export type MemorySplitDecision = 'keep_whole' | 'split_all' | 'split_partial';

export type MemoryMergeMatchCategory = 'near_duplicate_merge' | 'exact_duplicate_merge';

export interface MemoryMergeDecisionDetail {
  mergedIntoMemoryId: string;
  mergedIntoSummary: string | null;
  reason: string;
  matchCategory: MemoryMergeMatchCategory;
  sourceNormalizedContent: string;
  targetNormalizedContent: string;
  reasonCodes: string[];
}

export function createMemoryMergeDecisionDetail(detail: MemoryMergeDecisionDetail): MemoryMergeDecisionDetail {
  if (detail.sourceNormalizedContent.trim().length === 0 || detail.targetNormalizedContent.trim().length === 0) {
    throw new Error('merge detail requires non-blank normalized content');
  }

  if (!Array.isArray(detail.reasonCodes) || detail.reasonCodes.length === 0) {
    throw new Error('merge detail requires at least one reason code');
  }

  if (detail.reasonCodes.some((reasonCode) => typeof reasonCode !== 'string' || reasonCode.trim().length === 0)) {
    throw new Error('merge detail reason codes must be non-blank');
  }

  return detail;
}

export interface MemorySplitDecisionDetail {
  splitMemoryIds: string[];
  splitClauses: string[];
  retainedClauses: string[];
  decision: MemorySplitDecision;
  reason: string;
}

export function createMemorySplitDecisionDetail(detail: MemorySplitDecisionDetail): MemorySplitDecisionDetail {
  if (detail.splitMemoryIds.length !== detail.splitClauses.length) {
    throw new Error('split detail requires aligned splitMemoryIds and splitClauses lengths');
  }

  return detail;
}

export interface MemoryEvolutionActionRecord {
  actionId: string;
  actionType: EvolutionActionType;
  memoryId: string | null;
  sessionId: string | null;
  detailJson: string;
  createdAtTs: number;
}

export interface MemoryDreamRunRecord {
  dreamRunId: string;
  status: DreamRunStatus;
  batchSize: number;
  startedAtTs: number;
  completedAtTs: number | null;
}

export interface EvolutionSignals {
  mentionStrength: number;
  reuseStrength: number;
  correctionPressure: number;
  contradictionPressure: number;
  staleness: number;
  instability: number;
}
