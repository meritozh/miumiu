import { mkdtempSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, expect, it } from 'vitest';
import { createMemoryStore } from '../src/store.js';

describe('createMemoryStore', () => {
  function createTempDbPath(): string {
    return path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-memory-')), 'memory.db');
  }

  it('persists long-term memory with metadata', () => {
    const dbPath = createTempDbPath();
    const insertedRow = {
      memoryId: 'mem-user-name',
      content: 'The agent should call the user Miu.',
      tier: 'long',
      kind: 'identity',
      importanceScore: 0.99,
      mentionCount: 5,
      confidence: 0.95,
      status: 'active'
    };

    createMemoryStore(dbPath).upsertMemory(insertedRow);

    const reopenedStore = createMemoryStore(dbPath);

    expect(reopenedStore.listActiveMemories()).toEqual([insertedRow]);
  });

  it('updates the existing row when re-upserting the same memoryId', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);
    const originalRow = {
      memoryId: 'mem-user-name',
      content: 'The agent should call the user Miu.',
      tier: 'long',
      kind: 'identity',
      importanceScore: 0.65,
      mentionCount: 2,
      confidence: 0.8,
      status: 'active'
    };
    const updatedRow = {
      ...originalRow,
      content: 'The agent should call the user Miumiu.',
      importanceScore: 0.92,
      mentionCount: 6,
      confidence: 0.97
    };

    store.upsertMemory(originalRow);
    store.upsertMemory(updatedRow);

    expect(createMemoryStore(dbPath).listActiveMemories()).toEqual([updatedRow]);
  });

  it('excludes non-active rows from listActiveMemories', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);
    const activeRow = {
      memoryId: 'mem-active-preference',
      content: 'The user prefers concise updates.',
      tier: 'long',
      kind: 'preference',
      importanceScore: 0.81,
      mentionCount: 4,
      confidence: 0.9,
      status: 'active'
    };

    store.upsertMemory(activeRow);
    store.upsertMemory({
      memoryId: 'mem-archived-preference',
      content: 'An outdated preference record.',
      tier: 'long',
      kind: 'preference',
      importanceScore: 0.99,
      mentionCount: 7,
      confidence: 0.88,
      status: 'archived'
    });
    store.upsertMemory({
      memoryId: 'mem-dismissed-note',
      content: 'A dismissed temporary note.',
      tier: 'short',
      kind: 'note',
      importanceScore: 0.73,
      mentionCount: 1,
      confidence: 0.5,
      status: 'dismissed'
    });

    expect(store.listActiveMemories()).toEqual([activeRow]);
  });

  it('returns multiple active rows sorted by descending importanceScore', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);
    const lowImportanceRow = {
      memoryId: 'mem-low-importance',
      content: 'A lower priority fact.',
      tier: 'long',
      kind: 'fact',
      importanceScore: 0.41,
      mentionCount: 1,
      confidence: 0.64,
      status: 'active'
    };
    const highestImportanceRow = {
      memoryId: 'mem-highest-importance',
      content: 'A critical instruction.',
      tier: 'long',
      kind: 'instruction',
      importanceScore: 0.98,
      mentionCount: 5,
      confidence: 0.99,
      status: 'active'
    };
    const mediumImportanceRow = {
      memoryId: 'mem-medium-importance',
      content: 'A medium priority fact.',
      tier: 'short',
      kind: 'fact',
      importanceScore: 0.76,
      mentionCount: 3,
      confidence: 0.83,
      status: 'active'
    };

    store.upsertMemory(lowImportanceRow);
    store.upsertMemory(highestImportanceRow);
    store.upsertMemory(mediumImportanceRow);

    expect(store.listActiveMemories()).toEqual([
      highestImportanceRow,
      mediumImportanceRow,
      lowImportanceRow
    ]);
  });
});
