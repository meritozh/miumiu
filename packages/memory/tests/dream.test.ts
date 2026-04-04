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
});
