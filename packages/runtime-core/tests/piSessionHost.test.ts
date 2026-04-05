import { mkdtempSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, expect, it, vi } from 'vitest';

import { createMemoryStore } from '@miumiu/memory';

import { createSessionEvolutionHooks } from '../src/evolutionRuntime.js';
import { runPiTurn } from '../src/piSessionHost.js';

describe('runPiTurn', () => {
  function createTempDbPath(): string {
    return path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-runtime-')), 'memory.db');
  }

  function createSequentialIds(...ids: string[]): () => string {
    return () => {
      const next = ids.shift();

      if (!next) {
        throw new Error('exhausted test ids');
      }

      return next;
    };
  }

  it('generates a fallback audit for skill requests through the retriever query object API', () => {
    const response = runPiTurn({
      kind: 'skill',
      name: 'remember',
      args: ['Please', 'call', 'the', 'user', 'Mina']
    });

    expect(response.text).toBe('skill:remember Please call the user Mina');
    expect(response.audit).toHaveLength(1);
    expect(response.audit[0]).toEqual({
      memoryId: 'request:skill',
      tier: 'short',
      retrievalReason: 'high-importance identity memory'
    });
  });

  it('keeps runPiTurn successful and logs a diagnostic action when foreground persistence throws', () => {
    const store = createMemoryStore(createTempDbPath());

    const response = runPiTurn({
      kind: 'chat',
      text: 'Please remember this safely.',
      evolutionStore: store.evolution,
      foregroundEvolutionNow: () => 456,
      foregroundEvolutionActionId: createSequentialIds('foreground-failure-1'),
      appendForegroundEvent: () => {
        throw new Error('foreground persistence failed');
      }
    });

    expect(response.text).toBe('Please remember this safely.');
    expect(response.audit).toHaveLength(1);
    expect(store.evolution.listRecentActions()).toEqual([
      expect.objectContaining({
        actionId: 'foreground-failure-1',
        actionType: 'foreground_failed',
        memoryId: null,
        createdAtTs: 456
      })
    ]);
  });

  it('creates a foreground memory record and candidate action through the runtime hook path', () => {
    const store = createMemoryStore(createTempDbPath());

    const response = runPiTurn({
      kind: 'chat',
      text: 'Persist this live foreground request.',
      memoryStore: store,
      foregroundEvolutionNow: () => 123,
      foregroundEvolutionActionId: createSequentialIds('foreground-action-1')
    });

    expect(response.text).toBe('Persist this live foreground request.');
    const [foregroundRecord] = store.records.listActive();

    expect(foregroundRecord).toEqual(expect.objectContaining({
      content: 'Persist this live foreground request.',
      mentionCount: 1,
      tier: 'short',
      lastSeenAtTs: 123
    }));
    expect(foregroundRecord?.memoryId).toBeTruthy();
    expect(foregroundRecord?.memoryId).not.toBe('foreground-action-1');
    expect(store.evolution.listRecentActions()).toEqual([
      expect.objectContaining({
        actionId: 'foreground-action-1',
        actionType: 'candidate_created',
        memoryId: foregroundRecord?.memoryId,
        sessionId: null,
        createdAtTs: 123
      })
    ]);
  });

  it('promotes an existing foreground memory when repeated mentions cross the policy threshold', () => {
    const store = createMemoryStore(createTempDbPath());

    store.records.upsert({
      memoryId: 'memory-1',
      kind: 'user',
      content: 'Persist this live foreground request.',
      summary: null,
      tier: 'short',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.65,
      coreIdentityScore: 0.35,
      mentionCount: 2,
      reuseCount: 0,
      confidence: 0.5,
      stabilityScore: 0.35,
      contradictionRisk: 0.2,
      firstSeenAtTs: 100,
      lastSeenAtTs: 110,
      lastUsedAtTs: null,
      originEventId: null
    });

    runPiTurn({
      kind: 'chat',
      text: 'Persist this live foreground request.',
      memoryStore: store,
      foregroundEvolutionNow: () => 123,
      foregroundEvolutionActionId: createSequentialIds('foreground-action-2')
    });

    expect(store.records.listActive()).toEqual([
      expect.objectContaining({
        memoryId: 'memory-1',
        mentionCount: 3,
        tier: 'middle',
        lastSeenAtTs: 123
      })
    ]);
    expect(store.evolution.listRecentActions()).toEqual([
      expect.objectContaining({
        actionId: 'foreground-action-2',
        actionType: 'memory_promoted',
        memoryId: 'memory-1'
      })
    ]);
  });

  it('does not leave a foreground record mutation behind when action persistence fails', () => {
    const store = createMemoryStore(createTempDbPath());

    store.evolution.appendAction = () => {
      throw new Error('foreground action persistence failed');
    };

    const response = runPiTurn({
      kind: 'chat',
      text: 'Persist this transactionally.',
      memoryStore: store,
      foregroundEvolutionNow: () => 123,
      foregroundEvolutionActionId: createSequentialIds('memory-2', 'foreground-action-3', 'foreground-failure-2')
    });

    expect(response.text).toBe('Persist this transactionally.');
    expect(store.records.listActive()).toEqual([]);
    expect(store.events.listByDate('1970-01-01')).toEqual([
      expect.objectContaining({
        eventType: 'evolution_error',
        sourceType: 'foreground-evolution',
        content: 'Persist this transactionally.',
        createdAtTs: 123
      })
    ]);
  });

  it('uses append-only fallback behavior when only evolutionStore is injected', () => {
    const store = createMemoryStore(createTempDbPath());

    runPiTurn({
      kind: 'chat',
      text: 'Keep legacy evolution injection behavior.',
      evolutionStore: store.evolution,
      foregroundEvolutionNow: () => 123,
      foregroundEvolutionActionId: createSequentialIds('foreground-action-4')
    });

    expect(store.records.listActive()).toEqual([]);
    expect(store.evolution.listRecentActions()).toEqual([
      expect.objectContaining({
        actionId: 'foreground-action-4',
        actionType: 'candidate_created',
        memoryId: null,
        createdAtTs: 123
      })
    ]);
  });
});

describe('createSessionEvolutionHooks', () => {
  it('records a lightweight evolution event from live request text', () => {
    const appendForegroundEvent = vi.fn();
    const hooks = createSessionEvolutionHooks({ appendForegroundEvent });

    hooks.onTurnCompleted({ kind: 'chat', text: 'Please remember that I prefer concise updates.' });

    expect(appendForegroundEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        sourceType: 'conversation',
        content: 'Please remember that I prefer concise updates.'
      })
    );
  });

  it('preserves surrounding whitespace in emitted chat content', () => {
    const appendForegroundEvent = vi.fn();
    const hooks = createSessionEvolutionHooks({ appendForegroundEvent });

    hooks.onTurnCompleted({ kind: 'chat', text: '  keep my spacing  ' });

    expect(appendForegroundEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        sourceType: 'conversation',
        content: '  keep my spacing  '
      })
    );
  });

  it('preserves surrounding whitespace in emitted skill content', () => {
    const appendForegroundEvent = vi.fn();
    const hooks = createSessionEvolutionHooks({ appendForegroundEvent });

    hooks.onTurnCompleted({ kind: 'skill', name: 'remember', args: ['  first', 'second  '] });

    expect(appendForegroundEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        sourceType: 'conversation',
        content: 'remember   first second  '
      })
    );
  });
});
