import { mkdtempSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

import type { MemoryAuditDetail } from '../src/audit.js';
import { runDreamBatch } from '../src/dream.js';
import { createMemoryMergeDecisionDetail, createMemorySplitDecisionDetail } from '../src/evolution-types.js';
import { classifyDreamNearDuplicatePair } from '../src/internal/dream-near-duplicate.js';
import { createMemoryStore } from '../src/store.js';

describe('runDreamBatch', () => {
  function createTempDbPath(): string {
    return path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-dream-')), 'memory.db');
  }

  function expectActionDetail(
    action: { detailJson: string | null } | undefined,
    expected: Record<string, unknown>
  ): void {
    expect(JSON.parse(action?.detailJson ?? '{}')).toEqual(expected);
  }

  function findActionByType<T extends { actionType: string }>(actions: T[], actionType: string): T | undefined {
    return actions.find((action) => action.actionType === actionType);
  }

  it('throws when split detail arrays are not aligned', () => {
    expect(() => createMemorySplitDecisionDetail({
      splitMemoryIds: ['mem-split-1'],
      splitClauses: ['Prefers dark mode', 'Prefers bullet-point updates'],
      retainedClauses: [],
      decision: 'split_all',
      reason: 'dream split compound memory into focused parts'
    })).toThrow('split detail requires aligned splitMemoryIds and splitClauses lengths');
  });

  it('throws when near-duplicate merge detail omits reason codes', () => {
    expect(() => createMemoryMergeDecisionDetail({
      mergedIntoMemoryId: 'mem-richer',
      mergedIntoSummary: 'Prefers concise bullet-point updates',
      reason: 'dream superseded lower-fidelity near-duplicate memory',
      matchCategory: 'near_duplicate_merge',
      sourceNormalizedContent: 'the user prefers concise updates',
      targetNormalizedContent: 'the user prefers concise updates in bullet points'
    } as Parameters<typeof createMemoryMergeDecisionDetail>[0])).toThrow(
      'merge detail requires at least one reason code'
    );
  });

  it('throws when merge detail normalized content is blank', () => {
    expect(() => createMemoryMergeDecisionDetail({
      mergedIntoMemoryId: 'mem-richer',
      mergedIntoSummary: 'Prefers concise bullet-point updates',
      reason: 'dream superseded lower-fidelity near-duplicate memory',
      matchCategory: 'near_duplicate_merge',
      sourceNormalizedContent: '   ',
      targetNormalizedContent: 'the user prefers concise updates in bullet points',
      reasonCodes: ['semantic_overlap']
    })).toThrow('merge detail requires non-blank normalized content');
  });

  it('throws when merge detail includes blank reason codes', () => {
    expect(() => createMemoryMergeDecisionDetail({
      mergedIntoMemoryId: 'mem-richer',
      mergedIntoSummary: 'Prefers concise bullet-point updates',
      reason: 'dream superseded lower-fidelity near-duplicate memory',
      matchCategory: 'near_duplicate_merge',
      sourceNormalizedContent: 'the user prefers concise updates',
      targetNormalizedContent: 'the user prefers concise updates in bullet points',
      reasonCodes: ['semantic_overlap', '   ']
    })).toThrow('merge detail reason codes must be non-blank');
  });

  it('records near-duplicate merge detail shape consistently', () => {
    const mergeDetail = createMemoryMergeDecisionDetail({
      mergedIntoMemoryId: 'mem-richer',
      mergedIntoSummary: 'Prefers concise bullet-point updates',
      reason: 'dream superseded lower-fidelity near-duplicate memory',
      matchCategory: 'near_duplicate_merge',
      sourceNormalizedContent: 'the user prefers concise updates',
      targetNormalizedContent: 'the user prefers concise updates in bullet points',
      reasonCodes: ['semantic_overlap', 'target_contains_source']
    });
    const auditDetail = {
      auditType: 'memory_merged',
      memoryId: 'mem-older',
      ...mergeDetail
    } satisfies MemoryAuditDetail;

    expect(auditDetail).toEqual({
      auditType: 'memory_merged',
      memoryId: 'mem-older',
      mergedIntoMemoryId: 'mem-richer',
      mergedIntoSummary: 'Prefers concise bullet-point updates',
      reason: 'dream superseded lower-fidelity near-duplicate memory',
      matchCategory: 'near_duplicate_merge',
      sourceNormalizedContent: 'the user prefers concise updates',
      targetNormalizedContent: 'the user prefers concise updates in bullet points',
      reasonCodes: ['semantic_overlap', 'target_contains_source']
    });
  });

  it('keeps near-duplicate helper out of the package-facing dream module surface', async () => {
    const dreamModule = await import('../src/dream.js');

    expect('classifyDreamNearDuplicatePair' in dreamModule).toBe(false);
  });

  it('canonical-merges reworded preference memories as near duplicates', () => {
    const match = classifyDreamNearDuplicatePair({
      memoryId: 'mem-brief',
      content: 'The user likes brief bullet-point status updates.',
      summary: 'Brief bullet updates',
      tier: 'short',
      importanceScore: 0.4,
      mentionCount: 1
    }, {
      memoryId: 'mem-rich',
      content: 'The user prefers concise bullet point updates during project check-ins.',
      summary: 'Concise bullet-point updates preference',
      tier: 'middle',
      importanceScore: 0.7,
      mentionCount: 2
    });

    expect(match).toEqual(expect.objectContaining({
      isNearDuplicate: true,
      canonicalMemoryId: 'mem-rich',
      reasonCodes: expect.arrayContaining(['semantic_overlap', 'preference_direction_aligned'])
    }));
    expect(match.overlapScore).toBeGreaterThanOrEqual(0.75);
    expect(match.sourceNormalizedContent).toContain('concise bulletpoint update');
    expect(match.targetNormalizedContent).toContain('concise bulletpoint update');
  });

  it('does not collapse stronger verbs into prefer-equivalent near duplicates', () => {
    for (const [verb, memoryId] of [
      ['needs', 'mem-needs'],
      ['values', 'mem-values'],
      ['enjoys', 'mem-enjoys']
    ] as const) {
      const match = classifyDreamNearDuplicatePair({
        memoryId,
        content: `The user ${verb} concise bullet-point status updates.`,
        summary: `${verb[0]?.toUpperCase() ?? ''}${verb.slice(1)} concise bullet updates`,
        tier: 'short',
        importanceScore: 0.4,
        mentionCount: 1
      }, {
        memoryId: 'mem-prefer',
        content: 'The user prefers concise bullet point updates during project check-ins.',
        summary: 'Concise bullet-point updates preference',
        tier: 'middle',
        importanceScore: 0.7,
        mentionCount: 2
      });

      expect(match.isNearDuplicate).toBe(false);
      expect(match.canonicalMemoryId).toBeNull();
      expect(match.sourceNormalizedContent).not.toContain('prefer');
    }
  });

  it('does not merge opposite preference direction despite token overlap', () => {
    const match = classifyDreamNearDuplicatePair({
      memoryId: 'mem-positive',
      content: 'The user prefers concise updates.',
      summary: 'Prefers concise updates',
      tier: 'short',
      importanceScore: 0.4,
      mentionCount: 1
    }, {
      memoryId: 'mem-negative',
      content: 'The user dislikes concise updates.',
      summary: 'Dislikes concise updates',
      tier: 'middle',
      importanceScore: 0.6,
      mentionCount: 2
    });

    expect(match.isNearDuplicate).toBe(false);
    expect(match.reasonCodes).toContain('preference_direction_conflict');
    expect(match.overlapScore).toBeGreaterThanOrEqual(0.66);
    expect(match.canonicalMemoryId).toBeNull();
  });

  it('canonical-merges equivalent short factual statements', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-fact-canonical',
      kind: 'user',
      content: 'The user is based in Seattle.',
      summary: 'Based in Seattle',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 45,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-fact-short',
      kind: 'user',
      content: 'The user lives in Seattle.',
      summary: 'Lives in Seattle',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.45,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.65,
      stabilityScore: 0.45,
      contradictionRisk: 0.05,
      firstSeenAtTs: 11,
      lastSeenAtTs: 21,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-fact-canonical', 'mem-fact-short'],
      dreamRunId: 'dream-short-factual-merge',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-fact-canonical',
        status: 'active',
        tier: 'middle',
        mentionCount: 3,
        reuseCount: 1,
        summary: 'Based in Seattle / Lives in Seattle'
      })
    ]);
    expect(store.audit.listForTurn('dream-short-factual-merge')).toEqual([
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-fact-short',
        detail: expect.objectContaining({
          mergedIntoMemoryId: 'mem-fact-canonical',
          matchCategory: 'near_duplicate_merge',
          reason: 'dream merged equivalent near-duplicate memories'
        })
      })
    ]);
    expect(store.evolution.listRecentActions(3)).toEqual([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-merged', actionType: 'memory_merged', memoryId: 'mem-fact-short' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
  });

  it('does not run near-duplicate merge on identity-heavy records', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-identity-left',
      kind: 'user',
      content: 'The user\'s legal name is Alice Example.',
      summary: 'Legal name Alice Example',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.9,
      coreIdentityScore: 0.75,
      mentionCount: 2,
      reuseCount: 0,
      confidence: 0.9,
      stabilityScore: 0.7,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-identity-right',
      kind: 'user',
      content: 'The user\'s full legal name is Alice Example.',
      summary: 'Full legal name Alice Example',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.92,
      coreIdentityScore: 0.75,
      mentionCount: 3,
      reuseCount: 0,
      confidence: 0.92,
      stabilityScore: 0.74,
      contradictionRisk: 0.1,
      firstSeenAtTs: 30,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-identity-left', 'mem-identity-right'],
      dreamRunId: 'dream-identity-heavy-no-merge',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-mutation-1', 'memory-mutation-2', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-identity-left', status: 'active' }),
      expect.objectContaining({ memoryId: 'mem-identity-right', status: 'active' })
    ]));
    expect(store.audit.listForTurn('dream-identity-heavy-no-merge')).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ auditType: 'memory_merged' })
    ]));
    expect(store.links.listForMemory('mem-identity-left')).toEqual([]);
    expect(store.links.listForMemory('mem-identity-right')).toEqual([]);
    expect(store.evolution.listRecentActions(4)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_merged' })
    ]));
  });

  it('processes a bounded batch when idle', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);
    const timestamps = [100, 101];
    const result = await runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-1', 'mem-2', 'mem-3'],
      dreamRunId: 'dream-1',
      sessionId: 'session-1',
      evolutionStore: store.evolution,
      now: () => timestamps.shift() ?? 101,
      createActionId: (() => {
        const actionIds = ['action-started', 'action-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(result).toEqual({
      started: true,
      processed: ['mem-1', 'mem-2'],
      cancelled: false
    });
    const recentActions = store.evolution.listRecentActions();

    expect(recentActions).toEqual([
      {
        actionId: 'action-completed',
        actionType: 'dream_completed',
        memoryId: null,
        sessionId: 'session-1',
        detailJson: expect.any(String),
        createdAtTs: 101
      },
      {
        actionId: 'action-started',
        actionType: 'dream_started',
        memoryId: null,
        sessionId: 'session-1',
        detailJson: expect.any(String),
        createdAtTs: 100
      }
    ]);
    expectActionDetail(recentActions[0], {
      dreamRunId: 'dream-1',
      batchSize: 2,
      candidateCount: 3,
      processed: ['mem-1', 'mem-2'],
      startedAtTs: 100,
      completedAtTs: 101
    });
    expectActionDetail(recentActions[1], {
      dreamRunId: 'dream-1',
      batchSize: 2,
      candidateCount: 3,
      processed: [],
      startedAtTs: 100,
      completedAtTs: null
    });
    expect(store.evolution.listRecentDreamRuns()).toEqual([
      {
        dreamRunId: 'dream-1',
        status: 'completed',
        batchSize: 2,
        startedAtTs: 100,
        completedAtTs: 101
      }
    ]);
  }, 15_000);

  it('processes no candidates when batchSize is invalid', async () => {
    const result = await runDreamBatch({
      isIdle: true,
      batchSize: -1,
      candidates: ['mem-1', 'mem-2', 'mem-3']
    });

    expect(result).toEqual({
      started: true,
      processed: [],
      cancelled: false
    });
  });

  it('does not start and returns a cancelled result when not idle', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);
    const result = await runDreamBatch({
      isIdle: false,
      batchSize: 2,
      candidates: ['mem-1', 'mem-2', 'mem-3'],
      dreamRunId: 'dream-cancelled',
      sessionId: 'session-2',
      evolutionStore: store.evolution,
      now: () => 200,
      createActionId: () => 'action-cancelled'
    });

    expect(result).toEqual({
      started: false,
      processed: [],
      cancelled: true
    });
    const recentActions = store.evolution.listRecentActions();

    expect(recentActions).toEqual([
      {
        actionId: 'action-cancelled',
        actionType: 'dream_cancelled',
        memoryId: null,
        sessionId: 'session-2',
        detailJson: expect.any(String),
        createdAtTs: 200
      }
    ]);
    expectActionDetail(recentActions[0], {
      dreamRunId: 'dream-cancelled',
      batchSize: 2,
      candidateCount: 3,
      processed: [],
      startedAtTs: 200,
      completedAtTs: 200
    });
    expect(store.evolution.listRecentDreamRuns()).toEqual([
      {
        dreamRunId: 'dream-cancelled',
        status: 'cancelled',
        batchSize: 2,
        startedAtTs: 200,
        completedAtTs: 200
      }
    ]);
  });

  it('promotes a durable candidate and records audit plus evolution history', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-promote',
      kind: 'user',
      content: 'I prefer dark mode.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.4,
      mentionCount: 2,
      reuseCount: 3,
      confidence: 0.7,
      stabilityScore: 0.5,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: 95,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-promote'],
      dreamRunId: 'dream-promote',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-promoted', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-promote',
        tier: 'middle',
        status: 'active'
      })
    ]);
    expect(store.audit.listForTurn('dream-promote')).toEqual([
      expect.objectContaining({
        auditType: 'memory_promoted',
        memoryId: 'mem-promote',
        detail: {
          auditType: 'memory_promoted',
          memoryId: 'mem-promote',
          fromTier: 'short',
          toTier: 'middle',
          reason: 'dream confirmed durable usefulness'
        }
      })
    ]);
    expect(store.evolution.listRecentActions(3)).toEqual([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-promoted', actionType: 'memory_promoted', memoryId: 'mem-promote' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
  });

  it('marks an identity-critical contradiction as conflicted during dream', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-conflict',
      kind: 'user',
      content: 'My legal name is Alice Example.',
      summary: null,
      tier: 'long',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.95,
      coreIdentityScore: 0.95,
      mentionCount: 4,
      reuseCount: 1,
      confidence: 0.9,
      stabilityScore: 0.8,
      contradictionRisk: 0.9,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: 90,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-conflict'],
      dreamRunId: 'dream-conflict',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-conflicted', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([]);
    expect(store.audit.listForTurn('dream-conflict')).toEqual([
      expect.objectContaining({
        auditType: 'memory_conflicted',
        memoryId: 'mem-conflict',
        detail: {
          auditType: 'memory_conflicted',
          memoryId: 'mem-conflict',
          tier: 'long',
          reason: 'identity-critical memory requires review'
        }
      })
    ]);
    expect(store.evolution.listRecentActions(3)).toEqual([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-conflicted', actionType: 'memory_conflicted', memoryId: 'mem-conflict' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
  });

  it('prunes stale weak memories during dream and leaves an audit trail', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-prune',
      kind: 'user',
      content: 'Temporary shipping preference from last year.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.2,
      coreIdentityScore: 0.1,
      mentionCount: 0,
      reuseCount: 0,
      confidence: 0.4,
      stabilityScore: 0.1,
      contradictionRisk: 0.1,
      firstSeenAtTs: 1,
      lastSeenAtTs: 5,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-prune'],
      dreamRunId: 'dream-prune',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [20_000, 20_001];

        return () => timestamps.shift() ?? 20_001;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-pruned', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([]);
    expect(store.audit.listForTurn('dream-prune')).toEqual([
      expect.objectContaining({
        auditType: 'memory_pruned',
        memoryId: 'mem-prune',
        detail: {
          auditType: 'memory_pruned',
          memoryId: 'mem-prune',
          tier: 'middle',
          reason: 'stale low-signal memory'
        }
      })
    ]);
    expect(store.evolution.listRecentActions(3)).toEqual([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-pruned', actionType: 'memory_pruned', memoryId: 'mem-prune' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
  });

  it('records a failed dream run when a mutation step throws after start', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-fail',
      kind: 'user',
      content: 'I should fail safely during dream mutation.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.4,
      mentionCount: 2,
      reuseCount: 3,
      confidence: 0.7,
      stabilityScore: 0.5,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: 95,
      originEventId: null
    });

    const originalAppendAudit = store.audit.append;
    store.audit.append = () => {
      throw new Error('audit persistence failed');
    };

    await expect(runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-fail'],
      dreamRunId: 'dream-failed',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-promoted', 'dream-failed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    })).rejects.toThrow('audit persistence failed');

    store.audit.append = originalAppendAudit;

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({ memoryId: 'mem-fail', tier: 'short', status: 'active' })
    ]);
    expect(store.audit.listForTurn('dream-failed')).toEqual([]);
    expect(store.evolution.listRecentActions(2)).toEqual([
      expect.objectContaining({ actionId: 'dream-failed', actionType: 'dream_failed', memoryId: null }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started', memoryId: null })
    ]);
    expect(store.evolution.listRecentDreamRuns()).toEqual([
      expect.objectContaining({
        dreamRunId: 'dream-failed',
        status: 'failed',
        batchSize: 1,
        startedAtTs: 100,
        completedAtTs: 101
      })
    ]);
  });

  it('records already-mutated memories in dream_failed detail so later ticks can skip them', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-success',
      kind: 'user',
      content: 'The first memory should mutate before failure.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.4,
      mentionCount: 2,
      reuseCount: 3,
      confidence: 0.7,
      stabilityScore: 0.5,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: 95,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-failing',
      kind: 'user',
      content: 'The second memory should fail after the first succeeds.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.4,
      mentionCount: 2,
      reuseCount: 3,
      confidence: 0.7,
      stabilityScore: 0.5,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: 95,
      originEventId: null
    });

    const originalAppendAudit = store.audit.append;
    let appendCount = 0;
    store.audit.append = (row) => {
      appendCount += 1;

      if (appendCount === 2) {
        throw new Error('audit persistence failed on second mutation');
      }

      originalAppendAudit(row);
    };

    await expect(runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-success', 'mem-failing'],
      dreamRunId: 'dream-partial-failed',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-promoted-1', 'memory-promoted-2', 'dream-failed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    })).rejects.toThrow('audit persistence failed on second mutation');

    store.audit.append = originalAppendAudit;

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({ memoryId: 'mem-failing', tier: 'short' }),
      expect.objectContaining({ memoryId: 'mem-success', tier: 'middle' })
    ]);
    const recentActions = store.evolution.listRecentActions(3);

    expect(recentActions).toEqual([
      expect.objectContaining({
        actionId: 'dream-failed',
        actionType: 'dream_failed',
        detailJson: expect.any(String)
      }),
      expect.objectContaining({ actionId: 'memory-promoted-1', actionType: 'memory_promoted', memoryId: 'mem-success' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
    expectActionDetail(findActionByType(recentActions, 'dream_failed'), {
      dreamRunId: 'dream-partial-failed',
      batchSize: 2,
      candidateCount: 2,
      processed: ['mem-success'],
      startedAtTs: 100,
      completedAtTs: 101
    });
  });

  it('merges exact duplicate candidates into one canonical record during dream', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-primary',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 40,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-duplicate',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Prefers bullet points',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.5,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 20,
      lastSeenAtTs: 35,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-primary', 'mem-duplicate'],
      dreamRunId: 'dream-merge',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-primary',
        tier: 'middle',
        status: 'active',
        summary: 'Concise updates preference / Prefers bullet points',
        mentionCount: 3,
        reuseCount: 1,
        firstSeenAtTs: 10,
        lastSeenAtTs: 35
      })
    ]);
    expect(store.audit.listForTurn('dream-merge')).toEqual([
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-duplicate',
        detail: expect.objectContaining({
          auditType: 'memory_merged',
          memoryId: 'mem-duplicate',
          mergedIntoMemoryId: 'mem-primary',
          reason: 'dream merged exact duplicate memories',
          mergedIntoSummary: 'Concise updates preference / Prefers bullet points'
        })
      })
    ]);
    expect(store.links.listForMemory('mem-duplicate')).toEqual([
      expect.objectContaining({
        fromMemoryId: 'mem-duplicate',
        toMemoryId: 'mem-primary',
        linkType: 'merged_into'
      })
    ]);
    expect(store.evolution.listRecentActions(3)).toEqual([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({
        actionId: 'memory-merged',
        actionType: 'memory_merged',
        memoryId: 'mem-duplicate'
      }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
    expect(JSON.parse(store.evolution.listRecentActions(3)[1]?.detailJson ?? '{}')).toMatchObject({
      dreamRunId: 'dream-merge',
      mergedIntoMemoryId: 'mem-primary',
      mergedIntoSummary: 'Concise updates preference / Prefers bullet points',
      reason: 'dream merged exact duplicate memories'
    });
  });

  it('records exact duplicate merge detail as exact_duplicate_merge', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-primary-exact',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 40,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-duplicate-exact',
      kind: 'user',
      content: '  The user prefers concise updates.  ',
      summary: 'Prefers bullet points',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.5,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 20,
      lastSeenAtTs: 35,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-primary-exact', 'mem-duplicate-exact'],
      dreamRunId: 'dream-merge-exact-detail',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged-exact', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.audit.listForTurn('dream-merge-exact-detail')).toEqual([
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-duplicate-exact',
        detail: {
          auditType: 'memory_merged',
          memoryId: 'mem-duplicate-exact',
          mergedIntoMemoryId: 'mem-primary-exact',
          mergedIntoSummary: 'Concise updates preference / Prefers bullet points',
          reason: 'dream merged exact duplicate memories',
          matchCategory: 'exact_duplicate_merge',
          sourceNormalizedContent: 'the user prefers concise updates',
          targetNormalizedContent: 'the user prefers concise updates',
          reasonCodes: ['exact_content_match']
        }
      })
    ]);
    expectActionDetail(findActionByType(store.evolution.listRecentActions(3), 'memory_merged'), {
      dreamRunId: 'dream-merge-exact-detail',
      mergedIntoMemoryId: 'mem-primary-exact',
      mergedIntoSummary: 'Concise updates preference / Prefers bullet points',
      reason: 'dream merged exact duplicate memories',
      matchCategory: 'exact_duplicate_merge',
      sourceNormalizedContent: 'the user prefers concise updates',
      targetNormalizedContent: 'the user prefers concise updates',
      reasonCodes: ['exact_content_match']
    });
  });

  it('rewrites canonical summary deterministically across multiple duplicate merges', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-primary',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 40,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-duplicate-1',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Prefers bullet points',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.5,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 20,
      lastSeenAtTs: 35,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-duplicate-2',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Keep responses short',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.4,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.55,
      stabilityScore: 0.35,
      contradictionRisk: 0.05,
      firstSeenAtTs: 25,
      lastSeenAtTs: 36,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 3,
      candidates: ['mem-primary', 'mem-duplicate-1', 'mem-duplicate-2'],
      dreamRunId: 'dream-merge-summary',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged-1', 'memory-merged-2', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-primary',
        summary: 'Concise updates preference / Prefers bullet points / Keep responses short',
        mentionCount: 4
      })
    ]);
  });

  it('collapses three equivalent records onto one canonical during the same dream run', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-equivalent-canonical',
      kind: 'user',
      content: 'The user prefers concise bullet point updates during project check-ins.',
      summary: 'Concise bullet-point updates during check-ins',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-equivalent-short-1',
      kind: 'user',
      content: 'The user likes brief bullet-point status updates.',
      summary: 'Brief bullet updates',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.4,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 11,
      lastSeenAtTs: 21,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-equivalent-short-2',
      kind: 'user',
      content: 'The user prefers concise bullet point updates.',
      summary: 'Prefers concise updates',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.45,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.65,
      stabilityScore: 0.45,
      contradictionRisk: 0.05,
      firstSeenAtTs: 12,
      lastSeenAtTs: 22,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 3,
      candidates: ['mem-equivalent-canonical', 'mem-equivalent-short-1', 'mem-equivalent-short-2'],
      dreamRunId: 'dream-equivalence-three-way',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged-1', 'memory-merged-2', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-equivalent-canonical',
        status: 'active',
        mentionCount: 4,
        reuseCount: 1,
        summary: 'Concise bullet-point updates during check-ins / Prefers concise updates / Brief bullet updates'
      })
    ]);
    expect(store.audit.listForTurn('dream-equivalence-three-way')).toEqual(expect.arrayContaining([
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-equivalent-short-1',
        detail: expect.objectContaining({
          mergedIntoMemoryId: 'mem-equivalent-canonical',
          matchCategory: 'near_duplicate_merge'
        })
      }),
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-equivalent-short-2',
        detail: expect.objectContaining({
          mergedIntoMemoryId: 'mem-equivalent-canonical',
          matchCategory: 'near_duplicate_merge'
        })
      })
    ]));
    expect(store.evolution.listRecentActions(4)).toEqual(expect.arrayContaining([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-merged-2', actionType: 'memory_merged', memoryId: 'mem-equivalent-short-1' }),
      expect.objectContaining({ actionId: 'memory-merged-1', actionType: 'memory_merged', memoryId: 'mem-equivalent-short-2' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]));
  });

  it('keeps an equivalence-updated canonical available as a later supersede target in the same run', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-equivalent-canonical',
      kind: 'user',
      content: 'The user prefers dark mode in editor themes.',
      summary: 'Prefers dark mode in editor themes',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.75,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 1,
      confidence: 0.82,
      stabilityScore: 0.62,
      contradictionRisk: 0.05,
      firstSeenAtTs: 30,
      lastSeenAtTs: 41,
      lastUsedAtTs: 46,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-equivalent-duplicate',
      kind: 'user',
      content: 'The user likes dark editor themes.',
      summary: 'Likes dark editor themes',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.45,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 11,
      lastSeenAtTs: 21,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-contained-short',
      kind: 'user',
      content: 'The user prefers dark mode.',
      summary: 'Dark mode baseline preference note',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.4,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.55,
      stabilityScore: 0.35,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 3,
      candidates: ['mem-equivalent-canonical', 'mem-equivalent-duplicate', 'mem-contained-short'],
      dreamRunId: 'dream-equivalence-then-supersede',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged', 'memory-superseded', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-equivalent-canonical',
        status: 'active',
        mentionCount: 5,
        reuseCount: 1,
        summary: 'Prefers dark mode in editor themes / Likes dark editor themes'
      })
    ]);
    expect(store.audit.listForTurn('dream-equivalence-then-supersede')).toEqual(expect.arrayContaining([
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-equivalent-duplicate',
        detail: expect.objectContaining({ mergedIntoMemoryId: 'mem-equivalent-canonical' })
      }),
      expect.objectContaining({
        auditType: 'memory_superseded',
        memoryId: 'mem-contained-short',
        detail: expect.objectContaining({
          supersededByMemoryId: 'mem-equivalent-canonical',
          supersededBySummary: 'Prefers dark mode in editor themes / Likes dark editor themes'
        })
      })
    ]));
    expect(store.evolution.listRecentActions(4)).toEqual(expect.arrayContaining([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-superseded', actionType: 'memory_superseded', memoryId: 'mem-contained-short' }),
      expect.objectContaining({ actionId: 'memory-merged', actionType: 'memory_merged', memoryId: 'mem-equivalent-duplicate' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]));
  });

  it('runs equivalence merge before containment supersede and split planning', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-equivalent-short',
      kind: 'user',
      content: 'The user likes brief bullet-point status updates.',
      summary: 'Brief bullet updates',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.4,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-equivalent-rich',
      kind: 'user',
      content: 'The user prefers concise bullet point updates and short summaries.',
      summary: 'Prefers concise bullet-point updates / Prefers short summaries',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 30,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-contained-short',
      kind: 'user',
      content: 'The user prefers dark mode.',
      summary: 'Prefers dark mode',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.45,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.55,
      stabilityScore: 0.35,
      contradictionRisk: 0.05,
      firstSeenAtTs: 11,
      lastSeenAtTs: 21,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-contained-rich',
      kind: 'user',
      content: 'The user prefers dark mode in editor themes.',
      summary: 'Prefers dark mode in editor themes',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.75,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 1,
      confidence: 0.82,
      stabilityScore: 0.62,
      contradictionRisk: 0.05,
      firstSeenAtTs: 31,
      lastSeenAtTs: 41,
      lastUsedAtTs: 46,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-split-independent',
      kind: 'user',
      content: 'The user prefers weekly digests and keyboard shortcuts.',
      summary: 'Prefers weekly digests / Prefers keyboard shortcuts',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.6,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.75,
      stabilityScore: 0.55,
      contradictionRisk: 0.05,
      firstSeenAtTs: 12,
      lastSeenAtTs: 42,
      lastUsedAtTs: 47,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 5,
      candidates: [
        'mem-equivalent-short',
        'mem-equivalent-rich',
        'mem-contained-short',
        'mem-contained-rich',
        'mem-split-independent'
      ],
      dreamRunId: 'dream-equivalence-ordering',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = [
          'dream-started',
          'memory-merged-equivalent',
          'memory-merged-contained',
          'memory-split',
          'dream-completed'
        ];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = [
          'mem-split-a-1',
          'mem-split-a-2',
          'mem-split-b-1',
          'mem-split-b-2',
          'mem-split-c-1',
          'mem-split-c-2'
        ];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({
        memoryId: 'mem-equivalent-rich',
        status: 'active',
        summary: 'Prefers concise bullet-point updates / Prefers short summaries / Brief bullet updates',
        mentionCount: 3,
        reuseCount: 1
      }),
      expect.objectContaining({
        memoryId: 'mem-contained-rich',
        status: 'active',
        summary: 'Prefers dark mode in editor themes / Prefers dark mode',
        mentionCount: 4,
        reuseCount: 1
      }),
      expect.objectContaining({
        memoryId: 'mem-split-a-1',
        content: 'Prefers weekly digests',
        status: 'active'
      }),
      expect.objectContaining({
        memoryId: 'mem-split-a-2',
        content: 'Prefers keyboard shortcuts',
        status: 'active'
      })
    ]));
    expect(store.records.listActive()).toHaveLength(4);
    expect(store.audit.listForTurn('dream-equivalence-ordering')).toEqual(expect.arrayContaining([
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-equivalent-short',
        detail: expect.objectContaining({
          auditType: 'memory_merged',
          memoryId: 'mem-equivalent-short',
          mergedIntoMemoryId: 'mem-equivalent-rich',
          matchCategory: 'near_duplicate_merge'
        })
      }),
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-contained-short',
        detail: expect.objectContaining({
          auditType: 'memory_merged',
          memoryId: 'mem-contained-short',
          mergedIntoMemoryId: 'mem-contained-rich',
          matchCategory: 'near_duplicate_merge'
        })
      }),
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-split-independent',
        detail: expect.objectContaining({
          splitMemoryIds: ['mem-split-a-1', 'mem-split-a-2'],
          decision: 'split_all'
        })
      })
    ]));
    expect(store.audit.listForTurn('dream-equivalence-ordering')).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ auditType: 'memory_superseded' }),
      expect.objectContaining({ auditType: 'memory_split', memoryId: 'mem-equivalent-rich' }),
      expect.objectContaining({ auditType: 'memory_split', memoryId: 'mem-contained-rich' })
    ]));
    expect(store.evolution.listRecentActions(6)).toEqual(expect.arrayContaining([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-split', actionType: 'memory_split', memoryId: 'mem-split-independent' }),
      expect.objectContaining({ actionId: 'memory-merged-contained', actionType: 'memory_merged', memoryId: 'mem-contained-short' }),
      expect.objectContaining({ actionId: 'memory-merged-equivalent', actionType: 'memory_merged', memoryId: 'mem-equivalent-short' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]));
    expect(store.evolution.listRecentActions(6)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_superseded' }),
      expect.objectContaining({ actionType: 'memory_split', memoryId: 'mem-equivalent-rich' }),
      expect.objectContaining({ actionType: 'memory_split', memoryId: 'mem-contained-rich' })
    ]));
  });

  it('supersedes a weaker near-duplicate with a richer canonical record during dream', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-older',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.45,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.55,
      stabilityScore: 0.3,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-richer',
      kind: 'user',
      content: 'The user prefers concise updates in bullet points.',
      summary: 'Prefers concise bullet-point updates',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 30,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-older', 'mem-richer'],
      dreamRunId: 'dream-supersede',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-superseded', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-richer',
        status: 'active',
        summary: 'Prefers concise bullet-point updates',
        mentionCount: 4,
        reuseCount: 1,
        firstSeenAtTs: 10,
        lastSeenAtTs: 40
      })
    ]);
    expect(store.audit.listForTurn('dream-supersede')).toEqual([
      expect.objectContaining({
        auditType: 'memory_superseded',
        memoryId: 'mem-older',
        detail: {
          auditType: 'memory_superseded',
          memoryId: 'mem-older',
          supersededByMemoryId: 'mem-richer',
          supersededBySummary: 'Prefers concise bullet-point updates',
          reason: 'dream superseded lower-fidelity near-duplicate memory'
        }
      })
    ]);
    expect(store.links.listForMemory('mem-older')).toEqual([
      expect.objectContaining({
        fromMemoryId: 'mem-older',
        toMemoryId: 'mem-richer',
        linkType: 'superseded_by'
      })
    ]);
    expect(store.evolution.listRecentActions(3)).toEqual([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-superseded', actionType: 'memory_superseded', memoryId: 'mem-older' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
  });

  it('does not supersede identity-critical near-duplicates silently', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-id-older',
      kind: 'user',
      content: 'My legal name is Alice Example.',
      summary: 'Legal name Alice Example',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.9,
      coreIdentityScore: 0.95,
      mentionCount: 2,
      reuseCount: 0,
      confidence: 0.9,
      stabilityScore: 0.7,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 20,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-id-newer',
      kind: 'user',
      content: 'My legal name is Alice Example from Seattle.',
      summary: 'Legal name Alice Example in Seattle',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.92,
      coreIdentityScore: 0.95,
      mentionCount: 3,
      reuseCount: 1,
      confidence: 0.92,
      stabilityScore: 0.75,
      contradictionRisk: 0.1,
      firstSeenAtTs: 30,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-id-older', 'mem-id-newer'],
      dreamRunId: 'dream-no-supersede',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-mutation-1', 'memory-mutation-2', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-id-older', status: 'active' }),
      expect.objectContaining({ memoryId: 'mem-id-newer', status: 'active' })
    ]));
    expect(store.audit.listForTurn('dream-no-supersede')).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ auditType: 'memory_superseded' })
    ]));
    expect(store.evolution.listRecentActions(4)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_superseded' })
    ]));
  });

  it('keeps merge and supersede behavior working before split planning runs', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-merge-primary',
      kind: 'user',
      content: 'The user prefers dark mode and bullet-point updates.',
      summary: 'Prefers dark mode',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 45,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-merge-duplicate',
      kind: 'user',
      content: 'The user prefers dark mode and bullet-point updates.',
      summary: 'Prefers bullet-point updates',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.5,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 20,
      lastSeenAtTs: 35,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-supersede-older',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.45,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.55,
      stabilityScore: 0.3,
      contradictionRisk: 0.05,
      firstSeenAtTs: 11,
      lastSeenAtTs: 21,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-supersede-richer',
      kind: 'user',
      content: 'The user prefers concise updates in bullet points.',
      summary: 'Prefers concise bullet-point updates',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.8,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 1,
      confidence: 0.85,
      stabilityScore: 0.65,
      contradictionRisk: 0.05,
      firstSeenAtTs: 31,
      lastSeenAtTs: 41,
      lastUsedAtTs: 46,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-split-independent',
      kind: 'user',
      content: 'The user prefers weekly digests and keyboard shortcuts.',
      summary: 'Prefers weekly digests / Prefers keyboard shortcuts',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.6,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.75,
      stabilityScore: 0.55,
      contradictionRisk: 0.05,
      firstSeenAtTs: 12,
      lastSeenAtTs: 42,
      lastUsedAtTs: 47,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 5,
      candidates: [
        'mem-merge-primary',
        'mem-merge-duplicate',
        'mem-supersede-older',
        'mem-supersede-richer',
        'mem-split-independent'
      ],
      dreamRunId: 'dream-whole-batch-compat',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = [
          'dream-started',
          'memory-merged',
          'memory-superseded-older',
          'memory-split',
          'dream-completed'
        ];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-split-independent-1', 'mem-split-independent-2'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({
        memoryId: 'mem-merge-primary',
        status: 'active',
        summary: 'Prefers dark mode / Prefers bullet-point updates',
        mentionCount: 3,
        reuseCount: 1
      }),
      expect.objectContaining({
        memoryId: 'mem-supersede-richer',
        status: 'active',
        summary: 'Prefers concise bullet-point updates',
        mentionCount: 4,
        reuseCount: 1
      }),
      expect.objectContaining({
        memoryId: 'mem-split-independent-1',
        content: 'Prefers weekly digests',
        summary: 'Prefers weekly digests',
        status: 'active'
      }),
      expect.objectContaining({
        memoryId: 'mem-split-independent-2',
        content: 'Prefers keyboard shortcuts',
        summary: 'Prefers keyboard shortcuts',
        status: 'active'
      })
    ]));
    expect(store.records.listActive()).toHaveLength(4);
    expect(store.audit.listForTurn('dream-whole-batch-compat')).toEqual(expect.arrayContaining([
      expect.objectContaining({
        auditType: 'memory_merged',
        memoryId: 'mem-merge-duplicate',
        detail: expect.objectContaining({
          mergedIntoMemoryId: 'mem-merge-primary'
        })
      }),
      expect.objectContaining({
        auditType: 'memory_superseded',
        memoryId: 'mem-supersede-older',
        detail: expect.objectContaining({
          supersededByMemoryId: 'mem-supersede-richer'
        })
      }),
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-split-independent',
        detail: expect.objectContaining({
          splitMemoryIds: ['mem-split-independent-1', 'mem-split-independent-2'],
          decision: 'split_all'
        })
      })
    ]));
    const recentActions = store.evolution.listRecentActions(6);

    expect(recentActions).toEqual(expect.arrayContaining([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-split', actionType: 'memory_split', memoryId: 'mem-split-independent' }),
      expect.objectContaining({ actionId: 'memory-superseded-older', actionType: 'memory_superseded', memoryId: 'mem-supersede-older' }),
      expect.objectContaining({ actionId: 'memory-merged', actionType: 'memory_merged', memoryId: 'mem-merge-duplicate' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]));
    expect(recentActions).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_split', memoryId: 'mem-merge-primary' }),
      expect.objectContaining({ actionType: 'memory_split', memoryId: 'mem-supersede-richer' })
    ]));
  });

  it('splits a compound non-identity memory into focused child records during dream', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-compound',
      kind: 'user',
      content: 'The user prefers dark mode and bullet-point updates.',
      summary: 'Prefers dark mode / Prefers bullet-point updates',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-compound'],
      dreamRunId: 'dream-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-split-1', 'mem-split-2'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({
        memoryId: 'mem-split-1',
        content: 'Prefers dark mode',
        summary: 'Prefers dark mode',
        status: 'active',
        tier: 'short',
        mentionCount: 1,
        reuseCount: 1
      }),
      expect.objectContaining({
        memoryId: 'mem-split-2',
        content: 'Prefers bullet-point updates',
        summary: 'Prefers bullet-point updates',
        status: 'active',
        tier: 'short',
        mentionCount: 1,
        reuseCount: 1
      })
    ]));
    expect(store.audit.listForTurn('dream-split')).toEqual([
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-compound',
        detail: {
          auditType: 'memory_split',
          memoryId: 'mem-compound',
          splitMemoryIds: ['mem-split-1', 'mem-split-2'],
          splitClauses: ['Prefers dark mode', 'Prefers bullet-point updates'],
          retainedClauses: [],
          decision: 'split_all',
          reason: 'dream split compound memory into focused parts'
        }
      })
    ]);
    expect(store.links.listForMemory('mem-split-1')).toEqual([
      expect.objectContaining({
        fromMemoryId: 'mem-split-1',
        toMemoryId: 'mem-compound',
        linkType: 'split_from'
      })
    ]);
    expect(store.links.listForMemory('mem-split-2')).toEqual([
      expect.objectContaining({
        fromMemoryId: 'mem-split-2',
        toMemoryId: 'mem-compound',
        linkType: 'split_from'
      })
    ]);
    expect(store.evolution.listRecentActions(3)).toEqual([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'memory-split', actionType: 'memory_split', memoryId: 'mem-compound' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
  });

  it('records split-all detail for the existing focused-child split path', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-split-all',
      kind: 'user',
      content: 'The user prefers dark mode and bullet-point updates.',
      summary: 'Prefers dark mode / Prefers bullet-point updates',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-split-all'],
      dreamRunId: 'dream-split-all',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-split-all-1', 'mem-split-all-2'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.audit.listForTurn('dream-split-all')).toEqual([
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-split-all',
        detail: {
          auditType: 'memory_split',
          memoryId: 'mem-split-all',
          splitMemoryIds: ['mem-split-all-1', 'mem-split-all-2'],
          splitClauses: ['Prefers dark mode', 'Prefers bullet-point updates'],
          retainedClauses: [],
          decision: 'split_all',
          reason: 'dream split compound memory into focused parts'
        }
      })
    ]);
    const splitActionDetail = JSON.parse(store.evolution.listRecentActions(3)[1]?.detailJson ?? '{}');

    expect(splitActionDetail).toEqual({
      dreamRunId: 'dream-split-all',
      splitMemoryIds: ['mem-split-all-1', 'mem-split-all-2'],
      splitClauses: ['Prefers dark mode', 'Prefers bullet-point updates'],
      retainedClauses: [],
      decision: 'split_all',
      reason: 'dream split compound memory into focused parts'
    });
    expect(splitActionDetail.splitMemoryIds.map((memoryId: string, index: number) => ({
      memoryId,
      clause: splitActionDetail.splitClauses[index]
    }))).toEqual([
      { memoryId: 'mem-split-all-1', clause: 'Prefers dark mode' },
      { memoryId: 'mem-split-all-2', clause: 'Prefers bullet-point updates' }
    ]);
  });

  it('preserves low mention and reuse totals when split-all creates multiple children', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-split-all-low-count',
      kind: 'user',
      content: 'The user prefers dark mode, weekly digests, and keyboard shortcuts.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-split-all-low-count'],
      dreamRunId: 'dream-split-all-low-count',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = [
          'mem-split-all-low-count-1',
          'mem-split-all-low-count-2',
          'mem-split-all-low-count-3'
        ];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    const splitChildren = store.records
      .listActive()
      .filter((record) => record.memoryId.startsWith('mem-split-all-low-count-'));

    expect(splitChildren).toEqual([
      expect.objectContaining({
        memoryId: 'mem-split-all-low-count-1',
        content: 'Prefers dark mode',
        mentionCount: 1,
        reuseCount: 0
      }),
      expect.objectContaining({
        memoryId: 'mem-split-all-low-count-2',
        content: 'Prefers weekly digests',
        mentionCount: 0,
        reuseCount: 0
      }),
      expect.objectContaining({
        memoryId: 'mem-split-all-low-count-3',
        content: 'Prefers keyboard shortcuts',
        mentionCount: 0,
        reuseCount: 0
      })
    ]);
    expect(splitChildren.reduce((total, record) => total + record.mentionCount, 0)).toBe(1);
    expect(splitChildren.reduce((total, record) => total + record.reuseCount, 0)).toBe(0);
  });

  it('writes retained and split clauses into the evolution action payload', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-partial-split',
      kind: 'user',
      content: 'When reviewing PRs, asks for bullet-point updates and short summaries, and prefers dark mode.',
      summary: 'When reviewing PRs, asks for bullet-point updates and short summaries / Prefers dark mode',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-partial-split'],
      dreamRunId: 'dream-partial-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-partial-split-1'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({
        memoryId: 'mem-partial-split',
        content: 'When reviewing PRs, asks for bullet-point updates and short summaries',
        summary: 'When reviewing PRs, asks for bullet-point updates and short summaries',
        status: 'active',
        tier: 'middle',
        mentionCount: 1,
        reuseCount: 1
      }),
      expect.objectContaining({
        memoryId: 'mem-partial-split-1',
        content: 'Prefers dark mode',
        summary: 'Prefers dark mode',
        status: 'active',
        tier: 'short',
        mentionCount: 1,
        reuseCount: 1
      })
    ]));
    expect(store.records.listActive()).toHaveLength(2);
    expect(store.audit.listForTurn('dream-partial-split')).toEqual([
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-partial-split',
        detail: {
          auditType: 'memory_split',
          memoryId: 'mem-partial-split',
          splitMemoryIds: ['mem-partial-split-1'],
          splitClauses: ['Prefers dark mode'],
          retainedClauses: ['When reviewing PRs, asks for bullet-point updates and short summaries'],
          decision: 'split_partial',
          reason: 'dream split compound memory into focused parts'
        }
      })
    ]);
    const splitActionDetail = JSON.parse(store.evolution.listRecentActions(3)[1]?.detailJson ?? '{}');

    expect(splitActionDetail).toEqual({
      dreamRunId: 'dream-partial-split',
      splitMemoryIds: ['mem-partial-split-1'],
      splitClauses: ['Prefers dark mode'],
      retainedClauses: ['When reviewing PRs, asks for bullet-point updates and short summaries'],
      decision: 'split_partial',
      reason: 'dream split compound memory into focused parts'
    });
  });

  it('partially splits mixed summary clauses while keeping the parent active', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-partial-split-parent-active',
      kind: 'user',
      content: 'When reviewing PRs, asks for bullet-point updates and short summaries, and prefers dark mode.',
      summary: 'When reviewing PRs, asks for bullet-point updates and short summaries / Prefers dark mode',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-partial-split-parent-active'],
      dreamRunId: 'dream-partial-split-parent-active',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-partial-split-parent-active-1'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({
        memoryId: 'mem-partial-split-parent-active',
        content: 'When reviewing PRs, asks for bullet-point updates and short summaries',
        summary: 'When reviewing PRs, asks for bullet-point updates and short summaries',
        status: 'active',
        tier: 'middle'
      }),
      expect.objectContaining({
        memoryId: 'mem-partial-split-parent-active-1',
        content: 'Prefers dark mode',
        summary: 'Prefers dark mode',
        status: 'active',
        tier: 'short'
      })
    ]));
    expect(store.audit.listForTurn('dream-partial-split-parent-active')).toEqual([
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-partial-split-parent-active',
        detail: {
          auditType: 'memory_split',
          memoryId: 'mem-partial-split-parent-active',
          splitMemoryIds: ['mem-partial-split-parent-active-1'],
          splitClauses: ['Prefers dark mode'],
          retainedClauses: ['When reviewing PRs, asks for bullet-point updates and short summaries'],
          decision: 'split_partial',
          reason: 'dream split compound memory into focused parts'
        }
      })
    ]);
  });

  it('does not partially split summary clauses for non-prefers standalone verbs', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-narrow-summary-split',
      kind: 'user',
      content: 'When reviewing PRs, asks for bullet-point updates and short summaries, and likes dark mode.',
      summary: 'When reviewing PRs, asks for bullet-point updates and short summaries / Likes dark mode',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-narrow-summary-split'],
      dreamRunId: 'dream-narrow-summary-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: () => 'mem-unused'
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-narrow-summary-split',
        content: 'When reviewing PRs, asks for bullet-point updates and short summaries, and likes dark mode.',
        summary: 'When reviewing PRs, asks for bullet-point updates and short summaries / Likes dark mode',
        status: 'active'
      })
    ]);
    expect(store.audit.listForTurn('dream-narrow-summary-split')).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ auditType: 'memory_split' })
    ]));
    expect(store.evolution.listRecentActions(3)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_split' })
    ]));
  });

  it('falls back to content-derived split-all planning when summary clauses are non-prefers', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-summary-fallback-split',
      kind: 'user',
      content: 'The user likes dark mode and bullet-point updates.',
      summary: 'Likes dark mode / Likes bullet-point updates',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-summary-fallback-split'],
      dreamRunId: 'dream-summary-fallback-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-summary-fallback-split-1', 'mem-summary-fallback-split-2'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({
        memoryId: 'mem-summary-fallback-split-1',
        content: 'Likes dark mode',
        summary: 'Likes dark mode',
        status: 'active',
        tier: 'short'
      }),
      expect.objectContaining({
        memoryId: 'mem-summary-fallback-split-2',
        content: 'Likes bullet-point updates',
        summary: 'Likes bullet-point updates',
        status: 'active',
        tier: 'short'
      })
    ]));
    expect(store.audit.listForTurn('dream-summary-fallback-split')).toEqual([
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-summary-fallback-split',
        detail: {
          auditType: 'memory_split',
          memoryId: 'mem-summary-fallback-split',
          splitMemoryIds: ['mem-summary-fallback-split-1', 'mem-summary-fallback-split-2'],
          splitClauses: ['Likes dark mode', 'Likes bullet-point updates'],
          retainedClauses: [],
          decision: 'split_all',
          reason: 'dream split compound memory into focused parts'
        }
      })
    ]);
  });

  it('keeps summary-based split behavior even when raw content is not a simple and-pattern', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-summary-split',
      kind: 'user',
      content: 'The user values two things: dark mode plus bullet-point updates.',
      summary: 'Prefers dark mode / Prefers bullet-point updates',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-summary-split'],
      dreamRunId: 'dream-summary-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-summary-split-1', 'mem-summary-split-2'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-summary-split-1', content: 'Prefers dark mode' }),
      expect.objectContaining({ memoryId: 'mem-summary-split-2', content: 'Prefers bullet-point updates' })
    ]));
  });

  it('keeps summary-backed pronoun-dependent clauses whole', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);
    let createMemoryIdCalls = 0;

    store.records.upsert({
      memoryId: 'mem-summary-pronoun-keep-whole',
      kind: 'user',
      content: 'The user prefers dark mode on every screen.',
      summary: 'Prefers dark mode / Prefers it on every screen',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-summary-pronoun-keep-whole'],
      dreamRunId: 'dream-summary-pronoun-keep-whole',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: () => {
        createMemoryIdCalls += 1;

        return `mem-unused-${createMemoryIdCalls}`;
      }
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-summary-pronoun-keep-whole',
        content: 'The user prefers dark mode on every screen.',
        summary: 'Prefers dark mode / Prefers it on every screen',
        status: 'active'
      })
    ]);
    expect(store.audit.listForTurn('dream-summary-pronoun-keep-whole')).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ auditType: 'memory_split' })
    ]));
    expect(store.evolution.listRecentActions(3)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_split' })
    ]));
    expect(createMemoryIdCalls).toBe(0);
  });

  it('does not fall back to content splitting when summary keep-whole is pronoun-safe and raw content still looks compound', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);
    let createMemoryIdCalls = 0;

    store.records.upsert({
      memoryId: 'mem-summary-pronoun-terminal-keep-whole',
      kind: 'user',
      content: 'The user prefers dark mode and bullet-point updates.',
      summary: 'Prefers dark mode / Prefers it on every screen',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-summary-pronoun-terminal-keep-whole'],
      dreamRunId: 'dream-summary-pronoun-terminal-keep-whole',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: () => {
        createMemoryIdCalls += 1;

        return `mem-unused-${createMemoryIdCalls}`;
      }
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-summary-pronoun-terminal-keep-whole',
        content: 'The user prefers dark mode and bullet-point updates.',
        summary: 'Prefers dark mode / Prefers it on every screen',
        status: 'active'
      })
    ]);
    expect(store.audit.listForTurn('dream-summary-pronoun-terminal-keep-whole')).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ auditType: 'memory_split' })
    ]));
    expect(store.evolution.listRecentActions(3)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_split' })
    ]));
    expect(createMemoryIdCalls).toBe(0);
  });

  it('still keeps identity-critical compound memories whole after planner changes', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);
    let createMemoryIdCalls = 0;

    store.records.upsert({
      memoryId: 'mem-identity-compound',
      kind: 'user',
      content: 'My legal name is Alice Example and I live in Seattle.',
      summary: 'Legal name Alice Example / Lives in Seattle',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.95,
      coreIdentityScore: 0.95,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.9,
      stabilityScore: 0.7,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-identity-compound'],
      dreamRunId: 'dream-no-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: () => {
        createMemoryIdCalls += 1;

        return `mem-unused-${createMemoryIdCalls}`;
      }
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-identity-compound',
        status: 'active',
        summary: 'Legal name Alice Example / Lives in Seattle'
      })
    ]);
    expect(store.audit.listForTurn('dream-no-split')).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ auditType: 'memory_split' })
    ]));
    expect(store.evolution.listRecentActions(3)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_split' })
    ]));
    expect(createMemoryIdCalls).toBe(0);
  });

  it('splits compound content even when summary is missing by deriving focused child phrases', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-content-split',
      kind: 'user',
      content: 'The user prefers dark mode and bullet-point updates.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-content-split'],
      dreamRunId: 'dream-content-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-content-split-1', 'mem-content-split-2'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({
        memoryId: 'mem-content-split-1',
        content: 'Prefers dark mode',
        summary: 'Prefers dark mode'
      }),
      expect.objectContaining({
        memoryId: 'mem-content-split-2',
        content: 'Prefers bullet-point updates',
        summary: 'Prefers bullet-point updates'
      })
    ]));
    expect(store.audit.listForTurn('dream-content-split')).toEqual([
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-content-split',
        detail: {
          auditType: 'memory_split',
          memoryId: 'mem-content-split',
          splitMemoryIds: ['mem-content-split-1', 'mem-content-split-2'],
          splitClauses: ['Prefers dark mode', 'Prefers bullet-point updates'],
          retainedClauses: [],
          decision: 'split_all',
          reason: 'dream split compound memory into focused parts'
        }
      })
    ]);
  });

  it('splits three-part preference content when summary is missing', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-content-split-3',
      kind: 'user',
      content: 'The user prefers dark mode, bullet-point updates, and short replies.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 3,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-content-split-3'],
      dreamRunId: 'dream-content-split-3',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-content-split-3-1', 'mem-content-split-3-2', 'mem-content-split-3-3'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-content-split-3-1', content: 'Prefers dark mode' }),
      expect.objectContaining({ memoryId: 'mem-content-split-3-2', content: 'Prefers bullet-point updates' }),
      expect.objectContaining({ memoryId: 'mem-content-split-3-3', content: 'Prefers short replies' })
    ]));
    expect(store.audit.listForTurn('dream-content-split-3')).toEqual([
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-content-split-3',
        detail: expect.objectContaining({
          splitMemoryIds: ['mem-content-split-3-1', 'mem-content-split-3-2', 'mem-content-split-3-3']
        })
      })
    ]);
  });

  it('splits simple likes-list content when summary is missing', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-likes-split',
      kind: 'user',
      content: 'The user likes dark mode, bullet-point updates, and short replies.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 3,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-likes-split'],
      dreamRunId: 'dream-likes-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-likes-split-1', 'mem-likes-split-2', 'mem-likes-split-3'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-likes-split-1', content: 'Likes dark mode' }),
      expect.objectContaining({ memoryId: 'mem-likes-split-2', content: 'Likes bullet-point updates' }),
      expect.objectContaining({ memoryId: 'mem-likes-split-3', content: 'Likes short replies' })
    ]));
  });

  it('splits simple wants-list content when summary is missing', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-wants-split',
      kind: 'user',
      content: 'The user wants dark mode, bullet-point updates, and short replies.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 3,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-wants-split'],
      dreamRunId: 'dream-wants-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-wants-split-1', 'mem-wants-split-2', 'mem-wants-split-3'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-wants-split-1', content: 'Wants dark mode' }),
      expect.objectContaining({ memoryId: 'mem-wants-split-2', content: 'Wants bullet-point updates' }),
      expect.objectContaining({ memoryId: 'mem-wants-split-3', content: 'Wants short replies' })
    ]));
  });

  it('splits simple needs-list content when summary is missing', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-needs-split',
      kind: 'user',
      content: 'The user needs dark mode, bullet-point updates, and short replies.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 3,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-needs-split'],
      dreamRunId: 'dream-needs-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-needs-split-1', 'mem-needs-split-2', 'mem-needs-split-3'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-needs-split-1', content: 'Needs dark mode' }),
      expect.objectContaining({ memoryId: 'mem-needs-split-2', content: 'Needs bullet-point updates' }),
      expect.objectContaining({ memoryId: 'mem-needs-split-3', content: 'Needs short replies' })
    ]));
  });

  it('splits simple values-list content when summary is missing', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-values-split',
      kind: 'user',
      content: 'The user values dark mode, bullet-point updates, and short replies.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 3,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-values-split'],
      dreamRunId: 'dream-values-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-values-split-1', 'mem-values-split-2', 'mem-values-split-3'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-values-split-1', content: 'Values dark mode' }),
      expect.objectContaining({ memoryId: 'mem-values-split-2', content: 'Values bullet-point updates' }),
      expect.objectContaining({ memoryId: 'mem-values-split-3', content: 'Values short replies' })
    ]));
  });

  it('splits simple enjoys-list content when summary is missing', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-enjoys-split',
      kind: 'user',
      content: 'The user enjoys dark mode, bullet-point updates, and short replies.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 3,
      reuseCount: 3,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-enjoys-split'],
      dreamRunId: 'dream-enjoys-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-enjoys-split-1', 'mem-enjoys-split-2', 'mem-enjoys-split-3'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-enjoys-split-1', content: 'Enjoys dark mode' }),
      expect.objectContaining({ memoryId: 'mem-enjoys-split-2', content: 'Enjoys bullet-point updates' }),
      expect.objectContaining({ memoryId: 'mem-enjoys-split-3', content: 'Enjoys short replies' })
    ]));
  });

  it('splits non-summary compound content joined by semicolon and also', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-semicolon-split',
      kind: 'user',
      content: 'The user likes dark mode; also likes bullet-point updates.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-semicolon-split'],
      dreamRunId: 'dream-semicolon-split',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-split', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: (() => {
        const memoryIds = ['mem-semicolon-split-1', 'mem-semicolon-split-2'];

        return () => memoryIds.shift() ?? 'mem-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-semicolon-split-1', content: 'Likes dark mode' }),
      expect.objectContaining({ memoryId: 'mem-semicolon-split-2', content: 'Likes bullet-point updates' })
    ]));
    expect(store.audit.listForTurn('dream-semicolon-split')).toEqual([
      expect.objectContaining({
        auditType: 'memory_split',
        memoryId: 'mem-semicolon-split',
        detail: {
          auditType: 'memory_split',
          memoryId: 'mem-semicolon-split',
          splitMemoryIds: ['mem-semicolon-split-1', 'mem-semicolon-split-2'],
          splitClauses: ['Likes dark mode', 'Likes bullet-point updates'],
          retainedClauses: [],
          decision: 'split_all',
          reason: 'dream split compound memory into focused parts'
        }
      })
    ]);
  });

  it('keeps whole content when a derived clause depends on pronoun context', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-pronoun-context',
      kind: 'user',
      content: 'The user likes dark mode and wants it on every screen.',
      summary: null,
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 2,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.05,
      firstSeenAtTs: 10,
      lastSeenAtTs: 40,
      lastUsedAtTs: 45,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-pronoun-context'],
      dreamRunId: 'dream-pronoun-context',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })(),
      createMemoryId: () => 'mem-unused'
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-pronoun-context',
        content: 'The user likes dark mode and wants it on every screen.',
        summary: null,
        status: 'active'
      })
    ]);
    expect(store.audit.listForTurn('dream-pronoun-context')).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ auditType: 'memory_split' })
    ]));
    expect(store.evolution.listRecentActions(3)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_split' })
    ]));
  });

  it('does not merge same-content records when their structural role differs', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-preference',
      kind: 'preference',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 40,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-fact',
      kind: 'fact',
      content: 'The user prefers concise updates.',
      summary: 'Observation about update style',
      tier: 'short',
      status: 'active',
      sourceType: 'tool',
      importanceScore: 0.5,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 20,
      lastSeenAtTs: 35,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-preference', 'mem-fact'],
      dreamRunId: 'dream-no-merge',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-downgraded-1', 'memory-downgraded-2', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual(expect.arrayContaining([
      expect.objectContaining({ memoryId: 'mem-preference' }),
      expect.objectContaining({ memoryId: 'mem-fact' })
    ]));
    expect(store.evolution.listRecentActions(4)).not.toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_merged' })
    ]));
  });

  it('merges a processed duplicate into an already-active canonical record outside the current batch', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-canonical',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 40,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-processed-duplicate',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.5,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 20,
      lastSeenAtTs: 35,
      lastUsedAtTs: null,
      originEventId: null
    });

    await runDreamBatch({
      isIdle: true,
      batchSize: 1,
      candidates: ['mem-processed-duplicate'],
      dreamRunId: 'dream-merge-existing',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged', 'dream-completed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'mem-canonical',
        mentionCount: 3,
        lastSeenAtTs: 35
      })
    ]);
    expect(store.evolution.listRecentActions(3)).toEqual(expect.arrayContaining([
      expect.objectContaining({ actionType: 'memory_merged', memoryId: 'mem-processed-duplicate' })
    ]));
  });

  it('records merge progress in dream_failed detail when a later duplicate merge fails', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-canonical',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 40,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-duplicate-1',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.5,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 20,
      lastSeenAtTs: 35,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-duplicate-2',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.4,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.55,
      stabilityScore: 0.35,
      contradictionRisk: 0.05,
      firstSeenAtTs: 25,
      lastSeenAtTs: 36,
      lastUsedAtTs: null,
      originEventId: null
    });

    const originalAppendLink = store.links.append;
    let appendCount = 0;
    store.links.append = (row) => {
      appendCount += 1;

      if (appendCount === 2) {
        throw new Error('link persistence failed on second merge');
      }

      originalAppendLink(row);
    };

    await expect(runDreamBatch({
      isIdle: true,
      batchSize: 3,
      candidates: ['mem-canonical', 'mem-duplicate-1', 'mem-duplicate-2'],
      dreamRunId: 'dream-merge-failed',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged-1', 'memory-merged-2', 'dream-failed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    })).rejects.toThrow('link persistence failed on second merge');

    store.links.append = originalAppendLink;

    const recentActions = store.evolution.listRecentActions(3);

    expect(recentActions).toEqual(expect.arrayContaining([
      expect.objectContaining({
        actionType: 'dream_failed',
        detailJson: expect.any(String)
      }),
      expect.objectContaining({ actionType: 'memory_merged', memoryId: 'mem-duplicate-1' })
    ]));
    expectActionDetail(findActionByType(recentActions, 'dream_failed'), {
      dreamRunId: 'dream-merge-failed',
      batchSize: 3,
      candidateCount: 3,
      processed: ['mem-canonical', 'mem-duplicate-1'],
      startedAtTs: 100,
      completedAtTs: 101
    });
  });

  it('does not report an outside-batch canonical as processed when a later merge fails', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-canonical',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: 'Concise updates preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 2,
      reuseCount: 1,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.1,
      firstSeenAtTs: 10,
      lastSeenAtTs: 30,
      lastUsedAtTs: 40,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-duplicate-1',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.5,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.6,
      stabilityScore: 0.4,
      contradictionRisk: 0.05,
      firstSeenAtTs: 20,
      lastSeenAtTs: 35,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.records.upsert({
      memoryId: 'mem-duplicate-2',
      kind: 'user',
      content: 'The user prefers concise updates.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.4,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.55,
      stabilityScore: 0.35,
      contradictionRisk: 0.05,
      firstSeenAtTs: 25,
      lastSeenAtTs: 36,
      lastUsedAtTs: null,
      originEventId: null
    });

    const originalAppendLink = store.links.append;
    let appendCount = 0;
    store.links.append = (row) => {
      appendCount += 1;

      if (appendCount === 2) {
        throw new Error('link persistence failed on second merge');
      }

      originalAppendLink(row);
    };

    await expect(runDreamBatch({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-duplicate-1', 'mem-duplicate-2'],
      dreamRunId: 'dream-merge-failed-outside-canonical',
      sessionId: 'dream-session',
      memoryStore: store,
      evolutionStore: store.evolution,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const actionIds = ['dream-started', 'memory-merged-1', 'memory-merged-2', 'dream-failed'];

        return () => actionIds.shift() ?? 'action-extra';
      })()
    })).rejects.toThrow('link persistence failed on second merge');

    store.links.append = originalAppendLink;

    const recentActions = store.evolution.listRecentActions(3);

    expect(recentActions).toEqual(expect.arrayContaining([
      expect.objectContaining({
        actionType: 'dream_failed',
        detailJson: expect.any(String)
      }),
      expect.objectContaining({ actionType: 'memory_merged', memoryId: 'mem-duplicate-1' })
    ]));
    expectActionDetail(findActionByType(recentActions, 'dream_failed'), {
      dreamRunId: 'dream-merge-failed-outside-canonical',
      batchSize: 2,
      candidateCount: 2,
      processed: ['mem-duplicate-1'],
      startedAtTs: 100,
      completedAtTs: 101
    });
  });
});
