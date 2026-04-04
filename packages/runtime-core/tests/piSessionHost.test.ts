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

  it('keeps runPiTurn successful when foreground persistence throws', () => {
    const response = runPiTurn({
      kind: 'chat',
      text: 'Please remember this safely.',
      appendForegroundEvent: () => {
        throw new Error('foreground persistence failed');
      }
    });

    expect(response.text).toBe('Please remember this safely.');
    expect(response.audit).toHaveLength(1);
  });

  it('persists a live foreground event through the runtime hook path by default', () => {
    const store = createMemoryStore(createTempDbPath());

    const response = runPiTurn({
      kind: 'chat',
      text: 'Persist this live foreground request.',
      evolutionStore: store.evolution,
      foregroundEvolutionNow: () => 123,
      foregroundEvolutionActionId: () => 'foreground-action-1'
    });

    expect(response.text).toBe('Persist this live foreground request.');
    expect(store.evolution.listRecentActions()).toEqual([
      {
        actionId: 'foreground-action-1',
        actionType: 'candidate_created',
        memoryId: null,
        sessionId: null,
        detailJson: '{"sourceType":"conversation","content":"Persist this live foreground request."}',
        createdAtTs: 123
      }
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
