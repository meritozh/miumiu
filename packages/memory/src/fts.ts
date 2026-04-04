import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);

interface Statement<TRow = unknown, TParams = Record<string, unknown>> {
  all(params?: TParams): TRow[];
}

interface DatabaseInstance {
  prepare<TRow = unknown, TParams = Record<string, unknown>>(sql: string): Statement<TRow, TParams>;
}

type DatabaseConstructor = new (filename: string) => DatabaseInstance;

const Database = require('better-sqlite3') as DatabaseConstructor;

const stopWords = new Set([
  'a',
  'an',
  'and',
  'for',
  'help',
  'i',
  'is',
  'me',
  'my',
  'of',
  'on',
  'please',
  'should',
  'the',
  'to',
  'what',
  'with'
]);

export interface LexicalRetrievalCandidate {
  memoryId: string;
  kind: string;
  content: string;
  summary: string | null;
  tier: 'short' | 'middle' | 'long';
  status: string;
  sourceType: string;
  importanceScore: number;
  coreIdentityScore: number;
  mentionCount: number;
  reuseCount: number;
  confidence: number;
  stabilityScore: number;
  contradictionRisk: number;
  firstSeenAtTs: number;
  lastSeenAtTs: number;
  lastUsedAtTs: number | null;
  originEventId: string | null;
  eventDate: string | null;
}

export interface LexicalRetrievalOptions {
  date?: string;
  limit?: number;
}

export function getLexicalOverlapScore(queryTokens: Set<string>, text: string): number {
  if (queryTokens.size === 0) {
    return 0;
  }

  const textTokens = tokenize(text);
  const overlappingTokens = [...queryTokens].filter((token) => textTokens.has(token)).length;

  return overlappingTokens / queryTokens.size;
}

export function searchMemoryRecordsLexically(
  dbPath: string,
  queryText: string,
  options: LexicalRetrievalOptions = {}
): LexicalRetrievalCandidate[] {
  const db = new Database(dbPath);
  const limit = options.limit ?? 25;
  const matchQuery = buildFtsMatchQuery(queryText);

  if (matchQuery) {
    const lexicalSql = `
      SELECT
        memory_records.memory_id AS memoryId,
        memory_records.kind AS kind,
        memory_records.content AS content,
        memory_records.summary AS summary,
        memory_records.tier AS tier,
        memory_records.status AS status,
        memory_records.source_type AS sourceType,
        memory_records.importance_score AS importanceScore,
        memory_records.core_identity_score AS coreIdentityScore,
        memory_records.mention_count AS mentionCount,
        memory_records.reuse_count AS reuseCount,
        memory_records.confidence AS confidence,
        memory_records.stability_score AS stabilityScore,
        memory_records.contradiction_risk AS contradictionRisk,
        memory_records.first_seen_at_ts AS firstSeenAtTs,
        memory_records.last_seen_at_ts AS lastSeenAtTs,
        memory_records.last_used_at_ts AS lastUsedAtTs,
        memory_records.origin_event_id AS originEventId,
        memory_events.event_date AS eventDate
      FROM memory_records_fts
      JOIN memory_records ON memory_records_fts.rowid = memory_records.rowid
      LEFT JOIN memory_events ON memory_events.event_id = memory_records.origin_event_id
      WHERE memory_records.status = 'active'
        AND memory_records_fts MATCH @matchQuery
        ${options.date ? 'AND memory_events.event_date = @date' : ''}
      ORDER BY bm25(memory_records_fts), memory_records.importance_score DESC, memory_records.memory_id ASC
      LIMIT @limit
    `;

    const lexicalMatches = db.prepare<LexicalRetrievalCandidate, { date?: string; limit: number; matchQuery: string }>(lexicalSql).all({
      matchQuery,
      date: options.date,
      limit
    });

    if (lexicalMatches.length > 0) {
      return lexicalMatches;
    }
  }

  return searchMemoryRecordsStructurally(db, options, limit);
}

function searchMemoryRecordsStructurally(
  db: DatabaseInstance,
  options: LexicalRetrievalOptions,
  limit: number
): LexicalRetrievalCandidate[] {
  const fallbackSql = `
    SELECT
      memory_records.memory_id AS memoryId,
      memory_records.kind AS kind,
      memory_records.content AS content,
      memory_records.summary AS summary,
      memory_records.tier AS tier,
      memory_records.status AS status,
      memory_records.source_type AS sourceType,
      memory_records.importance_score AS importanceScore,
      memory_records.core_identity_score AS coreIdentityScore,
      memory_records.mention_count AS mentionCount,
      memory_records.reuse_count AS reuseCount,
      memory_records.confidence AS confidence,
      memory_records.stability_score AS stabilityScore,
      memory_records.contradiction_risk AS contradictionRisk,
      memory_records.first_seen_at_ts AS firstSeenAtTs,
      memory_records.last_seen_at_ts AS lastSeenAtTs,
      memory_records.last_used_at_ts AS lastUsedAtTs,
      memory_records.origin_event_id AS originEventId,
      memory_events.event_date AS eventDate
    FROM memory_records
    LEFT JOIN memory_events ON memory_events.event_id = memory_records.origin_event_id
    WHERE memory_records.status = 'active'
      ${options.date ? 'AND memory_events.event_date = @date' : ''}
    ORDER BY memory_records.importance_score DESC, memory_records.memory_id ASC
    LIMIT @limit
  `;

  return db.prepare<LexicalRetrievalCandidate, { date?: string; limit: number }>(fallbackSql).all({
    date: options.date,
    limit
  });
}

function tokenize(value: string): Set<string> {
  const tokens = normalizeText(value).match(/[a-z0-9]+/g) ?? [];

  return new Set(tokens.filter((token) => token.length > 1 && !stopWords.has(token)));
}

function buildFtsMatchQuery(value: string): string {
  return [...tokenize(value)].map((token) => `${token}*`).join(' OR ');
}

function normalizeText(value: string): string {
  return value.toLowerCase();
}
