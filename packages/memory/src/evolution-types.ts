export type EvolutionActionType =
  | 'candidate_created'
  | 'memory_promoted'
  | 'memory_downgraded'
  | 'memory_merged'
  | 'memory_split'
  | 'memory_conflicted'
  | 'memory_pruned'
  | 'dream_started'
  | 'dream_completed'
  | 'dream_cancelled';

export type DreamRunStatus = 'started' | 'completed' | 'failed' | 'cancelled';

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
