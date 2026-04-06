import { existsSync } from 'node:fs';

import { createMemoryStore } from '@miumiu/memory';
import type {
  EvolutionActionType,
  EvolutionSignals,
  MemoryMergeMatchCategory,
  MemorySplitDecision
} from '@miumiu/memory/evolution-types';

import { buildRuntimeProfile } from './runtimeProfile.js';

export type EvolutionHistoryActionType = EvolutionActionType | (string & {});

export interface CandidateCreatedEvolutionHistoryDetail {
  kind: 'candidate_created';
  sourceType: string;
  content: string;
  reason?: string;
  signals?: EvolutionSignals;
}

export interface ForegroundFailedEvolutionHistoryDetail {
  kind: 'foreground_failed';
  sourceType: string;
  content: string;
  message: string;
}

export type DreamLifecycleEvolutionHistoryDetail = {
  kind: 'dream_started' | 'dream_completed' | 'dream_failed' | 'dream_cancelled';
  dreamRunId: string;
  batchSize: number;
  candidateCount: number;
  processed: string[];
  startedAtTs: number;
  completedAtTs: number | null;
};

export type DreamMutationEvolutionHistoryDetail = {
  kind: 'memory_promoted' | 'memory_downgraded' | 'memory_conflicted' | 'memory_pruned';
  dreamRunId: string;
  reason: string;
  fromTier?: string | null;
  toTier?: string | null;
  nextStatus?: string | null;
};

export interface MemorySupersededEvolutionHistoryDetail {
  kind: 'memory_superseded';
  dreamRunId: string;
  supersededByMemoryId: string;
  supersededBySummary: string | null;
  reason: string;
}

export interface MemoryMergedEvolutionHistoryDetail {
  kind: 'memory_merged';
  dreamRunId?: string;
  mergedIntoMemoryId: string;
  mergedIntoSummary: string | null;
  reason: string;
  matchCategory: MemoryMergeMatchCategory;
  sourceNormalizedContent: string;
  targetNormalizedContent: string;
  reasonCodes: string[];
}

export interface MemorySplitEvolutionHistoryDetail {
  kind: 'memory_split';
  dreamRunId?: string;
  splitMemoryIds: string[];
  splitClauses: string[];
  retainedClauses: string[];
  decision: MemorySplitDecision;
  reason: string;
}

export interface UnknownEvolutionHistoryDetail {
  kind: 'unknown_detail';
  reason: 'invalid_json' | 'unsupported_action' | 'unexpected_shape';
}

export type EvolutionHistoryDetail =
  | CandidateCreatedEvolutionHistoryDetail
  | ForegroundFailedEvolutionHistoryDetail
  | DreamLifecycleEvolutionHistoryDetail
  | DreamMutationEvolutionHistoryDetail
  | MemorySupersededEvolutionHistoryDetail
  | MemoryMergedEvolutionHistoryDetail
  | MemorySplitEvolutionHistoryDetail
  | UnknownEvolutionHistoryDetail;

export interface EvolutionHistoryRecord {
  createdAtTs: number;
  actionType: EvolutionHistoryActionType;
  memoryId: string | null;
  detail: EvolutionHistoryDetail;
  rawDetailJson: string;
}

export function readRecentEvolutionHistory(homeDir: string): EvolutionHistoryRecord[] {
  const sqlitePath = buildRuntimeProfile(homeDir).sqlitePath;

  if (!existsSync(sqlitePath)) {
    return [];
  }

  const store = createMemoryStore(sqlitePath);

  return store.evolution.listRecentActions(100).map((action) => ({
    createdAtTs: action.createdAtTs,
    actionType: action.actionType,
    memoryId: action.memoryId,
    detail: parseEvolutionHistoryDetail(action.actionType, action.detailJson),
    rawDetailJson: action.detailJson
  }));
}

function parseEvolutionHistoryDetail(actionType: EvolutionHistoryActionType, detailJson: string): EvolutionHistoryDetail {
  const parsedDetail = parseJsonValue(detailJson);

  if (!parsedDetail.ok) {
    return unknownDetail('invalid_json');
  }

  if (!isRecord(parsedDetail.value)) {
    return unknownDetail('unexpected_shape');
  }

  switch (actionType) {
    case 'candidate_created':
      return parseCandidateCreatedDetail(parsedDetail.value);
    case 'foreground_failed':
      return parseForegroundFailedDetail(parsedDetail.value);
    case 'dream_started':
      return parseDreamLifecycleDetail('dream_started', parsedDetail.value);
    case 'dream_completed':
      return parseDreamLifecycleDetail('dream_completed', parsedDetail.value);
    case 'dream_failed':
      return parseDreamLifecycleDetail('dream_failed', parsedDetail.value);
    case 'dream_cancelled':
      return parseDreamLifecycleDetail('dream_cancelled', parsedDetail.value);
    case 'memory_promoted':
      return parseDreamMutationDetail('memory_promoted', parsedDetail.value);
    case 'memory_downgraded':
      return parseDreamMutationDetail('memory_downgraded', parsedDetail.value);
    case 'memory_conflicted':
      return parseDreamMutationDetail('memory_conflicted', parsedDetail.value);
    case 'memory_pruned':
      return parseDreamMutationDetail('memory_pruned', parsedDetail.value);
    case 'memory_superseded':
      return parseMemorySupersededDetail(parsedDetail.value);
    case 'memory_merged':
      return parseMemoryMergedDetail(parsedDetail.value);
    case 'memory_split':
      return parseMemorySplitDetail(parsedDetail.value);
    default:
      return unknownDetail('unsupported_action');
  }
}

function parseCandidateCreatedDetail(value: Record<string, unknown>): EvolutionHistoryDetail {
  if (
    typeof value.sourceType !== 'string'
    || typeof value.content !== 'string'
    || !isOptionalString(value.reason)
    || !isOptionalEvolutionSignals(value.signals)
  ) {
    return unknownDetail('unexpected_shape');
  }

  return {
    kind: 'candidate_created',
    sourceType: value.sourceType,
    content: value.content,
    ...(value.reason === undefined ? {} : { reason: value.reason }),
    ...(value.signals === undefined ? {} : { signals: value.signals })
  };
}

function parseForegroundFailedDetail(value: Record<string, unknown>): EvolutionHistoryDetail {
  if (typeof value.sourceType !== 'string' || typeof value.content !== 'string' || typeof value.message !== 'string') {
    return unknownDetail('unexpected_shape');
  }

  return {
    kind: 'foreground_failed',
    sourceType: value.sourceType,
    content: value.content,
    message: value.message
  };
}

function parseDreamLifecycleDetail(
  kind: DreamLifecycleEvolutionHistoryDetail['kind'],
  value: Record<string, unknown>
): EvolutionHistoryDetail {
  if (
    typeof value.dreamRunId !== 'string'
    || !isFiniteNumber(value.batchSize)
    || !isFiniteNumber(value.candidateCount)
    || !isStringArray(value.processed)
    || !isFiniteNumber(value.startedAtTs)
    || !isNullableFiniteNumber(value.completedAtTs)
  ) {
    return unknownDetail('unexpected_shape');
  }

  return {
    kind,
    dreamRunId: value.dreamRunId,
    batchSize: value.batchSize,
    candidateCount: value.candidateCount,
    processed: value.processed,
    startedAtTs: value.startedAtTs,
    completedAtTs: value.completedAtTs
  };
}

function parseDreamMutationDetail(
  kind: DreamMutationEvolutionHistoryDetail['kind'],
  value: Record<string, unknown>
): EvolutionHistoryDetail {
  if (
    typeof value.dreamRunId !== 'string'
    || typeof value.reason !== 'string'
    || !isOptionalNullableString(value.fromTier)
    || !isOptionalNullableString(value.toTier)
    || !isOptionalNullableString(value.nextStatus)
  ) {
    return unknownDetail('unexpected_shape');
  }

  return {
    kind,
    dreamRunId: value.dreamRunId,
    reason: value.reason,
    ...(value.fromTier === undefined ? {} : { fromTier: value.fromTier }),
    ...(value.toTier === undefined ? {} : { toTier: value.toTier }),
    ...(value.nextStatus === undefined ? {} : { nextStatus: value.nextStatus })
  };
}

function parseMemorySupersededDetail(value: Record<string, unknown>): EvolutionHistoryDetail {
  if (
    typeof value.dreamRunId !== 'string'
    || typeof value.supersededByMemoryId !== 'string'
    || !isNullableString(value.supersededBySummary)
    || typeof value.reason !== 'string'
  ) {
    return unknownDetail('unexpected_shape');
  }

  return {
    kind: 'memory_superseded',
    dreamRunId: value.dreamRunId,
    supersededByMemoryId: value.supersededByMemoryId,
    supersededBySummary: value.supersededBySummary,
    reason: value.reason
  };
}

function parseMemoryMergedDetail(value: Record<string, unknown>): EvolutionHistoryDetail {
  if (!isMemoryMergedDetail(value)) {
    return unknownDetail('unexpected_shape');
  }

  return {
    kind: 'memory_merged',
    ...(typeof value.dreamRunId === 'string' ? { dreamRunId: value.dreamRunId } : {}),
    mergedIntoMemoryId: value.mergedIntoMemoryId,
    mergedIntoSummary: value.mergedIntoSummary,
    reason: value.reason,
    matchCategory: value.matchCategory,
    sourceNormalizedContent: value.sourceNormalizedContent,
    targetNormalizedContent: value.targetNormalizedContent,
    reasonCodes: value.reasonCodes
  };
}

function parseMemorySplitDetail(value: Record<string, unknown>): EvolutionHistoryDetail {
  if (!isMemorySplitDetail(value)) {
    return unknownDetail('unexpected_shape');
  }

  return {
    kind: 'memory_split',
    ...(typeof value.dreamRunId === 'string' ? { dreamRunId: value.dreamRunId } : {}),
    splitMemoryIds: value.splitMemoryIds,
    splitClauses: value.splitClauses,
    retainedClauses: value.retainedClauses,
    decision: value.decision,
    reason: value.reason
  };
}

function parseJsonValue(detailJson: string): { ok: true; value: unknown } | { ok: false } {
  try {
    return {
      ok: true,
      value: JSON.parse(detailJson) as unknown
    };
  } catch {
    return { ok: false };
  }
}

function unknownDetail(reason: UnknownEvolutionHistoryDetail['reason']): UnknownEvolutionHistoryDetail {
  return {
    kind: 'unknown_detail',
    reason
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isMemoryMergedDetail(value: Record<string, unknown>): value is Omit<MemoryMergedEvolutionHistoryDetail, 'kind'> {
  return isOptionalString(value.dreamRunId)
    && typeof value.mergedIntoMemoryId === 'string'
    && (typeof value.mergedIntoSummary === 'string' || value.mergedIntoSummary === null)
    && typeof value.reason === 'string'
    && isMemoryMergeMatchCategory(value.matchCategory)
    && isNonBlankString(value.sourceNormalizedContent)
    && isNonBlankString(value.targetNormalizedContent)
    && isNonBlankStringArray(value.reasonCodes);
}

function isMemorySplitDetail(value: Record<string, unknown>): value is Omit<MemorySplitEvolutionHistoryDetail, 'kind'> {
  return isOptionalString(value.dreamRunId)
    && isStringArray(value.splitMemoryIds)
    && isStringArray(value.splitClauses)
    && value.splitMemoryIds.length === value.splitClauses.length
    && isStringArray(value.retainedClauses)
    && isMemorySplitDecision(value.decision)
    && typeof value.reason === 'string';
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

function isNullableFiniteNumber(value: unknown): value is number | null {
  return value === null || isFiniteNumber(value);
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((entry) => typeof entry === 'string');
}

function isNonBlankString(value: unknown): value is string {
  return typeof value === 'string' && value.trim().length > 0;
}

function isNonBlankStringArray(value: unknown): value is string[] {
  return isStringArray(value) && value.length > 0 && value.every((entry) => entry.trim().length > 0);
}

function isOptionalString(value: unknown): value is string | undefined {
  return value === undefined || typeof value === 'string';
}

function isNullableString(value: unknown): value is string | null {
  return typeof value === 'string' || value === null;
}

function isOptionalNullableString(value: unknown): value is string | null | undefined {
  return value === undefined || value === null || typeof value === 'string';
}

function isOptionalEvolutionSignals(value: unknown): value is EvolutionSignals | undefined {
  return value === undefined || isEvolutionSignals(value);
}

function isEvolutionSignals(value: unknown): value is EvolutionSignals {
  return isRecord(value)
    && isFiniteNumber(value.mentionStrength)
    && isFiniteNumber(value.reuseStrength)
    && isFiniteNumber(value.correctionPressure)
    && isFiniteNumber(value.contradictionPressure)
    && isFiniteNumber(value.staleness)
    && isFiniteNumber(value.instability);
}

function isMemoryMergeMatchCategory(value: unknown): value is MemoryMergeMatchCategory {
  return value === 'near_duplicate_merge' || value === 'exact_duplicate_merge';
}

function isMemorySplitDecision(value: unknown): value is MemorySplitDecision {
  return value === 'keep_whole' || value === 'split_all' || value === 'split_partial';
}
