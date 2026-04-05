import { mkdtempSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

import { runDreamBatch } from '../src/dream.js';
import { createMemoryStore } from '../src/store.js';

describe('runDreamBatch', () => {
  function createTempDbPath(): string {
    return path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-dream-')), 'memory.db');
  }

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
    expect(store.evolution.listRecentActions()).toEqual([
      {
        actionId: 'action-completed',
        actionType: 'dream_completed',
        memoryId: null,
        sessionId: 'session-1',
        detailJson: '{"dreamRunId":"dream-1","batchSize":2,"candidateCount":3,"processed":["mem-1","mem-2"],"startedAtTs":100,"completedAtTs":101}',
        createdAtTs: 101
      },
      {
        actionId: 'action-started',
        actionType: 'dream_started',
        memoryId: null,
        sessionId: 'session-1',
        detailJson: '{"dreamRunId":"dream-1","batchSize":2,"candidateCount":3,"processed":[],"startedAtTs":100,"completedAtTs":null}',
        createdAtTs: 100
      }
    ]);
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
    expect(store.evolution.listRecentActions()).toEqual([
      {
        actionId: 'action-cancelled',
        actionType: 'dream_cancelled',
        memoryId: null,
        sessionId: 'session-2',
        detailJson: '{"dreamRunId":"dream-cancelled","batchSize":2,"candidateCount":3,"processed":[],"startedAtTs":200,"completedAtTs":200}',
        createdAtTs: 200
      }
    ]);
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
    expect(store.evolution.listRecentActions(3)).toEqual([
      expect.objectContaining({
        actionId: 'dream-failed',
        actionType: 'dream_failed',
        detailJson: '{"dreamRunId":"dream-partial-failed","batchSize":2,"candidateCount":2,"processed":["mem-success"],"startedAtTs":100,"completedAtTs":101}'
      }),
      expect.objectContaining({ actionId: 'memory-promoted-1', actionType: 'memory_promoted', memoryId: 'mem-success' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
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
        detail: {
          auditType: 'memory_merged',
          memoryId: 'mem-duplicate',
          mergedIntoMemoryId: 'mem-primary',
          reason: 'dream merged exact duplicate memories',
          mergedIntoSummary: 'Concise updates preference / Prefers bullet points'
        }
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
    expect(JSON.parse(store.evolution.listRecentActions(3)[1]?.detailJson ?? '{}')).toEqual({
      dreamRunId: 'dream-merge',
      mergedIntoMemoryId: 'mem-primary',
      mergedIntoSummary: 'Concise updates preference / Prefers bullet points',
      reason: 'dream merged exact duplicate memories'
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

  it('does not split identity-critical compound memories silently', async () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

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
      createMemoryId: () => 'mem-unused'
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

    expect(store.evolution.listRecentActions(3)).toEqual(expect.arrayContaining([
      expect.objectContaining({
        actionType: 'dream_failed',
        detailJson: '{"dreamRunId":"dream-merge-failed","batchSize":3,"candidateCount":3,"processed":["mem-canonical","mem-duplicate-1"],"startedAtTs":100,"completedAtTs":101}'
      }),
      expect.objectContaining({ actionType: 'memory_merged', memoryId: 'mem-duplicate-1' })
    ]));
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

    expect(store.evolution.listRecentActions(3)).toEqual(expect.arrayContaining([
      expect.objectContaining({
        actionType: 'dream_failed',
        detailJson: '{"dreamRunId":"dream-merge-failed-outside-canonical","batchSize":2,"candidateCount":2,"processed":["mem-duplicate-1"],"startedAtTs":100,"completedAtTs":101}'
      }),
      expect.objectContaining({ actionType: 'memory_merged', memoryId: 'mem-duplicate-1' })
    ]));
  });
});
