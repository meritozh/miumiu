import { mkdtempSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

import type { MemoryAuditEntry } from '../src/audit.js';
import { createMemoryStore } from '../src/store.js';
import type { RetrievableMemory } from '../src/retriever.js';
import { rankMemoriesForTurn, retrieveMemoriesForTurn } from '../src/retriever.js';

function createMemory(overrides: Partial<RetrievableMemory> & Pick<RetrievableMemory, 'memoryId' | 'content'>): RetrievableMemory {
  const { memoryId, content, ...rest } = overrides;

  return {
    memoryId,
    kind: 'fact',
    content,
    summary: 'Default summary.',
    tier: 'middle',
    status: 'active',
    sourceType: 'conversation',
    importanceScore: 0.6,
    coreIdentityScore: 0.2,
    mentionCount: 1,
    reuseCount: 0,
    confidence: 0.8,
    stabilityScore: 0.7,
    contradictionRisk: 0.1,
    firstSeenAtTs: 1772368800000,
    lastSeenAtTs: 1772368800000,
    lastUsedAtTs: 1772368800000,
    originEventId: 'event-1',
    ...rest
  };
}

function createTempDbPath(): string {
  return path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-retriever-')), 'memory.db');
}

describe('rankMemoriesForTurn', () => {
  it('restricts task 6 tier fields to short, middle, or long at compile time', () => {
    const auditEntry: MemoryAuditEntry = {
      memoryId: 'audit-entry',
      tier: 'short',
      retrievalReason: 'recent contextual memory'
    };

    const retrievableMemory: RetrievableMemory = {
      ...createMemory({
        memoryId: 'typed-memory',
        content: 'The user likes concise summaries.'
      }),
      tier: 'middle',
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
      ...createMemory({
        memoryId: 'bad-memory',
        content: 'This should not type-check.'
      }),
      // @ts-expect-error Task 6 tiers must stay constrained to the supported vocabulary.
      tier: 'recent'
    };

    expect(invalidAuditEntry.memoryId).toBe('bad-audit-entry');
    expect(invalidRetrievableMemory.memoryId).toBe('bad-memory');
  });

  it('prioritizes high-importance long-term memory over weak recent memory', () => {
    const ranked = rankMemoriesForTurn({ text: 'what should I call the user' }, [
      createMemory({
        memoryId: 'weak-note',
        content: 'The user mentioned a side idea once.',
        tier: 'middle',
        importanceScore: 0.2,
        mentionCount: 1,
        confidence: 0.4,
        contradictionRisk: 0.1
      }),
      createMemory({
        memoryId: 'name-rule',
        content: 'The agent should call the user Miu.',
        summary: 'Preferred name for the user.',
        tier: 'long',
        importanceScore: 0.99,
        mentionCount: 5,
        confidence: 0.95,
        contradictionRisk: 0.02
      })
    ]);

    expect(ranked[0]?.memoryId).toBe('name-rule');
    expect(ranked[0]?.retrievalReason).toBe('high-importance identity memory');
  });

  it('keeps retrievalReason contextual when only the query looks identity-like', () => {
    const ranked = rankMemoriesForTurn({ text: 'what should I call the user' }, [
      createMemory({
        memoryId: 'recent-topic',
        content: 'A poetry recommendation came up in the last conversation.',
        tier: 'middle',
        importanceScore: 0.7,
        mentionCount: 2,
        confidence: 0.85,
        contradictionRisk: 0.05
      })
    ]);

    expect(ranked[0]?.retrievalReason).toBe('recent contextual memory');
  });

  it('uses query overlap to break ties between similarly strong memories', () => {
    const ranked = rankMemoriesForTurn({ text: 'help me plan a pasta dinner' }, [
      createMemory({
        memoryId: 'board-games',
        content: 'The user wants to host a chess night with friends.',
        tier: 'middle',
        importanceScore: 0.8,
        mentionCount: 2,
        confidence: 0.8,
        contradictionRisk: 0.1
      }),
      createMemory({
        memoryId: 'dinner-plan',
        content: 'The user wants to cook a pasta dinner with fresh tomatoes.',
        summary: 'Pasta dinner planning details.',
        tier: 'middle',
        importanceScore: 0.78,
        mentionCount: 2,
        confidence: 0.8,
        contradictionRisk: 0.1
      })
    ]);

    expect(ranked[0]?.memoryId).toBe('dinner-plan');
  });

  it('does not classify username-style text as an identity memory', () => {
    const ranked = rankMemoriesForTurn({ text: 'what should I call the user' }, [
      createMemory({
        memoryId: 'deploy-note',
        content: 'The username validation failed during the staging deploy.',
        tier: 'short',
        importanceScore: 0.75,
        mentionCount: 1,
        confidence: 0.9,
        contradictionRisk: 0.05
      })
    ]);

    expect(ranked[0]?.retrievalReason).toBe('recent contextual memory');
  });

  it('prioritizes date and lexical matches over unrelated memories', () => {
    const ranked = rankMemoriesForTurn(
      { text: 'what happened on 2026-03-31 about naming', date: '2026-03-31' },
      [
        createMemory({
          memoryId: 'deploy-memory',
          content: 'The deployment pipeline failed during the staging rollout.',
          summary: 'Deployment incident summary.',
          importanceScore: 0.85,
          mentionCount: 4,
          confidence: 0.9,
          contradictionRisk: 0.02,
          eventDate: '2026-03-30'
        }),
        createMemory({
          memoryId: 'naming-memory',
          content: 'The agent should call the user Miu when discussing naming.',
          summary: 'Naming preference confirmed on 2026-03-31.',
          tier: 'long',
          importanceScore: 0.98,
          coreIdentityScore: 0.95,
          mentionCount: 3,
          confidence: 0.96,
          contradictionRisk: 0.01,
          eventDate: '2026-03-31'
        })
      ]
    );

    expect(ranked[0]?.memoryId).toBe('naming-memory');
    expect(ranked[0]?.retrievalReason).toBe('high-importance identity memory');
    expect(ranked[0]?.retrievalScore).toBeGreaterThan(ranked[1]?.retrievalScore ?? 0);
  });

  it('keeps identity retrievalReason based on memory content instead of the query text', () => {
    const ranked = rankMemoriesForTurn(
      { text: 'summarize the follow-up from last week' },
      [
        createMemory({
          memoryId: 'identity-memory',
          content: 'My name is Miu and the agent should call me Miu.',
          summary: 'Stable preferred name.',
          tier: 'long',
          importanceScore: 0.95,
          coreIdentityScore: 0.98,
          mentionCount: 6,
          confidence: 0.99,
          contradictionRisk: 0.01
        })
      ]
    );

    expect(ranked[0]?.retrievalReason).toBe('high-importance identity memory');
  });
});

describe('retrieveMemoriesForTurn', () => {
  it('retrieves SQLite FTS candidates and ranks them for the turn', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.events.append({
      eventId: 'event-1',
      sessionId: 'session-1',
      taskId: 'task-1',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'The user confirmed their preferred name.',
      rawPayloadJson: null,
      createdAtTs: 1,
      createdAtIso: '2026-03-31T10:00:00.000Z',
      eventDate: '2026-03-31',
      importanceHint: 0.9,
      confidenceHint: 0.95
    });
    store.events.append({
      eventId: 'event-2',
      sessionId: 'session-1',
      taskId: 'task-2',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'The user mentioned a side project.',
      rawPayloadJson: null,
      createdAtTs: 2,
      createdAtIso: '2026-03-30T10:00:00.000Z',
      eventDate: '2026-03-30',
      importanceHint: 0.4,
      confidenceHint: 0.7
    });

    store.records.upsert({
      ...createMemory({
        memoryId: 'naming-memory',
        content: 'The agent should call the user Miu during naming discussions.',
        summary: 'Preferred user name confirmed on 2026-03-31.',
        tier: 'long',
        importanceScore: 0.98,
        coreIdentityScore: 0.95,
        mentionCount: 3,
        confidence: 0.97,
        contradictionRisk: 0.01,
        originEventId: 'event-1'
      })
    });
    store.records.upsert({
      ...createMemory({
        memoryId: 'project-memory',
        content: 'The user mentioned a side project about deployment automation.',
        summary: 'Side project note.',
        tier: 'middle',
        importanceScore: 0.7,
        confidence: 0.8,
        originEventId: 'event-2'
      })
    });

    const ranked = retrieveMemoriesForTurn(dbPath, {
      text: 'what should I call the user named Miu',
      date: '2026-03-31'
    });

    expect(ranked.map((memory) => memory.memoryId)).toEqual(['naming-memory']);
    expect(ranked[0]?.retrievalReason).toBe('high-importance identity memory');
    expect(ranked[0]?.eventDate).toBe('2026-03-31');
  });

  it('can filter retrieved candidates by event date before ranking', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.events.append({
      eventId: 'event-1',
      sessionId: 'session-1',
      taskId: 'task-1',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'Dinner planning note from March 31.',
      rawPayloadJson: null,
      createdAtTs: 1,
      createdAtIso: '2026-03-31T10:00:00.000Z',
      eventDate: '2026-03-31',
      importanceHint: 0.6,
      confidenceHint: 0.8
    });
    store.events.append({
      eventId: 'event-2',
      sessionId: 'session-1',
      taskId: 'task-2',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'Dinner planning note from April 1.',
      rawPayloadJson: null,
      createdAtTs: 2,
      createdAtIso: '2026-04-01T10:00:00.000Z',
      eventDate: '2026-04-01',
      importanceHint: 0.65,
      confidenceHint: 0.8
    });

    store.records.upsert({
      ...createMemory({
        memoryId: 'dinner-mar-31',
        content: 'The user wants pasta dinner plans with basil.',
        summary: 'Dinner planning memory for March 31.',
        importanceScore: 0.8,
        confidence: 0.85,
        originEventId: 'event-1'
      })
    });
    store.records.upsert({
      ...createMemory({
        memoryId: 'dinner-apr-1',
        content: 'The user wants pasta dinner plans with basil and tomatoes.',
        summary: 'Dinner planning memory for April 1.',
        importanceScore: 0.82,
        confidence: 0.86,
        originEventId: 'event-2'
      })
    });

    const ranked = retrieveMemoriesForTurn(dbPath, {
      text: 'help me plan a pasta dinner with basil',
      date: '2026-04-01'
    });

    expect(ranked.map((memory) => memory.memoryId)).toEqual(['dinner-apr-1']);
    expect(ranked[0]?.eventDate).toBe('2026-04-01');
  });

  it('falls back to structural date-based candidates when FTS returns zero hits', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.events.append({
      eventId: 'event-1',
      sessionId: 'session-1',
      taskId: 'task-1',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'Follow-up from April 1.',
      rawPayloadJson: null,
      createdAtTs: 1,
      createdAtIso: '2026-04-01T10:00:00.000Z',
      eventDate: '2026-04-01',
      importanceHint: 0.7,
      confidenceHint: 0.8
    });
    store.events.append({
      eventId: 'event-2',
      sessionId: 'session-1',
      taskId: 'task-2',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'General unrelated note.',
      rawPayloadJson: null,
      createdAtTs: 2,
      createdAtIso: '2026-04-02T10:00:00.000Z',
      eventDate: '2026-04-02',
      importanceHint: 0.5,
      confidenceHint: 0.7
    });

    store.records.upsert({
      ...createMemory({
        memoryId: 'date-matched-memory',
        content: 'We finalized the rollout timeline and assigned owners.',
        summary: 'April 1 follow-up outcome.',
        importanceScore: 0.82,
        confidence: 0.9,
        originEventId: 'event-1'
      })
    });
    store.records.upsert({
      ...createMemory({
        memoryId: 'other-memory',
        content: 'The user likes quiet workspaces.',
        summary: 'Workspace preference.',
        importanceScore: 0.95,
        confidence: 0.95,
        originEventId: 'event-2'
      })
    });

    const ranked = retrieveMemoriesForTurn(dbPath, {
      text: 'budget forecast reconciliation',
      date: '2026-04-01'
    });

    expect(ranked.map((memory) => memory.memoryId)).toEqual(['date-matched-memory']);
    expect(ranked[0]?.eventDate).toBe('2026-04-01');
  });
});
