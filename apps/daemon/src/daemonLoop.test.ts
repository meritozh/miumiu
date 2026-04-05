import { mkdtempSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { createMemoryStore } from '@miumiu/memory';
import { describe, expect, it, vi } from 'vitest';

import { isDaemonIdle, runDreamSchedulerTick } from './daemonLoop.js';

describe('runDreamSchedulerTick', () => {
  function createTempHomeDir(): string {
    return mkdtempSync(path.join(os.tmpdir(), 'miumiu-daemon-loop-'));
  }

  it('runs a bounded dream batch from recent foreground candidates when the daemon is idle', async () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(path.join(homeDir, '.miumiu', 'state', 'memory.db'));
    const runDreamBatch = vi.fn().mockResolvedValue({
      started: true,
      processed: ['mem-3', 'mem-2'],
      cancelled: false
    });

    store.evolution.appendAction({
      actionId: 'evo-1',
      actionType: 'candidate_created',
      memoryId: 'mem-1',
      sessionId: null,
      detailJson: '{}',
      createdAtTs: 1
    });
    store.evolution.appendAction({
      actionId: 'evo-2',
      actionType: 'candidate_created',
      memoryId: 'mem-2',
      sessionId: null,
      detailJson: '{}',
      createdAtTs: 2
    });
    store.evolution.appendAction({
      actionId: 'evo-3',
      actionType: 'candidate_created',
      memoryId: 'mem-3',
      sessionId: null,
      detailJson: '{}',
      createdAtTs: 3
    });
    store.evolution.appendAction({
      actionId: 'evo-4',
      actionType: 'candidate_created',
      memoryId: 'mem-2',
      sessionId: null,
      detailJson: '{}',
      createdAtTs: 4
    });

    await runDreamSchedulerTick({
      homeDir,
      isIdle: () => true,
      batchSize: 2,
      runDreamBatch
    });

    expect(runDreamBatch).toHaveBeenCalledWith(expect.objectContaining({
      isIdle: true,
      batchSize: 2,
      candidates: ['mem-2', 'mem-3']
    }));
  });

  it('records dream lifecycle actions through the shared evolution history when a real batch runs', async () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(path.join(homeDir, '.miumiu', 'state', 'memory.db'));

    store.evolution.appendAction({
      actionId: 'evo-1',
      actionType: 'candidate_created',
      memoryId: 'mem-1',
      sessionId: null,
      detailJson: '{}',
      createdAtTs: 1
    });

    await runDreamSchedulerTick({
      homeDir,
      isIdle: () => true,
      batchSize: 1,
      now: (() => {
        const timestamps = [100, 101];

        return () => timestamps.shift() ?? 101;
      })(),
      createActionId: (() => {
        const ids = ['dream-started', 'dream-completed'];

        return () => ids.shift() ?? 'dream-extra';
      })(),
      dreamRunId: 'dream-run-1'
    });

    expect(store.evolution.listRecentActions(2)).toEqual([
      expect.objectContaining({ actionId: 'dream-completed', actionType: 'dream_completed' }),
      expect.objectContaining({ actionId: 'dream-started', actionType: 'dream_started' })
    ]);
  });

  it('records a cancelled dream action when the daemon is not idle', async () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(path.join(homeDir, '.miumiu', 'state', 'memory.db'));

    store.evolution.appendAction({
      actionId: 'evo-1',
      actionType: 'candidate_created',
      memoryId: 'mem-1',
      sessionId: null,
      detailJson: '{}',
      createdAtTs: 1
    });

    const result = await runDreamSchedulerTick({
      homeDir,
      isIdle: () => false,
      batchSize: 1,
      now: () => 200,
      createActionId: () => 'dream-cancelled',
      dreamRunId: 'dream-run-cancelled'
    });

    expect(result).toEqual({
      started: false,
      processed: [],
      cancelled: true
    });
    expect(store.evolution.listRecentActions(1)).toEqual([
      expect.objectContaining({ actionId: 'dream-cancelled', actionType: 'dream_cancelled' })
    ]);
  });

  it('keeps unprocessed candidates eligible on a later tick instead of dropping backlog', async () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(path.join(homeDir, '.miumiu', 'state', 'memory.db'));

    store.evolution.appendAction({ actionId: 'evo-1', actionType: 'candidate_created', memoryId: 'mem-1', sessionId: null, detailJson: '{}', createdAtTs: 1 });
    store.evolution.appendAction({ actionId: 'evo-2', actionType: 'candidate_created', memoryId: 'mem-2', sessionId: null, detailJson: '{}', createdAtTs: 2 });
    store.evolution.appendAction({ actionId: 'evo-3', actionType: 'candidate_created', memoryId: 'mem-3', sessionId: null, detailJson: '{}', createdAtTs: 3 });

    const timestamps = [100, 101, 200, 201];
    const actionIds = ['dream-started-1', 'dream-completed-1', 'dream-started-2', 'dream-completed-2'];

    await runDreamSchedulerTick({
      homeDir,
      isIdle: () => true,
      batchSize: 2,
      now: () => timestamps.shift() ?? 201,
      createActionId: () => actionIds.shift() ?? 'dream-extra',
      dreamRunId: 'dream-run-1'
    });

    const secondResult = await runDreamSchedulerTick({
      homeDir,
      isIdle: () => true,
      batchSize: 2,
      now: () => timestamps.shift() ?? 201,
      createActionId: () => actionIds.shift() ?? 'dream-extra',
      dreamRunId: 'dream-run-2'
    });

    expect(secondResult).toEqual({
      started: true,
      processed: ['mem-1'],
      cancelled: false
    });
  });

  it('keeps an active candidate eligible even after its original candidate action ages out of the recent history window', async () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(path.join(homeDir, '.miumiu', 'state', 'memory.db'));
    const runDreamBatch = vi.fn().mockResolvedValue({
      started: true,
      processed: ['mem-backlog'],
      cancelled: false
    });

    store.records.upsert({
      memoryId: 'mem-backlog',
      kind: 'user',
      content: 'Keep me eligible for dream backlog processing.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.65,
      coreIdentityScore: 0.35,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.5,
      stabilityScore: 0.35,
      contradictionRisk: 0.2,
      firstSeenAtTs: 1,
      lastSeenAtTs: 1,
      lastUsedAtTs: null,
      originEventId: null
    });
    store.evolution.appendAction({
      actionId: 'evo-backlog',
      actionType: 'candidate_created',
      memoryId: 'mem-backlog',
      sessionId: null,
      detailJson: '{}',
      createdAtTs: 1
    });

    for (let index = 0; index < 250; index += 1) {
      store.evolution.appendAction({
        actionId: `evo-noise-${index}`,
        actionType: 'foreground_failed',
        memoryId: null,
        sessionId: null,
        detailJson: '{}',
        createdAtTs: index + 2
      });
    }

    await runDreamSchedulerTick({
      homeDir,
      isIdle: () => true,
      batchSize: 1,
      runDreamBatch
    });

    expect(runDreamBatch).toHaveBeenCalledWith(expect.objectContaining({
      candidates: ['mem-backlog']
    }));
  }, 10_000);

  it('does not schedule active memories that were never marked as dream candidates', async () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(path.join(homeDir, '.miumiu', 'state', 'memory.db'));
    const runDreamBatch = vi.fn().mockResolvedValue({
      started: true,
      processed: [],
      cancelled: false
    });

    store.records.upsert({
      memoryId: 'mem-unrelated',
      kind: 'user',
      content: 'This active record was never marked as a dream candidate.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.4,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.5,
      stabilityScore: 0.2,
      contradictionRisk: 0.1,
      firstSeenAtTs: 1,
      lastSeenAtTs: 50,
      lastUsedAtTs: null,
      originEventId: null
    });

    const result = await runDreamSchedulerTick({
      homeDir,
      isIdle: () => true,
      batchSize: 1,
      runDreamBatch
    });

    expect(result).toEqual({
      started: false,
      processed: [],
      cancelled: false
    });
    expect(runDreamBatch).not.toHaveBeenCalled();
  });

  it('does not requeue memories already processed before a dream_failed lifecycle entry', async () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(path.join(homeDir, '.miumiu', 'state', 'memory.db'));
    const runDreamBatch = vi.fn().mockResolvedValue({
      started: true,
      processed: ['mem-1'],
      cancelled: false
    });

    store.evolution.appendAction({ actionId: 'evo-1', actionType: 'candidate_created', memoryId: 'mem-1', sessionId: null, detailJson: '{}', createdAtTs: 1 });
    store.evolution.appendAction({ actionId: 'evo-2', actionType: 'candidate_created', memoryId: 'mem-2', sessionId: null, detailJson: '{}', createdAtTs: 2 });
    store.evolution.appendAction({
      actionId: 'dream-failed',
      actionType: 'dream_failed',
      memoryId: null,
      sessionId: 'daemon-dream',
      detailJson: '{"dreamRunId":"dream-1","batchSize":2,"candidateCount":2,"processed":["mem-2"],"startedAtTs":3,"completedAtTs":4}',
      createdAtTs: 4
    });

    await runDreamSchedulerTick({
      homeDir,
      isIdle: () => true,
      batchSize: 2,
      runDreamBatch
    });

    expect(runDreamBatch).toHaveBeenCalledWith(expect.objectContaining({
      candidates: ['mem-1']
    }));
  });
});

describe('isDaemonIdle', () => {
  it('treats recent foreground evolution activity as not idle', () => {
    expect(isDaemonIdle({
      actions: [
        { actionType: 'candidate_created', createdAtTs: 95 },
        { actionType: 'dream_completed', createdAtTs: 50 }
      ],
      nowTs: 100,
      idleWindowMs: 10_000
    })).toBe(false);
  });

  it('treats the daemon as idle when only older foreground activity exists', () => {
    expect(isDaemonIdle({
      actions: [
        { actionType: 'candidate_created', createdAtTs: 1 },
        { actionType: 'dream_completed', createdAtTs: 90 }
      ],
      nowTs: 100,
      idleWindowMs: 10
    })).toBe(true);
  });

  it('does not treat dream-originated mutation actions as fresh foreground activity', () => {
    expect(isDaemonIdle({
      actions: [
        {
          actionType: 'memory_promoted',
          createdAtTs: 95,
          detailJson: '{"dreamRunId":"dream-1","reason":"dream confirmed durable usefulness"}'
        }
      ],
      nowTs: 100,
      idleWindowMs: 10_000
    })).toBe(true);
  });
});
