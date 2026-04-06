import { existsSync, mkdtempSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { createMemoryStore } from '@miumiu/memory';
import {
  createMemoryMergeDecisionDetail,
  createMemorySplitDecisionDetail
} from '@miumiu/memory/evolution-types';
import { describe, expect, expectTypeOf, it } from 'vitest';

import { buildRuntimeProfile } from '../src/runtimeProfile.js';
import { readRecentEvolutionHistory } from '../src/evolutionHistory.js';
import type { EvolutionHistoryRecord } from '../src/index.js';

describe('readRecentEvolutionHistory', () => {
  function createTempHomeDir(): string {
    return mkdtempSync(path.join(os.tmpdir(), 'miumiu-evolution-history-'));
  }

  function appendAction(homeDir: string, action: Parameters<ReturnType<typeof createMemoryStore>['evolution']['appendAction']>[0]): void {
    const store = createMemoryStore(buildRuntimeProfile(homeDir).sqlitePath);

    store.evolution.appendAction(action);
  }

  it('allows persisted unknown action strings in the public history record type', () => {
    const persistedUnknownRecord = {
      createdAtTs: 1,
      actionType: 'persisted_unknown_action',
      memoryId: null,
      rawDetailJson: '{"anything":true}',
      detail: {
        kind: 'unknown_detail',
        reason: 'unsupported_action'
      }
    } satisfies EvolutionHistoryRecord;

    expect(persistedUnknownRecord.actionType).toBe('persisted_unknown_action');
    expectTypeOf(persistedUnknownRecord.actionType).toMatchTypeOf<EvolutionHistoryRecord['actionType']>();
  });

  it('returns the latest 100 evolution actions as structured records in reverse chronological order', () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(buildRuntimeProfile(homeDir).sqlitePath);

    for (let index = 0; index < 105; index += 1) {
      store.evolution.appendAction({
        actionId: `evo-${index}`,
        actionType: 'candidate_created',
        memoryId: `mem-${index}`,
        sessionId: null,
        detailJson: JSON.stringify({
          sourceType: 'conversation',
          content: `Candidate ${index}`,
          reason: index % 2 === 0 ? 'foreground mention exceeded threshold' : undefined,
          signals: {
            mentionStrength: index / 100,
            reuseStrength: 0,
            correctionPressure: 0,
            contradictionPressure: 0,
            staleness: 0,
            instability: 0
          }
        }),
        createdAtTs: index
      });
    }

    const history: EvolutionHistoryRecord[] = readRecentEvolutionHistory(homeDir);

    expect(history).toHaveLength(100);
    expect(history[0]).toEqual({
      createdAtTs: 104,
      actionType: 'candidate_created',
      memoryId: 'mem-104',
      rawDetailJson: JSON.stringify({
        sourceType: 'conversation',
        content: 'Candidate 104',
        reason: 'foreground mention exceeded threshold',
        signals: {
          mentionStrength: 1.04,
          reuseStrength: 0,
          correctionPressure: 0,
          contradictionPressure: 0,
          staleness: 0,
          instability: 0
        }
      }),
      detail: {
        kind: 'candidate_created',
        sourceType: 'conversation',
        content: 'Candidate 104',
        reason: 'foreground mention exceeded threshold',
        signals: {
          mentionStrength: 1.04,
          reuseStrength: 0,
          correctionPressure: 0,
          contradictionPressure: 0,
          staleness: 0,
          instability: 0
        }
      }
    });
    expect(history[99]).toEqual({
      createdAtTs: 5,
      actionType: 'candidate_created',
      memoryId: 'mem-5',
      rawDetailJson: JSON.stringify({
        sourceType: 'conversation',
        content: 'Candidate 5',
        signals: {
          mentionStrength: 0.05,
          reuseStrength: 0,
          correctionPressure: 0,
          contradictionPressure: 0,
          staleness: 0,
          instability: 0
        }
      }),
      detail: {
        kind: 'candidate_created',
        sourceType: 'conversation',
        content: 'Candidate 5',
        signals: {
          mentionStrength: 0.05,
          reuseStrength: 0,
          correctionPressure: 0,
          contradictionPressure: 0,
          staleness: 0,
          instability: 0
        }
      }
    });
  });

  it('does not create runtime state when history is queried before any evolution data exists', () => {
    const homeDir = createTempHomeDir();
    const sqlitePath = buildRuntimeProfile(homeDir).sqlitePath;

    expect(readRecentEvolutionHistory(homeDir)).toEqual([]);
    expect(existsSync(sqlitePath)).toBe(false);
  });

  it('preserves null memory ids in structured history records', () => {
    const homeDir = createTempHomeDir();
    const detailJson = JSON.stringify({
      dreamRunId: 'dream-run-1',
      batchSize: 2,
      candidateCount: 2,
      processed: ['mem-1', 'mem-2'],
      startedAtTs: 190,
      completedAtTs: 200
    });

    appendAction(homeDir, {
      actionId: 'dream-1',
      actionType: 'dream_completed',
      memoryId: null,
      sessionId: null,
      detailJson,
      createdAtTs: 200
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 200,
        actionType: 'dream_completed',
        memoryId: null,
        rawDetailJson: detailJson,
        detail: {
          kind: 'dream_completed',
          dreamRunId: 'dream-run-1',
          batchSize: 2,
          candidateCount: 2,
          processed: ['mem-1', 'mem-2'],
          startedAtTs: 190,
          completedAtTs: 200
        }
      }
    ]);
  });

  it('parses real persisted candidate_created detail written by foreground capture', () => {
    const homeDir = createTempHomeDir();
    const detailJson = JSON.stringify({
      sourceType: 'conversation',
      content: 'The user prefers concise bullet-point updates.',
      reason: 'foreground mention exceeded threshold',
      signals: {
        mentionStrength: 0.9,
        reuseStrength: 0.2,
        correctionPressure: 0.1,
        contradictionPressure: 0,
        staleness: 0.05,
        instability: 0.15
      }
    });

    appendAction(homeDir, {
      actionId: 'candidate-real-shape',
      actionType: 'candidate_created',
      memoryId: 'mem-real-candidate',
      sessionId: null,
      detailJson,
      createdAtTs: 210
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 210,
        actionType: 'candidate_created',
        memoryId: 'mem-real-candidate',
        rawDetailJson: detailJson,
        detail: {
          kind: 'candidate_created',
          sourceType: 'conversation',
          content: 'The user prefers concise bullet-point updates.',
          reason: 'foreground mention exceeded threshold',
          signals: {
            mentionStrength: 0.9,
            reuseStrength: 0.2,
            correctionPressure: 0.1,
            contradictionPressure: 0,
            staleness: 0.05,
            instability: 0.15
          }
        }
      }
    ]);
  });

  it('parses real persisted foreground_failed detail', () => {
    const homeDir = createTempHomeDir();
    const detailJson = JSON.stringify({
      sourceType: 'conversation',
      content: 'The user prefers concise bullet-point updates.',
      message: 'failed to score candidate for evolution'
    });

    appendAction(homeDir, {
      actionId: 'foreground-failed-real-shape',
      actionType: 'foreground_failed',
      memoryId: 'mem-real-foreground-failure',
      sessionId: null,
      detailJson,
      createdAtTs: 220
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 220,
        actionType: 'foreground_failed',
        memoryId: 'mem-real-foreground-failure',
        rawDetailJson: detailJson,
        detail: {
          kind: 'foreground_failed',
          sourceType: 'conversation',
          content: 'The user prefers concise bullet-point updates.',
          message: 'failed to score candidate for evolution'
        }
      }
    ]);
  });

  it('parses dream_started lifecycle details with the live persisted fields', () => {
    const homeDir = createTempHomeDir();
    const detailJson = JSON.stringify({
      dreamRunId: 'dream-run-started',
      batchSize: 5,
      candidateCount: 3,
      processed: [],
      startedAtTs: 400,
      completedAtTs: null
    });

    appendAction(homeDir, {
      actionId: 'dream-started-real-shape',
      actionType: 'dream_started',
      memoryId: null,
      sessionId: 'daemon-dream',
      detailJson,
      createdAtTs: 400
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 400,
        actionType: 'dream_started',
        memoryId: null,
        rawDetailJson: detailJson,
        detail: {
          kind: 'dream_started',
          dreamRunId: 'dream-run-started',
          batchSize: 5,
          candidateCount: 3,
          processed: [],
          startedAtTs: 400,
          completedAtTs: null
        }
      }
    ]);
  });

  it('parses dream mutation details with live persisted fields', () => {
    const homeDir = createTempHomeDir();
    const detailJson = JSON.stringify({
      dreamRunId: 'dream-run-2',
      reason: 'dream confirmed durable usefulness',
      fromTier: 'short',
      toTier: 'middle',
      nextStatus: 'active'
    });

    appendAction(homeDir, {
      actionId: 'memory-promoted-real-shape',
      actionType: 'memory_promoted',
      memoryId: 'mem-promoted',
      sessionId: 'daemon-dream',
      detailJson,
      createdAtTs: 410
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 410,
        actionType: 'memory_promoted',
        memoryId: 'mem-promoted',
        rawDetailJson: detailJson,
        detail: {
          kind: 'memory_promoted',
          dreamRunId: 'dream-run-2',
          reason: 'dream confirmed durable usefulness',
          fromTier: 'short',
          toTier: 'middle',
          nextStatus: 'active'
        }
      }
    ]);
  });

  it('parses memory_superseded details with live persisted fields', () => {
    const homeDir = createTempHomeDir();
    const detailJson = JSON.stringify({
      dreamRunId: 'dream-run-3',
      supersededByMemoryId: 'mem-canonical',
      supersededBySummary: 'Canonical preference profile',
      reason: 'dream found a higher fidelity replacement'
    });

    appendAction(homeDir, {
      actionId: 'memory-superseded-real-shape',
      actionType: 'memory_superseded',
      memoryId: 'mem-old',
      sessionId: 'daemon-dream',
      detailJson,
      createdAtTs: 420
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 420,
        actionType: 'memory_superseded',
        memoryId: 'mem-old',
        rawDetailJson: detailJson,
        detail: {
          kind: 'memory_superseded',
          dreamRunId: 'dream-run-3',
          supersededByMemoryId: 'mem-canonical',
          supersededBySummary: 'Canonical preference profile',
          reason: 'dream found a higher fidelity replacement'
        }
      }
    ]);
  });

  it('preserves Phase 2 memory_merged detail fields as a typed history detail and keeps dreamRunId when present', () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(buildRuntimeProfile(homeDir).sqlitePath);
    const mergeDetail = createMemoryMergeDecisionDetail({
      mergedIntoMemoryId: 'mem-richer',
      mergedIntoSummary: 'Prefers concise bullet-point updates',
      reason: 'dream superseded lower-fidelity near-duplicate memory',
      matchCategory: 'near_duplicate_merge',
      sourceNormalizedContent: 'the user prefers concise updates',
      targetNormalizedContent: 'the user prefers concise updates in bullet points',
      reasonCodes: ['semantic_overlap', 'target_contains_source']
    });
    const detailJson = JSON.stringify({
      dreamRunId: 'dream-run-merge',
      ...mergeDetail
    });

    store.evolution.appendAction({
      actionId: 'memory-merged-1',
      actionType: 'memory_merged',
      memoryId: 'mem-older',
      sessionId: null,
      detailJson,
      createdAtTs: 225
    });

    const [historyRecord] = readRecentEvolutionHistory(homeDir);

    expect(historyRecord).toEqual({
      createdAtTs: 225,
      actionType: 'memory_merged',
      memoryId: 'mem-older',
      rawDetailJson: detailJson,
      detail: {
        kind: 'memory_merged',
        dreamRunId: 'dream-run-merge',
        ...mergeDetail
      }
    });

    if (historyRecord?.detail.kind !== 'memory_merged') {
      throw new Error('expected memory_merged detail');
    }

    expectTypeOf(historyRecord.detail.matchCategory).toEqualTypeOf<'near_duplicate_merge' | 'exact_duplicate_merge'>();
    expectTypeOf(historyRecord.detail.reasonCodes).toEqualTypeOf<string[]>();
  });

  it('preserves Phase 1 memory_split detail fields as a typed history detail and keeps dreamRunId when present', () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(buildRuntimeProfile(homeDir).sqlitePath);
    const splitDetail = createMemorySplitDecisionDetail({
      splitMemoryIds: ['mem-split-1', 'mem-split-2'],
      splitClauses: ['Prefers dark mode', 'Prefers bullet-point updates'],
      retainedClauses: ['Prefers concise summaries'],
      decision: 'split_partial',
      reason: 'dream split compound memory into focused parts'
    });
    const detailJson = JSON.stringify({
      dreamRunId: 'dream-run-split',
      ...splitDetail
    });

    store.evolution.appendAction({
      actionId: 'memory-split-1',
      actionType: 'memory_split',
      memoryId: 'mem-compound',
      sessionId: null,
      detailJson,
      createdAtTs: 226
    });

    const [historyRecord] = readRecentEvolutionHistory(homeDir);

    expect(historyRecord).toEqual({
      createdAtTs: 226,
      actionType: 'memory_split',
      memoryId: 'mem-compound',
      rawDetailJson: detailJson,
      detail: {
        kind: 'memory_split',
        dreamRunId: 'dream-run-split',
        ...splitDetail
      }
    });

    if (historyRecord?.detail.kind !== 'memory_split') {
      throw new Error('expected memory_split detail');
    }

    expectTypeOf(historyRecord.detail.decision).toEqualTypeOf<'keep_whole' | 'split_all' | 'split_partial'>();
    expectTypeOf(historyRecord.detail.splitClauses).toEqualTypeOf<string[]>();
    expectTypeOf(historyRecord.detail.retainedClauses).toEqualTypeOf<string[]>();
  });

  it('falls back to unknown_detail when memory_merged detail has empty reasonCodes', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'memory-merged-empty-reason-codes',
      actionType: 'memory_merged',
      memoryId: 'mem-bad-merge-reason-codes',
      sessionId: null,
      detailJson: JSON.stringify({
        mergedIntoMemoryId: 'mem-target',
        mergedIntoSummary: 'Target summary',
        reason: 'invalid persisted detail',
        matchCategory: 'near_duplicate_merge',
        sourceNormalizedContent: 'source content',
        targetNormalizedContent: 'target content',
        reasonCodes: []
      }),
      createdAtTs: 230
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 230,
        actionType: 'memory_merged',
        memoryId: 'mem-bad-merge-reason-codes',
        rawDetailJson: JSON.stringify({
          mergedIntoMemoryId: 'mem-target',
          mergedIntoSummary: 'Target summary',
          reason: 'invalid persisted detail',
          matchCategory: 'near_duplicate_merge',
          sourceNormalizedContent: 'source content',
          targetNormalizedContent: 'target content',
          reasonCodes: []
        }),
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when memory_merged detail has blank normalized content', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'memory-merged-blank-normalized-content',
      actionType: 'memory_merged',
      memoryId: 'mem-bad-merge-normalized-content',
      sessionId: null,
      detailJson: JSON.stringify({
        mergedIntoMemoryId: 'mem-target',
        mergedIntoSummary: 'Target summary',
        reason: 'invalid persisted detail',
        matchCategory: 'exact_duplicate_merge',
        sourceNormalizedContent: '   ',
        targetNormalizedContent: 'target content',
        reasonCodes: ['semantic_overlap']
      }),
      createdAtTs: 231
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 231,
        actionType: 'memory_merged',
        memoryId: 'mem-bad-merge-normalized-content',
        rawDetailJson: JSON.stringify({
          mergedIntoMemoryId: 'mem-target',
          mergedIntoSummary: 'Target summary',
          reason: 'invalid persisted detail',
          matchCategory: 'exact_duplicate_merge',
          sourceNormalizedContent: '   ',
          targetNormalizedContent: 'target content',
          reasonCodes: ['semantic_overlap']
        }),
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when memory_merged detail has an invalid matchCategory', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'memory-merged-invalid-match-category',
      actionType: 'memory_merged',
      memoryId: 'mem-bad-merge-match-category',
      sessionId: null,
      detailJson: JSON.stringify({
        mergedIntoMemoryId: 'mem-target',
        mergedIntoSummary: 'Target summary',
        reason: 'invalid persisted detail',
        matchCategory: 'overlap_guess',
        sourceNormalizedContent: 'source content',
        targetNormalizedContent: 'target content',
        reasonCodes: ['semantic_overlap']
      }),
      createdAtTs: 232
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 232,
        actionType: 'memory_merged',
        memoryId: 'mem-bad-merge-match-category',
        rawDetailJson: JSON.stringify({
          mergedIntoMemoryId: 'mem-target',
          mergedIntoSummary: 'Target summary',
          reason: 'invalid persisted detail',
          matchCategory: 'overlap_guess',
          sourceNormalizedContent: 'source content',
          targetNormalizedContent: 'target content',
          reasonCodes: ['semantic_overlap']
        }),
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when memory_split detail has mismatched split arrays', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'memory-split-mismatched-arrays',
      actionType: 'memory_split',
      memoryId: 'mem-bad-split-arrays',
      sessionId: null,
      detailJson: JSON.stringify({
        splitMemoryIds: ['mem-split-1'],
        splitClauses: ['Prefers dark mode', 'Prefers bullet-point updates'],
        retainedClauses: ['Prefers concise summaries'],
        decision: 'split_partial',
        reason: 'invalid persisted detail'
      }),
      createdAtTs: 233
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 233,
        actionType: 'memory_split',
        memoryId: 'mem-bad-split-arrays',
        rawDetailJson: JSON.stringify({
          splitMemoryIds: ['mem-split-1'],
          splitClauses: ['Prefers dark mode', 'Prefers bullet-point updates'],
          retainedClauses: ['Prefers concise summaries'],
          decision: 'split_partial',
          reason: 'invalid persisted detail'
        }),
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when memory_split detail has an invalid decision', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'memory-split-invalid-decision',
      actionType: 'memory_split',
      memoryId: 'mem-bad-split-decision',
      sessionId: null,
      detailJson: JSON.stringify({
        splitMemoryIds: ['mem-split-1'],
        splitClauses: ['Prefers dark mode'],
        retainedClauses: ['Prefers concise summaries'],
        decision: 'partial_split',
        reason: 'invalid persisted detail'
      }),
      createdAtTs: 234
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 234,
        actionType: 'memory_split',
        memoryId: 'mem-bad-split-decision',
        rawDetailJson: JSON.stringify({
          splitMemoryIds: ['mem-split-1'],
          splitClauses: ['Prefers dark mode'],
          retainedClauses: ['Prefers concise summaries'],
          decision: 'partial_split',
          reason: 'invalid persisted detail'
        }),
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail for unsupported actions', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'unsupported-1',
      actionType: 'not_supported' as never,
      memoryId: 'mem-unsupported',
      sessionId: null,
      detailJson: '{"anything":true}',
      createdAtTs: 250
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 250,
        actionType: 'not_supported',
        memoryId: 'mem-unsupported',
        rawDetailJson: '{"anything":true}',
        detail: {
          kind: 'unknown_detail',
          reason: 'unsupported_action'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when candidate_created detail is missing content', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'candidate-missing-content',
      actionType: 'candidate_created',
      memoryId: 'mem-bad-candidate',
      sessionId: null,
      detailJson: '{"sourceType":"conversation"}',
      createdAtTs: 275
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 275,
        actionType: 'candidate_created',
        memoryId: 'mem-bad-candidate',
        rawDetailJson: '{"sourceType":"conversation"}',
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when dream_completed detail has malformed lifecycle fields', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'dream-bad-lifecycle',
      actionType: 'dream_completed',
      memoryId: 'mem-bad-lifecycle',
      sessionId: null,
      detailJson: '{"dreamRunId":"dream-run-bad","batchSize":2,"candidateCount":"bad","processed":[],"startedAtTs":100,"completedAtTs":110}',
      createdAtTs: 290
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 290,
        actionType: 'dream_completed',
        memoryId: 'mem-bad-lifecycle',
        rawDetailJson: '{"dreamRunId":"dream-run-bad","batchSize":2,"candidateCount":"bad","processed":[],"startedAtTs":100,"completedAtTs":110}',
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when candidate_created detail parses to null', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'candidate-null-detail',
      actionType: 'candidate_created',
      memoryId: 'mem-null-detail',
      sessionId: null,
      detailJson: 'null',
      createdAtTs: 295
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 295,
        actionType: 'candidate_created',
        memoryId: 'mem-null-detail',
        rawDetailJson: 'null',
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when dream_completed detail parses to a primitive value', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'dream-primitive-detail',
      actionType: 'dream_completed',
      memoryId: 'mem-primitive-detail',
      sessionId: null,
      detailJson: '123',
      createdAtTs: 296
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 296,
        actionType: 'dream_completed',
        memoryId: 'mem-primitive-detail',
        rawDetailJson: '123',
        detail: {
          kind: 'unknown_detail',
          reason: 'unexpected_shape'
        }
      }
    ]);
  });

  it('falls back to unknown_detail when detailJson cannot be parsed', () => {
    const homeDir = createTempHomeDir();

    appendAction(homeDir, {
      actionId: 'candidate-bad-json',
      actionType: 'candidate_created',
      memoryId: 'mem-bad',
      sessionId: null,
      detailJson: '{"sourceType":',
      createdAtTs: 300
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      {
        createdAtTs: 300,
        actionType: 'candidate_created',
        memoryId: 'mem-bad',
        rawDetailJson: '{"sourceType":',
        detail: {
          kind: 'unknown_detail',
          reason: 'invalid_json'
        }
      }
    ]);
  });
});
