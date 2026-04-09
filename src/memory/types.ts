export type MemoryTier = "short" | "middle" | "long";

export type MemoryStatus =
  | "active"
  | "merged"
  | "split"
  | "conflicted"
  | "pruned"
  | "superseded";

export type MemoryKind = "user";

export interface MemoryRecord {
  memoryId: string;
  kind: MemoryKind;
  content: string;
  summary: string | null;
  tier: MemoryTier;
  status: MemoryStatus;
  sourceType: string;
  importanceScore: number;
  coreIdentityScore: number;
  mentionCount: number;
  reuseCount: number;
  confidence: number;
  stabilityScore: number;
  contradictionRisk: number;
  firstSeenAtTs: number;
  lastSeenAtTs: number;
  lastUsedAtTs: number | null;
  originEventId: string | null;
}

export interface MemoryEvent {
  eventId: string;
  sessionId: string;
  taskId: string | null;
  agentId: string | null;
  eventType: string;
  sourceType: string;
  content: string;
  rawPayloadJson: string | null;
  createdAtTs: number;
  createdAtIso: string;
  eventDate: string;
  importanceHint: number | null;
  confidenceHint: number | null;
}

export interface MemoryLink {
  linkId: string;
  fromMemoryId: string;
  toMemoryId: string;
  linkType: "merged_into" | "superseded_by" | "split_from";
  strength: number;
  createdAtTs: number;
}

export interface MemoryUsage {
  usageId: string;
  memoryId: string;
  sessionId: string;
  taskId: string | null;
  usedInTurn: number;
  retrievalReason: string;
  outcome: string;
  createdAtTs: number;
}

export interface MemoryAudit {
  auditId: string;
  sessionId: string;
  turnId: string | null;
  auditType: string;
  memoryId: string | null;
  detailJson: string | null;
  createdAtTs: number;
}

export type EvolutionActionType =
  | "candidate_created"
  | "foreground_failed"
  | "memory_promoted"
  | "memory_downgraded"
  | "memory_merged"
  | "memory_superseded"
  | "memory_split"
  | "memory_conflicted"
  | "memory_pruned"
  | "dream_started"
  | "dream_failed"
  | "dream_completed"
  | "dream_cancelled";

export interface EvolutionAction {
  actionId: string;
  actionType: EvolutionActionType;
  memoryId: string | null;
  sessionId: string | null;
  detailJson: string;
  createdAtTs: number;
}

export interface DreamRun {
  dreamRunId: string;
  status: "started" | "completed" | "failed" | "cancelled";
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

export interface JudgeScores {
  importanceScore: number;
  coreIdentityScore: number;
  contradictionRisk: number;
  confidence: number;
}

export interface MemoryCandidate {
  content: string;
  summary: string | null;
  kind: MemoryKind;
  sourceType: string;
  metadata: Record<string, unknown>;
}
