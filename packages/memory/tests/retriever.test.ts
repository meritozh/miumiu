import { describe, expect, it } from 'vitest';

import type { MemoryAuditEntry } from '../src/audit.js';
import type { RetrievableMemory } from '../src/retriever.js';
import { rankMemoriesForTurn } from '../src/retriever.js';

describe('rankMemoriesForTurn', () => {
  it('restricts task 6 tier fields to short, middle, or long at compile time', () => {
    const auditEntry: MemoryAuditEntry = {
      memoryId: 'audit-entry',
      tier: 'short',
      retrievalReason: 'recent contextual memory'
    };

    const retrievableMemory: RetrievableMemory = {
      memoryId: 'typed-memory',
      content: 'The user likes concise summaries.',
      tier: 'middle',
      importanceScore: 0.6,
      mentionCount: 2,
      confidence: 0.8,
      contradictionRisk: 0.1
    };

    expect(auditEntry.tier).toBe('short');
    expect(retrievableMemory.tier).toBe('middle');

    const invalidAuditEntry: MemoryAuditEntry = {
      memoryId: 'bad-audit-entry',
      // @ts-expect-error Task 6 tiers must stay constrained to the supported vocabulary.
      tier: 'recent',
      retrievalReason: 'recent contextual memory'
    };

    const invalidRetrievableMemory: RetrievableMemory = {
      memoryId: 'bad-memory',
      content: 'This should not type-check.',
      // @ts-expect-error Task 6 tiers must stay constrained to the supported vocabulary.
      tier: 'recent',
      importanceScore: 0.1,
      mentionCount: 1,
      confidence: 0.2,
      contradictionRisk: 0.1
    };

    expect(invalidAuditEntry.memoryId).toBe('bad-audit-entry');
    expect(invalidRetrievableMemory.memoryId).toBe('bad-memory');
  });

  it('prioritizes high-importance long-term memory over weak recent memory', () => {
    const ranked = rankMemoriesForTurn('what should I call the user', [
      {
        memoryId: 'weak-note',
        content: 'The user mentioned a side idea once.',
        tier: 'middle',
        importanceScore: 0.2,
        mentionCount: 1,
        confidence: 0.4,
        contradictionRisk: 0.1
      },
      {
        memoryId: 'name-rule',
        content: 'The agent should call the user Miu.',
        tier: 'long',
        importanceScore: 0.99,
        mentionCount: 5,
        confidence: 0.95,
        contradictionRisk: 0.02
      }
    ]);

    expect(ranked[0]?.memoryId).toBe('name-rule');
    expect(ranked[0]?.retrievalReason).toBe('high-importance identity memory');
  });

  it('keeps retrievalReason contextual when only the query looks identity-like', () => {
    const ranked = rankMemoriesForTurn('what should I call the user', [
      {
        memoryId: 'recent-topic',
        content: 'A poetry recommendation came up in the last conversation.',
        tier: 'middle',
        importanceScore: 0.7,
        mentionCount: 2,
        confidence: 0.85,
        contradictionRisk: 0.05
      }
    ]);

    expect(ranked[0]?.retrievalReason).toBe('recent contextual memory');
  });

  it('uses query overlap to break ties between similarly strong memories', () => {
    const ranked = rankMemoriesForTurn('help me plan a pasta dinner', [
      {
        memoryId: 'board-games',
        content: 'The user wants to host a chess night with friends.',
        tier: 'middle',
        importanceScore: 0.8,
        mentionCount: 2,
        confidence: 0.8,
        contradictionRisk: 0.1
      },
      {
        memoryId: 'dinner-plan',
        content: 'The user wants to cook a pasta dinner with fresh tomatoes.',
        tier: 'middle',
        importanceScore: 0.78,
        mentionCount: 2,
        confidence: 0.8,
        contradictionRisk: 0.1
      }
    ]);

    expect(ranked[0]?.memoryId).toBe('dinner-plan');
  });

  it('does not classify username-style text as an identity memory', () => {
    const ranked = rankMemoriesForTurn('what should I call the user', [
      {
        memoryId: 'deploy-note',
        content: 'The username validation failed during the staging deploy.',
        tier: 'short',
        importanceScore: 0.75,
        mentionCount: 1,
        confidence: 0.9,
        contradictionRisk: 0.05
      }
    ]);

    expect(ranked[0]?.retrievalReason).toBe('recent contextual memory');
  });
});
