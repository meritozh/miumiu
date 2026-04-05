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
