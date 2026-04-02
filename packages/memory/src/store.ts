import { mkdirSync } from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { memoriesTableSql } from './schema.js';

const require = createRequire(import.meta.url);

interface Statement<TRow = unknown> {
  run(params: MemoryRow): void;
  all(): TRow[];
}

interface DatabaseInstance {
  exec(sql: string): void;
  prepare(sql: string): Statement;
}

type DatabaseConstructor = new (filename: string) => DatabaseInstance;

const Database = require('better-sqlite3') as DatabaseConstructor;

export interface MemoryRow {
  memoryId: string;
  content: string;
  tier: string;
  kind: string;
  importanceScore: number;
  mentionCount: number;
  confidence: number;
  status: string;
}

interface MemoryStore {
  upsertMemory(row: MemoryRow): void;
  listActiveMemories(): MemoryRow[];
}

interface StoredMemoryRow {
  memory_id: string;
  content: string;
  tier: string;
  kind: string;
  importance_score: number;
  mention_count: number;
  confidence: number;
  status: string;
}

export function createMemoryStore(dbPath: string): MemoryStore {
  mkdirSync(path.dirname(dbPath), { recursive: true });

  const db = new Database(dbPath);

  db.exec(memoriesTableSql);

  const upsertStatement = db.prepare(`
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
    ON CONFLICT(memory_id) DO UPDATE SET
      content = excluded.content,
      tier = excluded.tier,
      kind = excluded.kind,
      importance_score = excluded.importance_score,
      mention_count = excluded.mention_count,
      confidence = excluded.confidence,
      status = excluded.status
  `);

  const listActiveStatement = db.prepare(`
    SELECT
      memory_id,
      content,
      tier,
      kind,
      importance_score,
      mention_count,
      confidence,
      status
    FROM memories
    WHERE status = 'active'
    ORDER BY importance_score DESC
  `) as Statement<StoredMemoryRow>;

  return {
    upsertMemory(row: MemoryRow): void {
      upsertStatement.run(row);
    },
    listActiveMemories(): MemoryRow[] {
      return listActiveStatement.all().map((row) => mapRow(row));
    }
  };
}

function mapRow(row: StoredMemoryRow): MemoryRow {
  return {
    memoryId: row.memory_id,
    content: row.content,
    tier: row.tier,
    kind: row.kind,
    importanceScore: row.importance_score,
    mentionCount: row.mention_count,
    confidence: row.confidence,
    status: row.status
  };
}
