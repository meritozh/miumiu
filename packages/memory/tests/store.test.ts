import { mkdtempSync } from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { describe, expect, it } from 'vitest';
import type { MemoryAuditDetail, MemoryAuditType } from '../src/audit.js';
import { initializeMemorySchema } from '../src/schema.js';
import { createMemoryStore } from '../src/store.js';

const require = createRequire(import.meta.url);
const Database = require('better-sqlite3') as new (filename: string) => {
  exec(sql: string): void;
  prepare(sql: string): {
    all(): Array<Record<string, number | string | null>>;
  };
};

describe('createMemoryStore', () => {
  function createTempDbPath(): string {
    return path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-memory-')), 'memory.db');
  }

  it('persists structural memory data in one database', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    const eventRow = {
      eventId: 'event-1',
      sessionId: 'session-1',
      taskId: 'task-1',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'Remember that the user prefers concise updates.',
      rawPayloadJson: '{"message":"Remember that the user prefers concise updates."}',
      createdAtTs: 1,
      createdAtIso: '1970-01-01T00:00:01.000Z',
      eventDate: '1970-01-01',
      importanceHint: 0.8,
      confidenceHint: 0.9
    };
    const recordRow = {
      memoryId: 'mem-1',
      kind: 'preference',
      content: 'The user prefers concise updates.',
      summary: 'Concise update preference',
      tier: 'long' as const,
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.95,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.94,
      stabilityScore: 0.88,
      contradictionRisk: 0.05,
      firstSeenAtTs: 1,
      lastSeenAtTs: 1,
      lastUsedAtTs: 2,
      originEventId: 'event-1'
    };
    const usageRow = {
      usageId: 'usage-1',
      memoryId: 'mem-1',
      sessionId: 'session-1',
      taskId: 'task-1',
      usedInTurn: 1,
      retrievalReason: 'response_planning',
      outcome: 'used',
      createdAtTs: 2
    };
    const linkRow = {
      linkId: 'link-1',
      fromMemoryId: 'mem-1',
      toMemoryId: 'mem-2',
      linkType: 'related_to',
      strength: 0.7,
      createdAtTs: 3
    };
    const auditRow = {
      auditId: 'audit-1',
      sessionId: 'session-1',
      turnId: 'turn-1',
      auditType: 'memory_read' as MemoryAuditType,
      memoryId: 'mem-1',
      detail: {
        auditType: 'memory_read',
        memoryId: 'mem-1',
        tier: 'long',
        retrievalReason: 'selected for response planning'
      } satisfies MemoryAuditDetail,
      createdAtTs: 4
    };
    const relatedRecordRow = {
      memoryId: 'mem-2',
      kind: 'fact',
      content: 'The user works on memory retrieval systems.',
      summary: 'User works on memory retrieval',
      tier: 'middle' as const,
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.5,
      coreIdentityScore: 0.3,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.8,
      stabilityScore: 0.6,
      contradictionRisk: 0.1,
      firstSeenAtTs: 2,
      lastSeenAtTs: 2,
      lastUsedAtTs: null,
      originEventId: 'event-1'
    };

    store.events.append(eventRow);
    store.records.upsert(recordRow);
    store.records.upsert(relatedRecordRow);
    store.usage.append(usageRow);
    store.links.append(linkRow);
    store.audit.append(auditRow);

    const reopenedStore = createMemoryStore(dbPath);

    expect(reopenedStore.records.listActive()).toContainEqual(recordRow);
    expect(reopenedStore.events.listByDate('1970-01-01')).toEqual([eventRow]);
    expect(reopenedStore.usage.listForMemory('mem-1')).toEqual([usageRow]);
    expect(reopenedStore.links.listForMemory('mem-1')).toEqual([linkRow]);
    expect(reopenedStore.links.listForMemory('mem-2')).toEqual([linkRow]);
    expect(reopenedStore.audit.listForTurn('turn-1')).toEqual([auditRow]);
  }, 15_000);

  it('lists only active records', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.events.append({
      eventId: 'event-1',
      sessionId: 'session-1',
      taskId: 'task-1',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'The user prefers concise updates.',
      rawPayloadJson: null,
      createdAtTs: 1,
      createdAtIso: '1970-01-01T00:00:01.000Z',
      eventDate: '1970-01-01',
      importanceHint: 0.4,
      confidenceHint: 0.5
    });

    const activeRecord = {
      memoryId: 'mem-active',
      kind: 'preference',
      content: 'The user prefers concise updates.',
      summary: 'Concise preference',
      tier: 'short' as const,
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.7,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.8,
      stabilityScore: 0.75,
      contradictionRisk: 0.05,
      firstSeenAtTs: 1,
      lastSeenAtTs: 1,
      lastUsedAtTs: null,
      originEventId: 'event-1'
    };
    const archivedRecord = {
      ...activeRecord,
      memoryId: 'mem-archived',
      content: 'An outdated preference.',
      summary: 'Archived preference',
      status: 'archived'
    };

    store.records.upsert(activeRecord);
    store.records.upsert(archivedRecord);

    expect(store.records.listActive()).toEqual([activeRecord]);
    expect(store.records.listActive()).not.toContainEqual(archivedRecord);
  });

  it('updates existing records and filters lookup methods by their key', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.events.append({
      eventId: 'event-1',
      sessionId: 'session-1',
      taskId: 'task-1',
      agentId: 'agent-1',
      eventType: 'user_message',
      sourceType: 'conversation',
      content: 'Keep updates concise.',
      rawPayloadJson: null,
      createdAtTs: 1,
      createdAtIso: '1970-01-01T00:00:01.000Z',
      eventDate: '1970-01-01',
      importanceHint: 0.2,
      confidenceHint: 0.3
    });
    store.events.append({
      eventId: 'event-2',
      sessionId: 'session-1',
      taskId: 'task-2',
      agentId: 'agent-1',
      eventType: 'system_note',
      sourceType: 'conversation',
      content: 'Different day event.',
      rawPayloadJson: null,
      createdAtTs: 2,
      createdAtIso: '1970-01-02T00:00:02.000Z',
      eventDate: '1970-01-02',
      importanceHint: 0.4,
      confidenceHint: 0.5
    });

    const initialRecord = {
      memoryId: 'mem-1',
      kind: 'preference',
      content: 'Keep updates concise.',
      summary: 'Concise preference',
      tier: 'short' as const,
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.3,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.4,
      stabilityScore: 0.5,
      contradictionRisk: 0.1,
      firstSeenAtTs: 1,
      lastSeenAtTs: 1,
      lastUsedAtTs: null,
      originEventId: 'event-1'
    };
    const updatedRecord = {
      ...initialRecord,
      content: 'Keep updates extremely concise.',
      summary: 'Strong concise preference',
      tier: 'long' as const,
      importanceScore: 0.95,
      mentionCount: 3,
      reuseCount: 2,
      confidence: 0.91,
      stabilityScore: 0.87,
      contradictionRisk: 0.02,
      lastSeenAtTs: 10,
      lastUsedAtTs: 11
    };
    const otherActiveRecord = {
      ...initialRecord,
      memoryId: 'mem-2',
      kind: 'fact',
      content: 'The user works on a separate project.',
      summary: 'Separate fact',
      importanceScore: 0.4,
      originEventId: 'event-2'
    };
    const thirdRecord = {
      ...initialRecord,
      memoryId: 'mem-3',
      kind: 'fact',
      content: 'A supporting memory.',
      summary: 'Supporting memory',
      importanceScore: 0.35,
      originEventId: 'event-1'
    };
    const fourthRecord = {
      ...initialRecord,
      memoryId: 'mem-4',
      kind: 'fact',
      content: 'An unrelated memory.',
      summary: 'Unrelated memory',
      importanceScore: 0.25,
      originEventId: 'event-1'
    };
    const fifthRecord = {
      ...initialRecord,
      memoryId: 'mem-5',
      kind: 'fact',
      content: 'Another unrelated memory.',
      summary: 'Another unrelated memory',
      importanceScore: 0.2,
      originEventId: 'event-2'
    };

    store.records.upsert(initialRecord);
    store.records.upsert(updatedRecord);
    store.records.upsert(otherActiveRecord);
    store.records.upsert(thirdRecord);
    store.records.upsert(fourthRecord);
    store.records.upsert(fifthRecord);

    const usageForTarget = {
      usageId: 'usage-1',
      memoryId: 'mem-1',
      sessionId: 'session-1',
      taskId: 'task-1',
      usedInTurn: 1,
      retrievalReason: 'answering',
      outcome: 'used',
      createdAtTs: 4
    };
    const usageForOther = {
      usageId: 'usage-2',
      memoryId: 'mem-2',
      sessionId: 'session-1',
      taskId: 'task-2',
      usedInTurn: 2,
      retrievalReason: 'ranking',
      outcome: 'skipped',
      createdAtTs: 5
    };
    store.usage.append(usageForTarget);
    store.usage.append(usageForOther);

    const firstLinkForTarget = {
      linkId: 'link-1',
      fromMemoryId: 'mem-3',
      toMemoryId: 'mem-1',
      linkType: 'supports',
      strength: 0.8,
      createdAtTs: 6
    };
    const secondLinkForTarget = {
      linkId: 'link-2',
      fromMemoryId: 'mem-1',
      toMemoryId: 'mem-2',
      linkType: 'related_to',
      strength: 0.5,
      createdAtTs: 7
    };
    const unrelatedLink = {
      linkId: 'link-3',
      fromMemoryId: 'mem-4',
      toMemoryId: 'mem-5',
      linkType: 'contradicts',
      strength: 0.2,
      createdAtTs: 8
    };
    store.links.append(firstLinkForTarget);
    store.links.append(secondLinkForTarget);
    store.links.append(unrelatedLink);

    const auditForTargetTurn = {
      auditId: 'audit-1',
      sessionId: 'session-1',
      turnId: 'turn-1',
      auditType: 'memory_read' as MemoryAuditType,
      memoryId: 'mem-1',
      detail: {
        auditType: 'memory_read',
        memoryId: 'mem-1',
        tier: 'long',
        retrievalReason: 'selected for current turn'
      } satisfies MemoryAuditDetail,
      createdAtTs: 9
    };
    const auditForOtherTurn = {
      auditId: 'audit-2',
      sessionId: 'session-1',
      turnId: 'turn-2',
      auditType: 'memory_written' as MemoryAuditType,
      memoryId: 'mem-2',
      detail: {
        auditType: 'memory_written',
        memoryId: 'mem-2',
        tier: 'middle',
        reason: 'captured after conversation'
      } satisfies MemoryAuditDetail,
      createdAtTs: 10
    };
    store.audit.append(auditForTargetTurn);
    store.audit.append(auditForOtherTurn);

    expect(store.records.listActive()).toContainEqual(updatedRecord);
    expect(store.records.listActive()).not.toContainEqual(initialRecord);
    expect(store.records.listActive().filter((row) => row.memoryId === 'mem-1')).toEqual([updatedRecord]);

    expect(store.events.listByDate('1970-01-01').map((row) => row.eventId)).toEqual(['event-1']);
    expect(store.usage.listForMemory('mem-1')).toEqual([usageForTarget]);
    expect(store.audit.listForTurn('turn-1')).toEqual([auditForTargetTurn]);
    expect(store.links.listForMemory('mem-1')).toEqual([firstLinkForTarget, secondLinkForTarget]);
  });

  it('supports MATCH queries after storing a memory record', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-fts',
      kind: 'preference',
      content: 'The user prefers concise updates during project handoffs.',
      summary: 'Concise handoff preference',
      tier: 'long',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.9,
      coreIdentityScore: 0.2,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.95,
      stabilityScore: 0.85,
      contradictionRisk: 0.02,
      firstSeenAtTs: 1,
      lastSeenAtTs: 1,
      lastUsedAtTs: null,
      originEventId: null
    });

    const db = new Database(dbPath);
    const matches = db.prepare(`
      SELECT memory_id
      FROM memory_records_fts
      WHERE memory_records_fts MATCH 'concise'
      ORDER BY memory_id ASC
    `).all();

    expect(matches).toEqual([{ memory_id: 'mem-fts' }]);
  });

  it('skips FTS rebuild on current-schema initialization without migration work', () => {
    const executedSql: string[] = [];
    const db = {
      exec(sql: string): void {
        executedSql.push(sql);
      },
      prepare(sql: string): { all(): Array<Record<string, number | string | null>> } {
        if (sql === 'PRAGMA user_version;') {
          return {
            all: () => [{ user_version: 3 }]
          };
        }

        if (sql === 'PRAGMA table_info(memory_evolution_actions);') {
          return {
            all: () => [
              { name: 'memory_id', notnull: 0 },
              { name: 'session_id', notnull: 0 }
            ]
          };
        }

        throw new Error(`Unexpected SQL: ${sql}`);
      }
    };

    initializeMemorySchema(db);

    expect(executedSql).toHaveLength(1);
    expect(executedSql[0]).not.toContain("INSERT INTO memory_records_fts(memory_records_fts) VALUES('rebuild');");
  });

  it('migrates legacy memories into memory_records and makes them searchable', () => {
    const dbPath = createTempDbPath();
    const db = new Database(dbPath);

    db.exec(`
      PRAGMA user_version = 1;

      CREATE TABLE memories (
        memory_id TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        content TEXT NOT NULL,
        tier TEXT NOT NULL,
        status TEXT NOT NULL,
        importance_score REAL NOT NULL,
        mention_count INTEGER NOT NULL,
        confidence REAL NOT NULL
      );

      INSERT INTO memories (
        memory_id,
        kind,
        content,
        tier,
        status,
        importance_score,
        mention_count,
        confidence
      ) VALUES (
        'legacy-1',
        'fact',
        'Legacy migration keeps the record searchable.',
        'long',
        'active',
        0.77,
        2,
        0.81
      );
    `);

    const store = createMemoryStore(dbPath);

    expect(store.records.listActive()).toContainEqual({
      memoryId: 'legacy-1',
      kind: 'fact',
      content: 'Legacy migration keeps the record searchable.',
      summary: null,
      tier: 'long',
      status: 'active',
      sourceType: 'legacy',
      importanceScore: 0.77,
      coreIdentityScore: 0,
      mentionCount: 2,
      reuseCount: 0,
      confidence: 0.81,
      stabilityScore: 0.81,
      contradictionRisk: 0,
      firstSeenAtTs: 0,
      lastSeenAtTs: 0,
      lastUsedAtTs: null,
      originEventId: null
    });

    const migratedMatches = new Database(dbPath).prepare(`
      SELECT memory_id
      FROM memory_records_fts
      WHERE memory_records_fts MATCH 'searchable'
      ORDER BY memory_id ASC
    `).all();

    expect(migratedMatches).toEqual([{ memory_id: 'legacy-1' }]);
  });

  it('keeps FTS results in sync when records are updated or deleted', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.records.upsert({
      memoryId: 'mem-fts-sync',
      kind: 'preference',
      content: 'The user likes alpha phrasing.',
      summary: 'Alpha phrasing preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.6,
      coreIdentityScore: 0.1,
      mentionCount: 1,
      reuseCount: 0,
      confidence: 0.7,
      stabilityScore: 0.65,
      contradictionRisk: 0.03,
      firstSeenAtTs: 1,
      lastSeenAtTs: 1,
      lastUsedAtTs: null,
      originEventId: null
    });

    const db = new Database(dbPath);

    expect(db.prepare(`
      SELECT memory_id
      FROM memory_records_fts
      WHERE memory_records_fts MATCH 'alpha'
    `).all()).toEqual([{ memory_id: 'mem-fts-sync' }]);

    store.records.upsert({
      memoryId: 'mem-fts-sync',
      kind: 'preference',
      content: 'The user likes beta phrasing.',
      summary: 'Beta phrasing preference',
      tier: 'middle',
      status: 'active',
      sourceType: 'conversation',
      importanceScore: 0.6,
      coreIdentityScore: 0.1,
      mentionCount: 2,
      reuseCount: 0,
      confidence: 0.72,
      stabilityScore: 0.68,
      contradictionRisk: 0.03,
      firstSeenAtTs: 1,
      lastSeenAtTs: 2,
      lastUsedAtTs: null,
      originEventId: null
    });

    expect(db.prepare(`
      SELECT memory_id
      FROM memory_records_fts
      WHERE memory_records_fts MATCH 'alpha'
    `).all()).toEqual([]);
    expect(db.prepare(`
      SELECT memory_id
      FROM memory_records_fts
      WHERE memory_records_fts MATCH 'beta'
    `).all()).toEqual([{ memory_id: 'mem-fts-sync' }]);

    db.exec("DELETE FROM memory_records WHERE memory_id = 'mem-fts-sync';");

    expect(db.prepare(`
      SELECT memory_id
      FROM memory_records_fts
      WHERE memory_records_fts MATCH 'beta'
    `).all()).toEqual([]);
  });

  it('persists evolution actions and dream runs', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    store.evolution.appendAction({
      actionId: 'evo-1',
      actionType: 'memory_promoted',
      memoryId: 'mem-1',
      sessionId: 'session-1',
      detailJson: '{"from":"short","to":"middle"}',
      createdAtTs: 1
    });
    store.evolution.appendAction({
      actionId: 'evo-2',
      actionType: 'dream_started',
      memoryId: null,
      sessionId: null,
      detailJson: '{"dreamRunId":"dream-1"}',
      createdAtTs: 2
    });
    store.evolution.appendDreamRun({
      dreamRunId: 'dream-1',
      status: 'completed',
      batchSize: 3,
      startedAtTs: 10,
      completedAtTs: 20
    });

    const reopenedStore = createMemoryStore(dbPath);

    expect(reopenedStore.evolution.listRecentActions()).toEqual([
      expect.objectContaining({
        actionId: 'evo-2',
        actionType: 'dream_started',
        memoryId: null,
        sessionId: null,
        detailJson: '{"dreamRunId":"dream-1"}',
        createdAtTs: 2
      }),
      expect.objectContaining({
        actionId: 'evo-1',
        actionType: 'memory_promoted',
        memoryId: 'mem-1',
        sessionId: 'session-1',
        detailJson: '{"from":"short","to":"middle"}',
        createdAtTs: 1
      })
    ]);
    expect(reopenedStore.evolution.listRecentDreamRuns()).toEqual([
      expect.objectContaining({
        dreamRunId: 'dream-1',
        status: 'completed',
        batchSize: 3,
        startedAtTs: 10,
        completedAtTs: 20
      })
    ]);
  });

  it('returns the latest 100 evolution actions by default query shape', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    for (let index = 0; index < 105; index += 1) {
      store.evolution.appendAction({
        actionId: `evo-${index}`,
        actionType: 'candidate_created',
        memoryId: `mem-${index}`,
        sessionId: `session-${index}`,
        detailJson: '{}',
        createdAtTs: index
      });
    }

    const recent = store.evolution.listRecentActions();

    expect(recent).toHaveLength(100);
    expect(recent[0]?.actionId).toBe('evo-104');
    expect(recent[99]?.actionId).toBe('evo-5');
  }, 15000);

  it('enforces foreign keys for structural relations', () => {
    const dbPath = createTempDbPath();
    const store = createMemoryStore(dbPath);

    expect(() => {
      store.usage.append({
        usageId: 'usage-missing-memory',
        memoryId: 'missing-memory',
        sessionId: 'session-1',
        taskId: 'task-1',
        usedInTurn: 1,
        retrievalReason: 'response_planning',
        outcome: 'used',
        createdAtTs: 1
      });
    }).toThrow(/FOREIGN KEY constraint failed/);
  }, 15_000);
});
