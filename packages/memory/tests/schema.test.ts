import { mkdtempSync } from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';

import { describe, expect, it } from 'vitest';

import { initializeMemorySchema } from '../src/schema.js';

const require = createRequire(import.meta.url);
const Database = require('better-sqlite3') as new (filename: string) => {
  exec(sql: string): void;
  prepare(sql: string): {
    run(params?: Record<string, number | string | null>): void;
    all(): Array<Record<string, number | string | null>>;
  };
};

describe('initializeMemorySchema', () => {
  it('creates the required structural tables, FTS table, and indexes', () => {
    const dbPath = path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-schema-')), 'memory.db');
    const db = new Database(dbPath);

    initializeMemorySchema(db);

    const tables = db.prepare(`
      SELECT name, sql
      FROM sqlite_master
      WHERE type IN ('table', 'index')
      ORDER BY name
    `).all();

    expect(tables.map((table) => table.name)).toEqual(expect.arrayContaining([
      'memory_audit',
      'memory_events',
      'memory_links',
      'memory_records',
      'memory_records_fts',
      'memory_usage',
      'idx_memory_events_event_date',
      'idx_memory_records_kind_tier_status',
      'idx_memory_records_last_used',
      'idx_memory_usage_memory_created'
    ]));
    expect(tables.map((table) => table.name)).not.toContain('memories');
  });

  it('creates the expected columns for structural and retrieval records', () => {
    const dbPath = path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-schema-')), 'memory.db');
    const db = new Database(dbPath);

    initializeMemorySchema(db);

    const memoryRecordsColumns = db.prepare('PRAGMA table_info(memory_records)').all();
    const memoryEventsColumns = db.prepare('PRAGMA table_info(memory_events)').all();

    expect(memoryRecordsColumns.map((column) => column.name)).toEqual(expect.arrayContaining([
      'memory_id',
      'kind',
      'content',
      'summary',
      'tier',
      'status',
      'source_type',
      'importance_score',
      'core_identity_score',
      'mention_count',
      'reuse_count',
      'confidence',
      'stability_score',
      'contradiction_risk',
      'first_seen_at_ts',
      'last_seen_at_ts',
      'last_used_at_ts',
      'origin_event_id'
    ]));
    expect(memoryEventsColumns.map((column) => column.name)).toEqual(expect.arrayContaining([
      'event_id',
      'session_id',
      'task_id',
      'agent_id',
      'event_type',
      'source_type',
      'content',
      'raw_payload_json',
      'created_at_ts',
      'created_at_iso',
      'event_date',
      'importance_hint',
      'confidence_hint'
    ]));
  });

  it('binds the FTS table to memory_records content', () => {
    const dbPath = path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-schema-')), 'memory.db');
    const db = new Database(dbPath);

    initializeMemorySchema(db);

    const ftsSql = db.prepare(`
      SELECT sql
      FROM sqlite_master
      WHERE type = 'table' AND name = 'memory_records_fts'
    `).all()[0]?.sql;

    expect(ftsSql).toContain("content = 'memory_records'");
    expect(ftsSql).toContain("content_rowid = 'rowid'");
  });

  it('migrates legacy memories rows into memory_records during initialization', () => {
    const dbPath = path.join(mkdtempSync(path.join(os.tmpdir(), 'miumiu-schema-')), 'memory.db');
    const db = new Database(dbPath);

    db.exec(`
      CREATE TABLE memories (
        memory_id TEXT PRIMARY KEY,
        content TEXT NOT NULL,
        tier TEXT NOT NULL,
        kind TEXT NOT NULL,
        importance_score REAL NOT NULL,
        mention_count INTEGER NOT NULL,
        confidence REAL NOT NULL,
        status TEXT NOT NULL
      );
    `);
    db.prepare(`
      INSERT INTO memories (
        memory_id,
        content,
        tier,
        kind,
        importance_score,
        mention_count,
        confidence,
        status
      ) VALUES (
        @memoryId,
        @content,
        @tier,
        @kind,
        @importanceScore,
        @mentionCount,
        @confidence,
        @status
      )
    `).run({
      memoryId: 'legacy-memory',
      content: 'The user prefers concise updates.',
      tier: 'long',
      kind: 'preference',
      importanceScore: 0.9,
      mentionCount: 2,
      confidence: 0.85,
      status: 'active'
    });

    initializeMemorySchema(db);

    const migratedRows = db.prepare(`
      SELECT
        memory_id AS memoryId,
        content,
        tier,
        kind,
        importance_score AS importanceScore,
        mention_count AS mentionCount,
        confidence,
        status
      FROM memory_records
    `).all();

    expect(migratedRows).toEqual([
      {
        memoryId: 'legacy-memory',
        content: 'The user prefers concise updates.',
        tier: 'long',
        kind: 'preference',
        importanceScore: 0.9,
        mentionCount: 2,
        confidence: 0.85,
        status: 'active'
      }
    ]);
  });
});
