import { existsSync, mkdtempSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { createMemoryStore } from '@miumiu/memory';
import { describe, expect, it } from 'vitest';

import { buildRuntimeProfile } from '../src/runtimeProfile.js';
import { readRecentEvolutionHistory } from '../src/evolutionHistory.js';

describe('readRecentEvolutionHistory', () => {
  function createTempHomeDir(): string {
    return mkdtempSync(path.join(os.tmpdir(), 'miumiu-evolution-history-'));
  }

  it('returns the latest 100 evolution actions formatted for the user-facing history surface', () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(buildRuntimeProfile(homeDir).sqlitePath);

    for (let index = 0; index < 105; index += 1) {
      store.evolution.appendAction({
        actionId: `evo-${index}`,
        actionType: 'candidate_created',
        memoryId: `mem-${index}`,
        sessionId: null,
        detailJson: JSON.stringify({ sequence: index }),
        createdAtTs: index
      });
    }

    expect(readRecentEvolutionHistory(homeDir)).toHaveLength(100);
    expect(readRecentEvolutionHistory(homeDir)[0]).toBe('104 candidate_created mem-104 {"sequence":104}');
    expect(readRecentEvolutionHistory(homeDir)[99]).toBe('5 candidate_created mem-5 {"sequence":5}');
  });

  it('does not create runtime state when history is queried before any evolution data exists', () => {
    const homeDir = createTempHomeDir();
    const sqlitePath = buildRuntimeProfile(homeDir).sqlitePath;

    expect(readRecentEvolutionHistory(homeDir)).toEqual([]);
    expect(existsSync(sqlitePath)).toBe(false);
  });

  it('formats null-memory evolution actions with a placeholder memory id', () => {
    const homeDir = createTempHomeDir();
    const store = createMemoryStore(buildRuntimeProfile(homeDir).sqlitePath);

    store.evolution.appendAction({
      actionId: 'dream-1',
      actionType: 'dream_completed',
      memoryId: null,
      sessionId: null,
      detailJson: '{"batchSize":2}',
      createdAtTs: 200
    });

    expect(readRecentEvolutionHistory(homeDir)).toEqual([
      '200 dream_completed - {"batchSize":2}'
    ]);
  });
});
